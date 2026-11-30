//! Pebble rus-ca2 deliverable 4: integration tests exercising the compiled
//! `rust-watcher` CLI binary (`env!("CARGO_BIN_EXE_rust-watcher")` — a real
//! subprocess, not an in-process function call) and its live HTTP server,
//! backed by a real `rusqlite` WAL-mode `SqliteWatcherStore` on disk.
//!
//! Each `#[test]` function name here is also what
//! `scripts/gate.sh --verify-cli-conformance` invokes by exact name to
//! populate its flat JSON flags (`http_logs_ok`, `http_proof_ok`,
//! `cli_checkpoint_ok`, `lazy_index_ok`) — the same pattern
//! `watcher_e2e.rs`/`rpc_mpt_e2e.rs` already use for `--verify-watcher`/
//! `--verify-adapters`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use alloy_trie::{proof::ProofRetainer, HashBuilder, Nibbles};
use serde_json::{json, Value};

/// Builds a real single-leaf Ethereum Merkle-Patricia trie whose path is
/// `keccak256(key)` (mirrors `ProofEnvelope::verify`'s own hashing, and
/// `watcher_e2e.rs`/`rpc_mpt_e2e.rs`'s identically-named helper) containing
/// `value`, returning `(root, proof_nodes)` as hex strings — the exact
/// shape `dto::ProofInputDto` consumes over the wire.
fn build_leaf_proof_hex(key: &[u8], value: &[u8]) -> (String, Vec<String>) {
    let path = alloy_primitives::keccak256(key);
    let nibbles = Nibbles::unpack(path);
    let retainer = ProofRetainer::from_iter([nibbles.clone()]);
    let mut hash_builder = HashBuilder::default().with_proof_retainer(retainer);
    hash_builder.add_leaf(nibbles, value);
    let root = hash_builder.root();
    let nodes: Vec<String> = hash_builder.take_proof_nodes().into_nodes_sorted().into_iter().map(|(_, n)| hex::encode(n)).collect();
    (hex::encode(root.0), nodes)
}

fn event_dto(log_index: u64, key: &[u8], value: &[u8]) -> Value {
    let (root, proof_nodes) = build_leaf_proof_hex(key, value);
    json!({
        "log_index": log_index,
        "tx_hash": hex::encode([0xA, log_index as u8]),
        "contract": hex::encode([0xC0, log_index as u8]),
        "topic0": hex::encode([0x70, log_index as u8]),
        "data": hex::encode(value),
        "proof": { "kind": "storage", "root": root, "key": hex::encode(key), "value": hex::encode(value), "proof_nodes": proof_nodes },
    })
}

fn index_block_body(hash: u64, parent: u64, number: u64, events: Vec<Value>) -> String {
    json!({
        "header": { "hash": hash, "parent_hash": parent, "number": number, "timestamp": number },
        "events": events,
    })
    .to_string()
}

// --- a unique scratch sqlite db path per test, cleaned up on drop -----------

struct DbFixture {
    path: PathBuf,
}

impl DbFixture {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("rusca2-watcher-{name}-{}-{nanos}.db", std::process::id()));
        Self::wipe(&path);
        Self { path }
    }

    fn wipe(path: &Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }
}

impl Drop for DbFixture {
    fn drop(&mut self) {
        Self::wipe(&self.path);
    }
}

// --- a compiled `rust-watcher serve` child process + a tiny HTTP client ------

struct TestServer {
    child: Child,
    addr: String,
}

impl TestServer {
    fn start(db_path: &Path, mode: &str) -> Self {
        let bin = env!("CARGO_BIN_EXE_rust-watcher");
        let mut child = Command::new(bin)
            .args(["serve", "--db", db_path.to_str().expect("scratch db path is valid utf-8"), "--listen", "127.0.0.1:0", "--mode", mode])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawning the compiled rust-watcher binary must succeed");

        let stdout = child.stdout.take().expect("child stdout was piped");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("reading the BOUND_ADDR= line from rust-watcher serve");
        let addr = line.trim().strip_prefix("BOUND_ADDR=").unwrap_or_else(|| panic!("expected a BOUND_ADDR= line, got: {line:?}")).to_string();

        TestServer { child, addr }
    }

