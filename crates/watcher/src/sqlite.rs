//! `SqliteWatcherStore`: the real [`WatcherStore`] backed by an in-process
//! `rusqlite::Connection` against the system `libsqlite3`, using
//! `PRAGMA foreign_keys = ON` + `ON DELETE CASCADE` (RW-003) so that
//! deleting orphaned `block_progress` rows on reorg automatically removes
//! every derived `indexed_event`/`contract_state` row — the database engine
//! owns that cascade, not application code.
//!
//! Every write that must be atomic (a block's advancing event cursor plus
//! the event row it unlocked, or a multi-row state upsert, or a checkpoint
//! import's full chain replacement) runs inside a single
//! `rusqlite::Transaction`. Byte-valued fields (`block_hash.val`'s
//! reinterpreted bit pattern aside) are stored as real `BLOB` columns —
//! there is no longer a hex/ASCII-mode text protocol to round-trip through,
//! since this is a native driver rather than a `sqlite3`-CLI subprocess.
//! `ProofEnvelope::proof_nodes` (an ordered list of variable-length RLP
//! trie-node byte strings) is persisted as a `TEXT` column holding a
//! `serde_json` array of hex strings — the one list-of-byte-strings shape
//! SQLite's column model does not have a native equivalent for.

use std::fmt;
use std::path::{Path, PathBuf};

use rusqlite::{params, params_from_iter, Connection};

use crate::traits::WatcherStore;
use crate::types::{BlockHash, BlockProgress, CheckpointSnapshot, IndexedEvent, ProofEnvelope, ProofKind, StateEntry};

const SCHEMA_SQL: &str = r"
CREATE TABLE IF NOT EXISTS block_progress (
  block_hash INTEGER PRIMARY KEY,
  parent_hash INTEGER NOT NULL,
  block_number INTEGER NOT NULL,
  num_events INTEGER NOT NULL,
  last_processed_event_index INTEGER NOT NULL,
  is_complete INTEGER NOT NULL,
  is_pruned INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS indexed_event (
  block_hash INTEGER NOT NULL REFERENCES block_progress(block_hash) ON DELETE CASCADE,
  log_index INTEGER NOT NULL,
  block_number INTEGER NOT NULL,
  tx_hash BLOB NOT NULL,
  contract BLOB NOT NULL,
  topic0 BLOB NOT NULL,
  data BLOB NOT NULL,
  proof_kind TEXT NOT NULL,
  proof_root BLOB NOT NULL,
  proof_key BLOB NOT NULL,
  proof_value BLOB NOT NULL,
  proof_nodes_json TEXT NOT NULL,
  proof_commitment_hash BLOB NOT NULL,
  PRIMARY KEY (block_hash, log_index)
);
CREATE TABLE IF NOT EXISTS contract_state (
  block_hash INTEGER NOT NULL REFERENCES block_progress(block_hash) ON DELETE CASCADE,
  contract BLOB NOT NULL,
  state_key BLOB NOT NULL,
  value BLOB NOT NULL,
  PRIMARY KEY (block_hash, contract, state_key)
);
";

#[derive(Debug)]
pub enum SqliteError {
    Open(rusqlite::Error),
    Query(rusqlite::Error),
    Integrity(&'static str),
}

impl fmt::Display for SqliteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open(e) => write!(f, "opening sqlite watcher store: {e}"),
            Self::Query(e) => write!(f, "sqlite watcher store query failed: {e}"),
            Self::Integrity(msg) => write!(f, "sqlite watcher store integrity error: {msg}"),
        }
    }
}

impl std::error::Error for SqliteError {}

impl From<rusqlite::Error> for SqliteError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Query(e)
    }
}

/// A `WatcherStore` backed by a real, open `rusqlite::Connection` held for
/// the store's lifetime (not reopened per call, unlike the Stage-0
/// `sqlite3`-CLI shell-out this replaces).
pub struct SqliteWatcherStore {
    conn: Connection,
    db_path: PathBuf,
}

impl SqliteWatcherStore {
    /// Opens (creating if absent) a SQLite-backed store at `db_path`,
    /// applying the schema, `PRAGMA journal_mode = WAL`, and
    /// `PRAGMA foreign_keys = ON`.
    pub fn open(db_path: impl Into<PathBuf>) -> Result<Self, SqliteError> {
        let db_path = db_path.into();
        let conn = Connection::open(&db_path).map_err(SqliteError::Open)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA_SQL)?;
        Ok(Self { conn, db_path })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.db_path
    }
}

fn hash_to_i64(val: u64) -> i64 {
    val as i64
}

