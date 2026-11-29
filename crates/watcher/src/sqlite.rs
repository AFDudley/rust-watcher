//! `SqliteWatcherStore`: the real [`WatcherStore`] backed by SQLite's
//! `PRAGMA foreign_keys = ON` + `ON DELETE CASCADE` (RW-003) so that
//! deleting orphaned `block_progress` rows on reorg automatically removes
//! every derived `indexed_event`/`contract_state` row — the database engine
//! owns that cascade, not application code.
//!
//! This stage adds zero new crates.io dependencies, so there is no
//! in-process SQLite driver linked into the binary: every statement is sent
//! to the real `sqlite3` CLI (installed in the Nix gate image) over its
//! stdin, in `.mode ascii` — SQLite's own column/row-separator output mode
//! (`\x1f` between columns, `\x1e` between rows) — so results are parsed
//! unambiguously without a JSON or CSV parser. Every byte-valued field is
//! persisted as a lowercase-hex `TEXT` column rather than a `BLOB`, so that
//! mode's output is always printable ASCII with no risk of a blob byte
//! colliding with a separator.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::traits::WatcherStore;
use crate::types::{
    BlockHash, BlockProgress, CheckpointSnapshot, IndexedEvent, ProofEnvelope, ProofKind, StateEntry,
};

const UNIT_SEP: char = '\u{1f}';
const ROW_SEP: char = '\u{1e}';

const SCHEMA_SQL: &str = r"
PRAGMA journal_mode = WAL;
CREATE TABLE IF NOT EXISTS block_progress (
  block_hash TEXT PRIMARY KEY,
  parent_hash TEXT NOT NULL,
  block_number INTEGER NOT NULL,
  num_events INTEGER NOT NULL,
  last_processed_event_index INTEGER NOT NULL,
  is_complete INTEGER NOT NULL,
  is_pruned INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS indexed_event (
  block_hash TEXT NOT NULL REFERENCES block_progress(block_hash) ON DELETE CASCADE,
  log_index INTEGER NOT NULL,
  block_number INTEGER NOT NULL,
  tx_hash_hex TEXT NOT NULL,
  contract_hex TEXT NOT NULL,
  topic0_hex TEXT NOT NULL,
  data_hex TEXT NOT NULL,
  proof_kind TEXT NOT NULL,
  proof_key_hex TEXT NOT NULL,
  proof_value_hex TEXT NOT NULL,
  proof_bytes_hex TEXT NOT NULL,
  proof_commitment_hash TEXT NOT NULL,
  PRIMARY KEY (block_hash, log_index)
);
CREATE TABLE IF NOT EXISTS contract_state (
  block_hash TEXT NOT NULL REFERENCES block_progress(block_hash) ON DELETE CASCADE,
  contract_hex TEXT NOT NULL,
  key_hex TEXT NOT NULL,
  value_hex TEXT NOT NULL,
  PRIMARY KEY (block_hash, contract_hex, key_hex)
);
";

#[derive(Debug)]
pub enum SqliteError {
    Spawn(std::io::Error),
    Command { stderr: String },
    Integrity(&'static str),
}

impl fmt::Display for SqliteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "failed to run the sqlite3 binary: {e}"),
            Self::Command { stderr } => write!(f, "sqlite3 reported an error: {stderr}"),
            Self::Integrity(what) => write!(f, "sqlite watcher store integrity error: {what}"),
        }
    }
}

impl std::error::Error for SqliteError {}

/// A `WatcherStore` backed by the real `sqlite3` binary. `db_path` is a
/// plain filesystem path with no in-process connection held between calls —
/// each call is its own `sqlite3` invocation against the same file.
pub struct SqliteWatcherStore {
    db_path: PathBuf,
}

impl SqliteWatcherStore {
    /// Opens (creating if absent) a SQLite-backed store at `db_path`,
    /// applying the schema and `PRAGMA journal_mode = WAL`.
    pub fn open(db_path: impl Into<PathBuf>) -> Result<Self, SqliteError> {
        let store = Self { db_path: db_path.into() };
        store.exec(SCHEMA_SQL)?;
        Ok(store)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.db_path
    }