    /// Sends one HTTP/1.1 request over a fresh connection (the server
    /// always replies `Connection: close`) and returns `(status, body)`.
    fn request(&self, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
        let mut stream = TcpStream::connect(&self.addr).expect("connecting to the test server must succeed");
        stream.set_nodelay(true).ok();
        let body_bytes = body.unwrap_or_default().as_bytes();
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
        if !body_bytes.is_empty() {
            req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body_bytes.len()));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).expect("writing the request must succeed");
        stream.write_all(body_bytes).expect("writing the request body must succeed");

        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).expect("reading the response must succeed");
        let text = String::from_utf8_lossy(&buf).into_owned();
        let (head, resp_body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
        let status: u16 = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|s| s.parse().ok()).unwrap_or(0);
        (status, resp_body.to_string())
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_cli(args: &[&str], stdin: &[u8]) -> (i32, String, String) {
    let bin = env!("CARGO_BIN_EXE_rust-watcher");
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawning the compiled rust-watcher binary must succeed");
    child.stdin.take().expect("child stdin was piped").write_all(stdin).expect("writing to child stdin must succeed");
    let output = child.wait_with_output().expect("waiting on the child process must succeed");
    (output.status.code().unwrap_or(-1), String::from_utf8_lossy(&output.stdout).into_owned(), String::from_utf8_lossy(&output.stderr).into_owned())
}

// --- http_logs_ok --------------------------------------------------------------