fn i64_to_hash(val: i64) -> u64 {
    val as u64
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

fn encode_proof_nodes(nodes: &[Vec<u8>]) -> Result<String, SqliteError> {
    let hex_nodes: Vec<String> = nodes.iter().map(hex::encode).collect();
    serde_json::to_string(&hex_nodes).map_err(|_| SqliteError::Integrity("proof_nodes failed to serialize to JSON"))
}

fn decode_proof_nodes(json: &str) -> Result<Vec<Vec<u8>>, SqliteError> {
    let hex_nodes: Vec<String> =
        serde_json::from_str(json).map_err(|_| SqliteError::Integrity("malformed proof_nodes_json column from sqlite"))?;
    hex_nodes
        .iter()
        .map(|h| hex::decode(h).map_err(|_| SqliteError::Integrity("non-hex entry in proof_nodes_json column from sqlite")))
        .collect()
}

fn blob32(bytes: &[u8]) -> Result<[u8; 32], SqliteError> {
    <[u8; 32]>::try_from(bytes).map_err(|_| SqliteError::Integrity("expected a 32-byte column from sqlite"))
}

fn block_progress_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BlockProgress> {
    Ok(BlockProgress {
        hash: BlockHash { val: i64_to_hash(row.get(0)?) },
        parent_hash: BlockHash { val: i64_to_hash(row.get(1)?) },
        number: row.get::<_, i64>(2)? as u64,
        num_events: row.get::<_, i64>(3)? as u64,
        last_processed_event_index: row.get::<_, i64>(4)? as u64,
        is_complete: row.get(5)?,
        is_pruned: row.get(6)?,
    })
}

/// Raw column values read back from the `indexed_event` table, before
/// decoding into the domain [`IndexedEvent`] type. A private carrier so
/// [`indexed_event_from_raw`] takes a single struct parameter instead of
/// the 13 positional scalars `clippy::too_many_arguments` flags.
struct RawEventRow {
    block_hash: i64,
    log_index: i64,
    block_number: i64,
    tx_hash: Vec<u8>,
    contract: Vec<u8>,
    topic0: Vec<u8>,
    data: Vec<u8>,
    proof_kind: String,
    proof_root: Vec<u8>,
    proof_key: Vec<u8>,
    proof_value: Vec<u8>,
    proof_nodes_json: String,
    proof_commitment_hash: Vec<u8>,
}

fn indexed_event_from_raw(row: RawEventRow) -> Result<IndexedEvent, SqliteError> {
    let bh = BlockHash { val: i64_to_hash(row.block_hash) };
    Ok(IndexedEvent {
        block_hash: bh.clone(),
        block_number: row.block_number as u64,
        tx_hash: row.tx_hash,
        log_index: row.log_index as u64,
        contract: row.contract,
        topic0: row.topic0,
        data: row.data,
        proof: ProofEnvelope::from_parts(
            bh,
            proof_kind_from_text(&row.proof_kind)?,
            blob32(&row.proof_root)?,
            row.proof_key,
            row.proof_value,
            decode_proof_nodes(&row.proof_nodes_json)?,
            blob32(&row.proof_commitment_hash)?,
        ),
    })
}

impl WatcherStore for SqliteWatcherStore {
    type Error = SqliteError;

    fn load_chain(&self) -> Result<Vec<BlockProgress>, Self::Error> {
        let mut stmt = self.conn.prepare(
            "SELECT block_hash, parent_hash, block_number, num_events, last_processed_event_index, is_complete, is_pruned \
             FROM block_progress ORDER BY block_number DESC",
        )?;
        let rows = stmt.query_map([], block_progress_from_row)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    fn apply_extend(&mut self, progress: &BlockProgress) -> Result<(), Self::Error> {
        self.conn.execute(
            "INSERT INTO block_progress (block_hash, parent_hash, block_number, num_events, last_processed_event_index, is_complete, is_pruned) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                hash_to_i64(progress.hash.val),
                hash_to_i64(progress.parent_hash.val),
                progress.number as i64,
                progress.num_events as i64,
                progress.last_processed_event_index as i64,
                progress.is_complete,
                progress.is_pruned,
            ],
        )?;
        Ok(())
    }

    fn apply_event_progress(&mut self, event: &IndexedEvent, last_processed_event_index: u64, is_complete: bool) -> Result<(), Self::Error> {
        let proof_nodes_json = encode_proof_nodes(&event.proof.proof_nodes)?;
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE block_progress SET last_processed_event_index = ?1, is_complete = ?2 WHERE block_hash = ?3",
            params![last_processed_event_index as i64, is_complete, hash_to_i64(event.block_hash.val)],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO indexed_event \
               (block_hash, log_index, block_number, tx_hash, contract, topic0, data, proof_kind, proof_root, proof_key, proof_value, proof_nodes_json, proof_commitment_hash) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                hash_to_i64(event.block_hash.val),
                event.log_index as i64,
                event.block_number as i64,
                event.tx_hash,
                event.contract,
                event.topic0,
                event.data,
                proof_kind_to_text(event.proof.kind),
                event.proof.root.as_slice(),
                event.proof.key,
                event.proof.value,
                proof_nodes_json,
                event.proof.commitment_hash.as_slice(),
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn rollback_blocks(&mut self, removed: &[BlockHash]) -> Result<(), Self::Error> {
        if removed.is_empty() {
            return Ok(());
        }
        let placeholders = removed.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let sql = format!("DELETE FROM block_progress WHERE block_hash IN ({placeholders})");
        let values = removed.iter().map(|h| hash_to_i64(h.val));
        self.conn.execute(&sql, params_from_iter(values))?;
        Ok(())
    }

    fn upsert_state(&mut self, entries: &[StateEntry]) -> Result<(), Self::Error> {
        if entries.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        for entry in entries {
            tx.execute(
                "INSERT INTO contract_state (block_hash, contract, state_key, value) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(block_hash, contract, state_key) DO UPDATE SET value = excluded.value",
                params![hash_to_i64(entry.block_hash.val), entry.contract, entry.key, entry.value],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn list_events(&self, block_hash: &BlockHash) -> Result<Vec<IndexedEvent>, Self::Error> {
        let mut stmt = self.conn.prepare(
            "SELECT block_hash, log_index, block_number, tx_hash, contract, topic0, data, proof_kind, proof_root, proof_key, proof_value, proof_nodes_json, proof_commitment_hash \
             FROM indexed_event WHERE block_hash = ?1 ORDER BY log_index ASC",
        )?;
        let rows = stmt.query_map(params![hash_to_i64(block_hash.val)], |row| {
            Ok(RawEventRow {
                block_hash: row.get(0)?,
                log_index: row.get(1)?,
                block_number: row.get(2)?,
                tx_hash: row.get(3)?,
                contract: row.get(4)?,
                topic0: row.get(5)?,
                data: row.get(6)?,
                proof_kind: row.get(7)?,
                proof_root: row.get(8)?,
                proof_key: row.get(9)?,
                proof_value: row.get(10)?,
                proof_nodes_json: row.get(11)?,
                proof_commitment_hash: row.get(12)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(indexed_event_from_raw)
            .collect()
    }

    fn export_checkpoint(&self, chain_id: u64) -> Result<CheckpointSnapshot, Self::Error> {
        let progress = self.load_chain()?;
        let head = progress.first().ok_or(SqliteError::Integrity("export_checkpoint: chain is empty"))?;
        let head_hash = head.hash.clone();
        let head_number = head.number;

        let mut stmt = self.conn.prepare("SELECT block_hash, contract, state_key, value FROM contract_state ORDER BY block_hash, contract, state_key")?;
        let rows = stmt.query_map([], |row| {
            Ok(StateEntry {
                block_hash: BlockHash { val: i64_to_hash(row.get(0)?) },
                contract: row.get(1)?,
                key: row.get(2)?,
                value: row.get(3)?,
            })
        })?;
        let state_entries: Vec<StateEntry> = rows.collect::<Result<_, _>>()?;

        Ok(CheckpointSnapshot::new(chain_id, head_hash, head_number, progress, state_entries))
    }

    fn import_checkpoint(&mut self, snapshot: &CheckpointSnapshot) -> Result<(), Self::Error> {
        if !snapshot.verify() {
            return Err(SqliteError::Integrity("import_checkpoint: snapshot failed integrity verification"));
        }

        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM block_progress", [])?;
        for bp in &snapshot.progress {
            tx.execute(
                "INSERT INTO block_progress (block_hash, parent_hash, block_number, num_events, last_processed_event_index, is_complete, is_pruned) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    hash_to_i64(bp.hash.val),
                    hash_to_i64(bp.parent_hash.val),
                    bp.number as i64,
                    bp.num_events as i64,
                    bp.last_processed_event_index as i64,
                    bp.is_complete,
                    bp.is_pruned,
                ],
            )?;
        }
        for entry in &snapshot.state_entries {
            tx.execute(
                "INSERT INTO contract_state (block_hash, contract, state_key, value) VALUES (?1, ?2, ?3, ?4)",
                params![hash_to_i64(entry.block_hash.val), entry.contract, entry.key, entry.value],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// Direct SQL-level cascade confirmation used by
/// `crates/watcher/tests/rpc_mpt_e2e.rs`'s `rusqlite_ok`: counts rows in
/// `indexed_event` for `block_hash`, bypassing [`WatcherStore::list_events`]
/// so the assertion is independent of this module's own row-decoding path.
pub fn count_indexed_events(store: &SqliteWatcherStore, block_hash: &BlockHash) -> Result<u64, SqliteError> {
    let count: i64 =
        store.conn.query_row("SELECT COUNT(*) FROM indexed_event WHERE block_hash = ?1", params![hash_to_i64(block_hash.val)], |r| r.get(0))?;
    Ok(count as u64)
}