    /// Runs `script` against the database, with `PRAGMA foreign_keys = ON`
    /// (a per-connection setting the CLI does not persist) and `.mode
    /// ascii` prefixed to every invocation, and returns raw stdout.
    fn exec(&self, script: &str) -> Result<String, SqliteError> {
        let mut full = String::with_capacity(script.len() + 64);
        full.push_str(".bail on\n.mode ascii\nPRAGMA foreign_keys = ON;\n");
        full.push_str(script);

        let mut child = Command::new("sqlite3")
            .arg(&self.db_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(SqliteError::Spawn)?;
        child
            .stdin
            .take()
            .expect("stdin was requested as piped")
            .write_all(full.as_bytes())
            .map_err(SqliteError::Spawn)?;
        let output = child.wait_with_output().map_err(SqliteError::Spawn)?;
        if !output.status.success() {
            return Err(SqliteError::Command {
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Parses `.mode ascii` output into rows of columns. Empty input means
    /// zero rows; otherwise SQLite terminates every row (including the
    /// last) with `ROW_SEP`, leaving one trailing empty split segment to
    /// drop.
    fn parse_rows(output: &str) -> Vec<Vec<String>> {
        if output.is_empty() {
            return Vec::new();
        }
        let mut rows: Vec<&str> = output.split(ROW_SEP).collect();
        if rows.last() == Some(&"") {
            rows.pop();
        }
        rows.into_iter()
            .map(|row| row.split(UNIT_SEP).map(ToString::to_string).collect())
            .collect()
    }
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn from_hex(s: &str) -> Result<Vec<u8>, SqliteError> {
    if s.len() % 2 != 0 {
        return Err(SqliteError::Integrity("odd-length hex column from sqlite"));
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    for chunk in bytes.chunks(2) {
        let text = std::str::from_utf8(chunk).map_err(|_| SqliteError::Integrity("non-utf8 hex column from sqlite"))?;
        let byte = u8::from_str_radix(text, 16).map_err(|_| SqliteError::Integrity("non-hex byte in hex column from sqlite"))?;
        out.push(byte);
    }
    Ok(out)
}

fn hash_to_hex(val: u64) -> String {
    format!("{val:016x}")
}

fn hash_from_hex(s: &str) -> Result<u64, SqliteError> {
    u64::from_str_radix(s, 16).map_err(|_| SqliteError::Integrity("non-hex 64-bit hash column from sqlite"))
}

fn parse_u64(s: &str) -> Result<u64, SqliteError> {
    s.parse().map_err(|_| SqliteError::Integrity("non-numeric integer column from sqlite"))
}

fn parse_bool(s: &str) -> Result<bool, SqliteError> {
    match s {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(SqliteError::Integrity("non-boolean 0/1 column from sqlite")),
    }
}

fn proof_kind_to_text(kind: ProofKind) -> &'static str {
    match kind {
        ProofKind::Receipt => "receipt",
        ProofKind::Storage => "storage",
    }
}

fn proof_kind_from_text(s: &str) -> Result<ProofKind, SqliteError> {
    match s {
        "receipt" => Ok(ProofKind::Receipt),
        "storage" => Ok(ProofKind::Storage),
        _ => Err(SqliteError::Integrity("unrecognized proof_kind column from sqlite")),
    }
}

fn block_progress_from_row(row: &[String]) -> Result<BlockProgress, SqliteError> {
    let [hash, parent_hash, number, num_events, last_processed_event_index, is_complete, is_pruned] = row else {
        return Err(SqliteError::Integrity("block_progress row has an unexpected column count"));
    };
    Ok(BlockProgress {
        hash: BlockHash { val: hash_from_hex(hash)? },
        parent_hash: BlockHash { val: hash_from_hex(parent_hash)? },
        number: parse_u64(number)?,
        num_events: parse_u64(num_events)?,
        last_processed_event_index: parse_u64(last_processed_event_index)?,
        is_complete: parse_bool(is_complete)?,
        is_pruned: parse_bool(is_pruned)?,
    })
}

fn indexed_event_from_row(row: &[String]) -> Result<IndexedEvent, SqliteError> {
    let [block_hash, log_index, block_number, tx_hash_hex, contract_hex, topic0_hex, data_hex, proof_kind, proof_key_hex, proof_value_hex, proof_bytes_hex, proof_commitment_hash] =
        row
    else {
        return Err(SqliteError::Integrity("indexed_event row has an unexpected column count"));
    };
    let bh = BlockHash { val: hash_from_hex(block_hash)? };
    Ok(IndexedEvent {
        block_hash: bh.clone(),
        block_number: parse_u64(block_number)?,
        tx_hash: from_hex(tx_hash_hex)?,
        log_index: parse_u64(log_index)?,
        contract: from_hex(contract_hex)?,
        topic0: from_hex(topic0_hex)?,
        data: from_hex(data_hex)?,
        proof: ProofEnvelope::from_parts(
            bh,
            proof_kind_from_text(proof_kind)?,
            from_hex(proof_key_hex)?,
            from_hex(proof_value_hex)?,
            from_hex(proof_bytes_hex)?,
            hash_from_hex(proof_commitment_hash)?,
        ),
    })
}

fn state_entry_from_row(row: &[String]) -> Result<StateEntry, SqliteError> {
    let [block_hash, contract_hex, key_hex, value_hex] = row else {
        return Err(SqliteError::Integrity("contract_state row has an unexpected column count"));
    };
    Ok(StateEntry {
        block_hash: BlockHash { val: hash_from_hex(block_hash)? },
        contract: from_hex(contract_hex)?,
        key: from_hex(key_hex)?,
        value: from_hex(value_hex)?,
    })
}

impl WatcherStore for SqliteWatcherStore {
    type Error = SqliteError;

    fn load_chain(&self) -> Result<Vec<BlockProgress>, Self::Error> {
        let out = self.exec(
            "SELECT block_hash, parent_hash, block_number, num_events, last_processed_event_index, is_complete, is_pruned \
             FROM block_progress ORDER BY block_number DESC;",
        )?;
        Self::parse_rows(&out).iter().map(|row| block_progress_from_row(row)).collect()
    }

    fn apply_extend(&mut self, progress: &BlockProgress) -> Result<(), Self::Error> {
        let sql = format!(
            "INSERT INTO block_progress (block_hash, parent_hash, block_number, num_events, last_processed_event_index, is_complete, is_pruned) \
             VALUES ('{}', '{}', {}, {}, {}, {}, {});",
            hash_to_hex(progress.hash.val),
            hash_to_hex(progress.parent_hash.val),
            progress.number,
            progress.num_events,
            progress.last_processed_event_index,
            u8::from(progress.is_complete),
            u8::from(progress.is_pruned),
        );
        self.exec(&sql)?;
        Ok(())
    }

    fn apply_event_progress(
        &mut self,
        event: &IndexedEvent,
        last_processed_event_index: u64,
        is_complete: bool,
    ) -> Result<(), Self::Error> {
        let sql = format!(
            "BEGIN;\n\
             UPDATE block_progress SET last_processed_event_index = {lpei}, is_complete = {ic} WHERE block_hash = '{bh}';\n\
             INSERT OR IGNORE INTO indexed_event \
               (block_hash, log_index, block_number, tx_hash_hex, contract_hex, topic0_hex, data_hex, proof_kind, proof_key_hex, proof_value_hex, proof_bytes_hex, proof_commitment_hash) \
             VALUES ('{bh}', {log_index}, {block_number}, '{tx_hash}', '{contract}', '{topic0}', '{data}', '{proof_kind}', '{proof_key}', '{proof_value}', '{proof_bytes}', '{commitment}');\n\
             COMMIT;\n",
            lpei = last_processed_event_index,
            ic = u8::from(is_complete),
            bh = hash_to_hex(event.block_hash.val),
            log_index = event.log_index,
            block_number = event.block_number,
            tx_hash = to_hex(&event.tx_hash),
            contract = to_hex(&event.contract),
            topic0 = to_hex(&event.topic0),
            data = to_hex(&event.data),
            proof_kind = proof_kind_to_text(event.proof.kind),
            proof_key = to_hex(&event.proof.key),
            proof_value = to_hex(&event.proof.value),
            proof_bytes = to_hex(&event.proof.proof_bytes),
            commitment = hash_to_hex(event.proof.commitment_hash),
        );
        self.exec(&sql)?;
        Ok(())
    }

    fn rollback_blocks(&mut self, removed: &[BlockHash]) -> Result<(), Self::Error> {
        if removed.is_empty() {
            return Ok(());
        }
        let list = removed.iter().map(|h| format!("'{}'", hash_to_hex(h.val))).collect::<Vec<_>>().join(", ");
        let sql = format!("DELETE FROM block_progress WHERE block_hash IN ({list});");
        self.exec(&sql)?;
        Ok(())
    }

    fn upsert_state(&mut self, entries: &[StateEntry]) -> Result<(), Self::Error> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut sql = String::from("BEGIN;\n");
        for entry in entries {
            sql.push_str(&format!(
                "INSERT INTO contract_state (block_hash, contract_hex, key_hex, value_hex) \
                 VALUES ('{}', '{}', '{}', '{}') \
                 ON CONFLICT(block_hash, contract_hex, key_hex) DO UPDATE SET value_hex = excluded.value_hex;\n",
                hash_to_hex(entry.block_hash.val),
                to_hex(&entry.contract),
                to_hex(&entry.key),
                to_hex(&entry.value),
            ));
        }
        sql.push_str("COMMIT;\n");
        self.exec(&sql)?;
        Ok(())
    }

    fn list_events(&self, block_hash: &BlockHash) -> Result<Vec<IndexedEvent>, Self::Error> {
        let sql = format!(
            "SELECT block_hash, log_index, block_number, tx_hash_hex, contract_hex, topic0_hex, data_hex, proof_kind, proof_key_hex, proof_value_hex, proof_bytes_hex, proof_commitment_hash \
             FROM indexed_event WHERE block_hash = '{}' ORDER BY log_index ASC;",
            hash_to_hex(block_hash.val),
        );
        let out = self.exec(&sql)?;
        Self::parse_rows(&out).iter().map(|row| indexed_event_from_row(row)).collect()
    }

    fn export_checkpoint(&self, chain_id: u64) -> Result<CheckpointSnapshot, Self::Error> {
        let progress = self.load_chain()?;
        let head = progress.first().ok_or(SqliteError::Integrity("export_checkpoint: chain is empty"))?;
        let head_hash = head.hash.clone();
        let head_number = head.number;

        let out = self.exec(
            "SELECT block_hash, contract_hex, key_hex, value_hex FROM contract_state ORDER BY block_hash, contract_hex, key_hex;",
        )?;
        let state_entries: Vec<StateEntry> =
            Self::parse_rows(&out).iter().map(|row| state_entry_from_row(row)).collect::<Result<_, _>>()?;

        Ok(CheckpointSnapshot::new(chain_id, head_hash, head_number, progress, state_entries))
    }

    fn import_checkpoint(&mut self, snapshot: &CheckpointSnapshot) -> Result<(), Self::Error> {
        if !snapshot.verify() {
            return Err(SqliteError::Integrity("import_checkpoint: snapshot failed integrity verification"));
        }

        let mut sql = String::from("BEGIN;\nDELETE FROM block_progress;\n");
        for bp in &snapshot.progress {
            sql.push_str(&format!(
                "INSERT INTO block_progress (block_hash, parent_hash, block_number, num_events, last_processed_event_index, is_complete, is_pruned) \
                 VALUES ('{}', '{}', {}, {}, {}, {}, {});\n",
                hash_to_hex(bp.hash.val),
                hash_to_hex(bp.parent_hash.val),
                bp.number,
                bp.num_events,
                bp.last_processed_event_index,
                u8::from(bp.is_complete),
                u8::from(bp.is_pruned),
            ));
        }
        for entry in &snapshot.state_entries {
            sql.push_str(&format!(
                "INSERT INTO contract_state (block_hash, contract_hex, key_hex, value_hex) VALUES ('{}', '{}', '{}', '{}');\n",
                hash_to_hex(entry.block_hash.val),
                to_hex(&entry.contract),
                to_hex(&entry.key),
                to_hex(&entry.value),
            ));
        }
        sql.push_str("COMMIT;\n");
        self.exec(&sql)?;
        Ok(())
    }
}