/// `GET /health`, `GET /latest-block`, `GET /v1/logs`, `GET /events`
/// against a real running server backed by a real sqlite db: two blocks
/// indexed via `POST /index-block`, each carrying a real MPT-proved event,
/// and both query endpoints return exactly the expected, correctly
/// block-number/log-index-ordered, contract-filtered rows.
#[test]
fn http_logs_ok() {
    let db = DbFixture::new("http-logs");
    let server = TestServer::start(&db.path, "active");

    let (status, body) = server.request("GET", "/health", None);
    assert_eq!(status, 200, "GET /health: {body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["mode"], "active");

    let block0 = index_block_body(100, 0, 0, vec![event_dto(0, b"k0", b"v0")]);
    let (status, body) = server.request("POST", "/index-block", Some(&block0));
    assert_eq!(status, 200, "indexing block 0: {body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["action"], "extend");

    let block1 = index_block_body(101, 100, 1, vec![event_dto(0, b"k1a", b"v1a"), event_dto(1, b"k1b", b"v1b")]);
    let (status, body) = server.request("POST", "/index-block", Some(&block1));
    assert_eq!(status, 200, "indexing block 1: {body}");

    let (status, body) = server.request("GET", "/latest-block", None);
    assert_eq!(status, 200);
    let latest: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(latest["number"], 1);
    assert_eq!(latest["hash"], 101);

    let (status, body) = server.request("GET", "/v1/logs?fromBlock=0&toBlock=1", None);
    assert_eq!(status, 200, "GET /v1/logs: {body}");
    let parsed: Value = serde_json::from_str(&body).unwrap();
    let items = parsed["items"].as_array().expect("items is an array");
    assert_eq!(items.len(), 3, "expected 3 events across blocks 0 and 1, got: {items:?}");
    // ascending by (block_number, log_index): block 0's single event first.
    assert_eq!(items[0]["block_number"], 0);
    assert_eq!(items[1]["block_number"], 1);
    assert_eq!(items[1]["log_index"], 0);
    assert_eq!(items[2]["log_index"], 1);

    // /events: same filtering, flat array, plus a contract filter narrowing
    // to exactly one of block 1's two events.
    let contract_hex = hex::encode([0xC0, 1u8]);
    let (status, body) = server.request("GET", &format!("/events?fromBlock=1&toBlock=1&contract={contract_hex}"), None);
    assert_eq!(status, 200, "GET /events: {body}");
    let parsed: Value = serde_json::from_str(&body).unwrap();
    let events = parsed["events"].as_array().expect("events is an array");
    assert_eq!(events.len(), 1, "contract filter should narrow to exactly 1 event, got: {events:?}");
    assert_eq!(events[0]["log_index"], 1);
    assert_eq!(events[0]["data"], hex::encode(b"v1b"));
}

// --- http_proof_ok ---------------------------------------------------------

/// `GET /proof` returns a real, independently-verifiable
/// `ProofEnvelope` for a stored event's `(blockHash, kind, key)`, and 404s
/// for a key nothing was indexed under.
#[test]
fn http_proof_ok() {
    let db = DbFixture::new("http-proof");
    let server = TestServer::start(&db.path, "active");

    let key = b"proof-key".to_vec();
    let value = b"proof-value".to_vec();
    let block = index_block_body(200, 0, 0, vec![event_dto(0, &key, &value)]);
    let (status, body) = server.request("POST", "/index-block", Some(&block));
    assert_eq!(status, 200, "indexing block: {body}");

    let key_hex = hex::encode(&key);
    let (status, body) = server.request("GET", &format!("/proof?blockHash=200&kind=storage&key={key_hex}"), None);
    assert_eq!(status, 200, "GET /proof: {body}");
    let proof: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(proof["block_hash"], 200);
    assert_eq!(proof["kind"], "storage");
    assert_eq!(proof["value"], hex::encode(&value));
    assert!(!proof["proof_nodes"].as_array().expect("proof_nodes is an array").is_empty());
    assert!(!proof["commitment_hash"].as_str().expect("commitment_hash is a string").is_empty());

    let (status, body) = server.request("GET", "/proof?blockHash=200&kind=storage&key=deadbeef", None);
    assert_eq!(status, 404, "a key nothing was indexed under must 404, got {status}: {body}");
}

// --- cli_checkpoint_ok -----------------------------------------------------

/// CLI `export-state` / `import-state` round-trip (a real subprocess,
/// real files) plus tampered-snapshot rejection, both via the CLI and via
/// the live `GET /checkpoint/export` / `POST /checkpoint/import` HTTP
/// endpoints against a real running server.
#[test]
fn cli_checkpoint_ok() {
    let source_db = DbFixture::new("checkpoint-source");
    let target_db = DbFixture::new("checkpoint-target");
    let tamper_db = DbFixture::new("checkpoint-tamper");
    let scratch_dir = std::env::temp_dir();
    let out_path = scratch_dir.join(format!("rusca2-checkpoint-{}.json", std::process::id()));

    // Populate the source db with one block via the CLI itself.
    let block = index_block_body(300, 0, 0, vec![event_dto(0, b"ck", b"cv")]);
    let (code, stdout, stderr) =
        run_cli(&["index-block", "--db", source_db.path.to_str().unwrap(), "--mode", "active", "--input", "-"], block.as_bytes());
    assert_eq!(code, 0, "cli index-block failed: stdout={stdout} stderr={stderr}");

    // export-state -> file
    let (code, _stdout, stderr) =
        run_cli(&["export-state", "--db", source_db.path.to_str().unwrap(), "--chain-id", "42", "--out", out_path.to_str().unwrap()], &[]);
    assert_eq!(code, 0, "cli export-state failed: {stderr}");
    let exported = std::fs::read_to_string(&out_path).expect("export-state must have written --out");
    let exported_value: Value = serde_json::from_str(&exported).expect("exported checkpoint is valid JSON");
    assert_eq!(exported_value["chain_id"], 42);

    // import-state into a fresh db -> succeeds.
    let (code, stdout, stderr) =
        run_cli(&["import-state", "--db", target_db.path.to_str().unwrap(), "--input", out_path.to_str().unwrap()], &[]);
    assert_eq!(code, 0, "cli import-state (clean) failed: stdout={stdout} stderr={stderr}");

    // Tamper a field without updating snapshot_hash, then re-import -> rejected, nonzero exit.
    let mut tampered = exported_value.clone();
    tampered["progress"][0]["num_events"] = json!(9999);
    let tampered_path = scratch_dir.join(format!("rusca2-checkpoint-tampered-{}.json", std::process::id()));
    std::fs::write(&tampered_path, tampered.to_string()).unwrap();
    let (code, stdout, _stderr) = run_cli(&["import-state", "--db", tamper_db.path.to_str().unwrap(), "--input", tampered_path.to_str().unwrap()], &[]);
    assert_ne!(code, 0, "cli import-state must reject a tampered snapshot, got stdout={stdout}");
    assert!(stdout.contains("integrity"), "expected an integrity-failure message, got: {stdout}");
    let _ = std::fs::remove_file(&tampered_path);
    let _ = std::fs::remove_file(&out_path);

    // The same round trip, but driven entirely over live HTTP against a
    // running server (GET /checkpoint/export, POST /checkpoint/import).
    let http_source_db = DbFixture::new("checkpoint-http-source");
    let http_target_db = DbFixture::new("checkpoint-http-target");
    let (code, stdout, stderr) = run_cli(
        &["index-block", "--db", http_source_db.path.to_str().unwrap(), "--mode", "active", "--input", "-"],
        index_block_body(301, 0, 0, vec![]).as_bytes(),
    );
    assert_eq!(code, 0, "seeding http checkpoint source db failed: stdout={stdout} stderr={stderr}");

    let export_server = TestServer::start(&http_source_db.path, "active");
    let (status, body) = export_server.request("GET", "/checkpoint/export", None);
    assert_eq!(status, 200, "GET /checkpoint/export: {body}");
    drop(export_server);

    let import_server = TestServer::start(&http_target_db.path, "active");
    let (status, _) = import_server.request("POST", "/checkpoint/import", Some(&body));
    assert_eq!(status, 200, "POST /checkpoint/import (clean) should succeed");

    let mut http_tampered: Value = serde_json::from_str(&body).unwrap();
    http_tampered["head_number"] = json!(http_tampered["head_number"].as_u64().unwrap() + 1);
    let (status, err_body) = import_server.request("POST", "/checkpoint/import", Some(&http_tampered.to_string()));
    assert_eq!(status, 422, "POST /checkpoint/import must reject a tampered snapshot with 422, got {status}: {err_body}");
}

// --- lazy_index_ok ----------------------------------------------------------

/// `--mode lazy`'s `POST /index-block` persists a block that does not
/// connect to anything already recorded (a "gap" from the canonical
/// chain's point of view) — real sparse, on-demand indexing — and the
/// block's events are immediately queryable. The identical request against
/// a `--mode active` server is refused with `409`, proving the two modes
/// genuinely differ rather than one being an unused flag.
#[test]
fn lazy_index_ok() {
    let lazy_db = DbFixture::new("lazy-index");
    let lazy_server = TestServer::start(&lazy_db.path, "lazy");

    // A block at height 5 whose parent (999) was never indexed — a gap.
    let gap_block = index_block_body(500, 999, 5, vec![event_dto(0, b"lazy-k", b"lazy-v")]);
    let (status, body) = lazy_server.request("POST", "/index-block", Some(&gap_block));
    assert_eq!(status, 200, "lazy mode must accept a disconnected block, got {status}: {body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["action"], "lazy_applied");

    let (status, body) = lazy_server.request("GET", "/events?fromBlock=5&toBlock=5", None);
    assert_eq!(status, 200);
    let events = serde_json::from_str::<Value>(&body).unwrap()["events"].as_array().unwrap().clone();
    assert_eq!(events.len(), 1, "the sparsely-indexed block's event must be immediately queryable, got: {events:?}");
    assert_eq!(events[0]["data"], hex::encode(b"lazy-v"));

    // The exact same gapped block against an `active`-mode server that
    // already has an unrelated genesis recorded (so the gap is a genuine
    // chain-linkage violation, not merely "nothing indexed yet" — an
    // empty active chain always accepts its first header unconditionally,
    // same as `lazy`) must be rejected.
    let active_db = DbFixture::new("lazy-index-active-contrast");
    let active_server = TestServer::start(&active_db.path, "active");
    let genesis = index_block_body(1, 0, 0, vec![]);
    let (status, body) = active_server.request("POST", "/index-block", Some(&genesis));
    assert_eq!(status, 200, "seeding the active contrast db's genesis failed: {body}");
    let (status, body) = active_server.request("POST", "/index-block", Some(&gap_block));
    assert_eq!(status, 409, "active mode must reject the same disconnected block as a gap, got {status}: {body}");
}
