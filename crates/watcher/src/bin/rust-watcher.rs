//! `rust-watcher`: the stage-2 CLI binary (pebble rus-ca2, deliverable 3).
//! Thin imperative-shell argument parsing only — every subcommand below
//! immediately hands off to either a real [`rusqlite::Connection`]
//! (`watch-contract`, a standalone registration table) or to
//! `rust_watcher::server`'s already-public route handlers (`index-block`,
//! `export-state`, `import-state`, `serve`), so the CLI and the HTTP server
//! can never silently disagree about what a request means — there is only
//! one implementation of each.
//!
//! No argument-parsing crate: every flag is `--name value`, parsed once by
//! [`parse_flags`] into a `HashMap`, mirroring this crate's existing
//! "parse once at the boundary" convention (`rpc.rs`'s `JsonRpcClient`,
//! `dto.rs`'s conversions).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::Duration;

use rusqlite::params;

use rust_watcher::rpc::JsonRpcBlockSource;
use rust_watcher::server::{self, IndexMode, ServerState};
use rust_watcher::{
    ActivePoller, ContractWatcher, ContractWatcherOutput, IndexedEvent, StateEntry, WatchedContract, WatcherEngine, SqliteWatcherStore,
};

fn parse_flags(args: &[String]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut i = 0;
    while i < args.len() {
        if let Some(name) = args[i].strip_prefix("--") {
            let value = args.get(i + 1).cloned().unwrap_or_default();
            map.insert(name.to_string(), value);
            i += 2;
        } else {
            i += 1;
        }
    }
    map
}

fn require<'a>(flags: &'a HashMap<String, String>, name: &str) -> Result<&'a str, ExitCode> {
    match flags.get(name) {
        Some(v) => Ok(v.as_str()),
        None => {
            eprintln!("missing required --{name}");
            Err(ExitCode::from(2))
        }
    }
}

fn read_input(path: &str) -> std::io::Result<Vec<u8>> {
    if path == "-" {
        let mut buf = Vec::new();
        std::io::stdin().read_to_end(&mut buf)?;
        Ok(buf)
    } else {
        std::fs::read(path)
    }
}

fn write_output(path: &str, bytes: &[u8]) -> std::io::Result<()> {
    if path == "-" {
        let mut stdout = std::io::stdout();
        stdout.write_all(bytes)?;
        stdout.write_all(b"\n")
    } else {
        std::fs::write(path, bytes)
    }
}

fn open_store(db: &str) -> Result<SqliteWatcherStore, ExitCode> {
    SqliteWatcherStore::open(db).map_err(|e| {
        eprintln!("opening sqlite store at {db}: {e}");
        ExitCode::FAILURE
    })
}

fn response_exit_code(status: u16) -> ExitCode {
    if status == 200 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

// --- watch-contract ------------------------------------------------------------

/// Registers a protocol-supplied `(address, kind, start_block)` row in a
/// standalone `watched_contract` table alongside the same db file
/// [`SqliteWatcherStore`] uses — a direct `rusqlite::Connection`, not
/// [`SqliteWatcherStore`] itself, since watch registration is not part of
/// [`rust_watcher::WatcherStore`]'s persistence boundary (RW-005: a
/// watched contract's address/kind are caller-chosen configuration, not a
/// `block-progress`/`indexed_event`/`contract_state` record).
fn cmd_watch_contract(flags: &HashMap<String, String>) -> ExitCode {
    let db = match require(flags, "db") {
        Ok(v) => v,
        Err(c) => return c,
    };
    let address = match require(flags, "address") {
        Ok(v) => v,
        Err(c) => return c,
    };
    let kind = match require(flags, "kind") {
        Ok(v) => v,
        Err(c) => return c,
    };
    let start_block_str = match require(flags, "start-block") {
        Ok(v) => v,
        Err(c) => return c,
    };
    let Ok(start_block) = start_block_str.parse::<u64>() else {
        eprintln!("--start-block must be a u64");
        return ExitCode::from(2);
    };
    let Ok(address_bytes) = hex::decode(address) else {
        eprintln!("--address must be hex");
        return ExitCode::from(2);
    };

    let conn = match rusqlite::Connection::open(db) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("opening {db}: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) =
        conn.execute_batch("CREATE TABLE IF NOT EXISTS watched_contract (address BLOB NOT NULL, kind TEXT NOT NULL, start_block INTEGER NOT NULL)")
    {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    if let Err(e) = conn.execute(
        "INSERT INTO watched_contract (address, kind, start_block) VALUES (?1, ?2, ?3)",
        params![address_bytes, kind, start_block as i64],
    ) {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    println!("{}", serde_json::json!({"status": "ok", "address": address, "kind": kind, "start_block": start_block}));
    ExitCode::SUCCESS
}

// --- index-block -----------------------------------------------------------

fn cmd_index_block(flags: &HashMap<String, String>) -> ExitCode {
    let db = match require(flags, "db") {
        Ok(v) => v,
        Err(c) => return c,
    };
    let mode_str = match require(flags, "mode") {
        Ok(v) => v,
        Err(c) => return c,
    };
    let Some(mode) = IndexMode::parse(mode_str) else {
        eprintln!("--mode must be 'active' or 'lazy', got '{mode_str}'");
        return ExitCode::from(2);
    };
    let input = flags.get("input").map_or("-", String::as_str);
    let body = match read_input(input) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("reading --input {input}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let store = match open_store(db) {
        Ok(s) => s,
        Err(c) => return c,
    };
    let mut state = ServerState { store, mode, chain_id: 1 };
    let response = server::handle_index_block(&mut state, &body);
    println!("{}", response.body);
    response_exit_code(response.status)
}

// --- export-state / import-state --------------------------------------------

fn cmd_export_state(flags: &HashMap<String, String>) -> ExitCode {
    let db = match require(flags, "db") {
        Ok(v) => v,
        Err(c) => return c,
    };
    let chain_id: u64 = flags.get("chain-id").and_then(|s| s.parse().ok()).unwrap_or(1);
    let out = flags.get("out").map_or("-", String::as_str);
    let store = match open_store(db) {
        Ok(s) => s,
        Err(c) => return c,
    };
    let state = ServerState { store, mode: IndexMode::Active, chain_id };
    let response = server::handle_checkpoint_export(&state, &format!("chainId={chain_id}"));
    if response.status != 200 {
        eprintln!("{}", response.body);
        return response_exit_code(response.status);
    }
    if let Err(e) = write_output(out, response.body.as_bytes()) {
        eprintln!("writing --out {out}: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn cmd_import_state(flags: &HashMap<String, String>) -> ExitCode {
    let db = match require(flags, "db") {
        Ok(v) => v,
        Err(c) => return c,
    };
    let input = flags.get("input").map_or("-", String::as_str);
    let body = match read_input(input) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("reading --input {input}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let store = match open_store(db) {
        Ok(s) => s,
        Err(c) => return c,
    };
    let mut state = ServerState { store, mode: IndexMode::Active, chain_id: 1 };
    let response = server::handle_checkpoint_import(&mut state, &body);
    println!("{}", response.body);
    response_exit_code(response.status)
}

// --- serve -------------------------------------------------------------------

/// Parses every repeated `--watch <addr_hex>@<start_block>` in `args` —
/// [`parse_flags`]'s `HashMap` collapses repeats of the same flag to the
/// last one, so a repeatable flag needs its own scan over the raw args
/// rather than going through that map. `kind` is left empty: RW-005
/// treats it as caller-chosen opaque text this crate never branches on,
/// and the CLI's `<addr_hex>@<start_block>` syntax has no room for one
/// (`watch-contract`'s standalone table is where a caller records one,
/// for registration bookkeeping unrelated to live polling).
fn parse_watch_contracts(args: &[String]) -> Result<Vec<WatchedContract>, ExitCode> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] != "--watch" {
            i += 1;
            continue;
        }
        let Some(value) = args.get(i + 1) else {
            eprintln!("--watch requires a value of the form <addr_hex>@<start_block>");
            return Err(ExitCode::from(2));
        };
        let Some((addr_hex, start_block_str)) = value.split_once('@') else {
            eprintln!("--watch value '{value}' must be <addr_hex>@<start_block>");
            return Err(ExitCode::from(2));
        };
        let Ok(address) = hex::decode(addr_hex) else {
            eprintln!("--watch address '{addr_hex}' is not valid hex");
            return Err(ExitCode::from(2));
        };
        let Ok(start_block) = start_block_str.parse::<u64>() else {
            eprintln!("--watch start_block '{start_block_str}' is not a valid u64");
            return Err(ExitCode::from(2));
        };
        out.push(WatchedContract { address, kind: String::new(), start_block });
        i += 2;
    }
    Ok(out)
}

/// The CLI's own default `ContractWatcher` for `serve --mode active
/// --rpc-url`: derives one `StateEntry` per event, keyed by `(contract,
/// topic0)` and valued at the event's raw `data` — a protocol-agnostic
/// pass-through (RW-005), not a decode of any specific contract's ABI. A
/// real deployment with protocol-specific decoding would supply its own
/// `ContractWatcher` instead of this one; this CLI has none to supply.
struct GenericLogContractWatcher;

impl ContractWatcher for GenericLogContractWatcher {
    fn handle_event(&self, event: &IndexedEvent) -> ContractWatcherOutput {
        ContractWatcherOutput {
            state_entries: vec![StateEntry {
                block_hash: event.block_hash.clone(),
                contract: event.contract.clone(),
                key: event.topic0.clone(),
                value: event.data.clone(),
            }],
            action_intents: vec![],
        }
    }
}

fn cmd_serve(args: &[String]) -> ExitCode {
    let flags = parse_flags(args);
    let db = match require(&flags, "db") {
        Ok(v) => v,
        Err(c) => return c,
    };
    let listen = flags.get("listen").map_or("127.0.0.1:0", String::as_str);
    let mode_str = flags.get("mode").map_or("active", String::as_str);
    let Some(mode) = IndexMode::parse(mode_str) else {
        eprintln!("--mode must be 'active' or 'lazy', got '{mode_str}'");
        return ExitCode::from(2);
    };
    let chain_id: u64 = flags.get("chain-id").and_then(|s| s.parse().ok()).unwrap_or(1);
    let watched = match parse_watch_contracts(args) {
        Ok(w) => w,
        Err(c) => return c,
    };

    let store = match open_store(db) {
        Ok(s) => s,
        Err(c) => return c,
    };
    let listener = match TcpListener::bind(listen) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("binding --listen {listen}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let addr = match listener.local_addr() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("reading bound --listen address: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Multi-contract active polling: a SEPARATE `SqliteWatcherStore`
    // connection against the same WAL-mode db file the HTTP server's own
    // `store` above connects to (RW-003's concurrent-connection model,
    // already proven by `rusqlite_ok`) drives a background
    // `ActivePoller` that continuously pulls from a live
    // `JsonRpcBlockSource` and persists through a real `WatcherEngine` —
    // never through the HTTP server's own request-handling path, so a
    // query the server answers and a block the poller just indexed can
    // never race inside one `ServerState`.
    let _poller = if let Some(rpc_url) = flags.get("rpc-url") {
        if watched.is_empty() {
            eprintln!("--rpc-url requires at least one --watch <addr_hex>@<start_block>");
            return ExitCode::from(2);
        }
        let poll_interval_ms: u64 = flags.get("poll-interval-ms").and_then(|s| s.parse().ok()).unwrap_or(200);
        let max_block_range: u64 = flags.get("max-block-range").and_then(|s| s.parse().ok()).unwrap_or(50_000);
        let poll_store = match open_store(db) {
            Ok(s) => s,
            Err(c) => return c,
        };
        let source = match JsonRpcBlockSource::connect_multi_contract(rpc_url, max_block_range, watched.clone()) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("connecting --rpc-url {rpc_url}: {e}");
                return ExitCode::FAILURE;
            }
        };
        let engine = WatcherEngine::new(source, GenericLogContractWatcher, poll_store);
        Some(ActivePoller::spawn(engine, Duration::from_millis(poll_interval_ms)))
    } else {
        None
    };

    println!("BOUND_ADDR={addr}");
    std::io::stdout().flush().ok();

    let state = Mutex::new(ServerState { store, mode, chain_id });
    server::serve_forever(&listener, &state);
    ExitCode::SUCCESS
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: rust-watcher <watch-contract|index-block|export-state|import-state|serve> [--flag value]...\n\
         serve additionally accepts: --rpc-url <url> --poll-interval-ms <ms> --max-block-range <n> \
         --watch <addr_hex>@<start_block> (repeatable) for live multi-contract active polling"
    );
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((subcommand, rest)) = args.split_first() else {
        return usage();
    };
    match subcommand.as_str() {
        "watch-contract" => cmd_watch_contract(&parse_flags(rest)),
        "index-block" => cmd_index_block(&parse_flags(rest)),
        "export-state" => cmd_export_state(&parse_flags(rest)),
        "import-state" => cmd_import_state(&parse_flags(rest)),
        "serve" => cmd_serve(rest),
        _ => usage(),
    }
}

