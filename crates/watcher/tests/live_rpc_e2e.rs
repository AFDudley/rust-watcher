//! Pebble rus-8da deliverable 4: a loopback HTTP/1.1 chunked JSON-RPC
//! server ([`FakeEthNode`]) exercising every capability this pebble adds
//! to `rust_watcher::rpc::JsonRpcBlockSource` — a URL with a non-root
//! path, `Transfer-Encoding: chunked` responses, a real receipt-trie
//! proof rebuilt from `debug_getRawReceipts` + cross-checked against
//! `receiptsRoot`, multi-contract `eth_getLogs` filtering, and an atomic
//! multi-contract reorg cascade — plus the compiled `rust-watcher` CLI's
//! `serve --mode active --rpc-url` background active poller end-to-end
//! against a real running HTTP server.
//!
//! Each `#[test]` function name here is also what `scripts/gate.sh
//! --verify-live-rpc` invokes by exact name to populate its flat JSON
//! flags (`chunked_rpc_ok`, `receipt_mpt_verified`,
//! `multi_contract_reorg_cascade_ok`, `active_poll_live_http_ok`), the
//! same pattern `rpc_mpt_e2e.rs`/`watcher_e2e.rs`/`server_cli_e2e.rs`
//! already use for their own `--verify-*` modes.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use rust_watcher::rpc::{JsonRpcBlockSource, RpcError};
use rust_watcher::sqlite::count_indexed_events;
use rust_watcher::{
    receipt_trie_root_and_proof, BlockHash, ContractWatcher, ContractWatcherOutput, IndexedEvent, ProofKind,
    SqliteWatcherStore, StateEntry, WatchedContract, WatcherAction, WatcherEngine, WatcherStore,
};

// --- shared fixtures ---------------------------------------------------------

/// A unique scratch sqlite db path per test, cleaned up on drop (mirrors
/// `tests/rpc_mpt_e2e.rs`'s `SqliteFixture`).
struct SqliteFixture {
    path: PathBuf,
}

impl SqliteFixture {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("rus8da-live-{name}-{}-{nanos}.db", std::process::id()));
        Self::wipe(&path);
        Self { path }
    }

    fn wipe(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    fn open(&self) -> SqliteWatcherStore {
        SqliteWatcherStore::open(&self.path).expect("opening the sqlite watcher store must succeed")
    }
}

impl Drop for SqliteFixture {
    fn drop(&mut self) {
        Self::wipe(&self.path);
    }
}

struct DummyContractWatcher;

impl ContractWatcher for DummyContractWatcher {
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

fn hex0x(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(bytes))
}

fn parse_hex_u64(s: &str) -> u64 {
    u64::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(0)
}

/// The real receipts-trie root for `receipts` — the same computation
/// `rust_watcher::rpc`'s live adapter performs client-side, used here to
/// make [`FakeEthNode`]'s `eth_getBlockByNumber` honestly report the
/// `receiptsRoot` its own `debug_getRawReceipts` response actually
/// commits to.
fn receipts_root(receipts: &[Vec<u8>]) -> [u8; 32] {
    receipt_trie_root_and_proof(receipts, 0).0
}

/// A realistic-size fixture receipt: a real RLP-encoded Ethereum receipt
/// is always well over 32 bytes (the `logsBloom` field alone is 256
/// bytes), so its leaf (and the branch nodes above it) are always
/// referenced by a 32-byte hash in a real receipt trie, never embedded
/// inline. A multi-leaf test trie built from genuinely tiny values (a
/// handful of bytes) hits a real `alloy_trie` embedded-child path
/// `verify_proof` does not expect a redundant stand-alone proof node
/// for; staying above that threshold, like a real node's receipts do,
/// is what keeps this fixture a faithful model rather than an
/// accidentally-passing toy.
fn mk_receipt(tag: u8) -> Vec<u8> {
    vec![tag; 60]
}

// --- FakeEthNode: a real loopback HTTP/1.1 JSON-RPC 2.0 server at /rpc,
// optionally serving every response `Transfer-Encoding: chunked` -------------

/// One block's receipts (opaque RLP byte strings, in transaction order)
/// plus the decoded logs anchored to it.
struct ChainBlock {
    hash: u64,
    parent: u64,
    receipts: Vec<Vec<u8>>,
    logs: Vec<LogFixture>,
}

#[derive(Clone)]
struct LogFixture {
    address: Vec<u8>,
    topic0: Vec<u8>,
    data: Vec<u8>,
    tx_hash: Vec<u8>,
    tx_index: u64,
}

#[derive(Default)]
struct NodeState {
    /// height -> block; a reorg mutates this map in place.
    chain: HashMap<u64, ChainBlock>,
    tip: u64,
    /// When set, `debug_getRawReceipts` serves a receipt list with its
    /// last byte flipped — `eth_getBlockByNumber`'s own `receiptsRoot`
    /// still reports the root of the TRUE, uncorrupted receipts (what a
    /// real node's header actually commits to), so a client that rebuilds
    /// the trie from the (corrupted) served receipts gets a genuinely
    /// different root than the one the header claims.
    corrupt_receipts: bool,
}

struct FakeEthNode {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    state: Arc<Mutex<NodeState>>,
}

impl FakeEthNode {
    /// `chunked`: every response this node serves uses
    /// `Transfer-Encoding: chunked` instead of `Content-Length` — the
    /// capability `chunked_rpc_ok` exercises.
    fn start(chunked: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("binding a loopback listener must succeed");
        listener.set_nonblocking(true).expect("set_nonblocking must succeed");
        let addr = listener.local_addr().expect("local_addr must succeed");
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(NodeState::default()));

        let stop_bg = stop.clone();
        let state_bg = state.clone();
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => handle_connection(stream, &state_bg, chunked),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(2)),
                    Err(_) => break,
                }
            }
        });

        Self { addr, stop, handle: Some(handle), state }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn put_block(&self, height: u64, hash: u64, parent: u64, receipts: Vec<Vec<u8>>, logs: Vec<LogFixture>) {
        let mut state = self.state.lock().unwrap();
        state.chain.insert(height, ChainBlock { hash, parent, receipts, logs });
        state.tip = state.tip.max(height);
    }

    /// Truncates the chain to heights `<= keep_up_to`, for a reorg test.
    fn truncate(&self, keep_up_to: u64) {
        let mut state = self.state.lock().unwrap();
        state.chain.retain(|h, _| *h <= keep_up_to);
        state.tip = keep_up_to;
    }

    fn set_corrupt_receipts(&self, corrupt: bool) {
        self.state.lock().unwrap().corrupt_receipts = corrupt;
    }
}

impl Drop for FakeEthNode {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_connection(mut stream: TcpStream, state: &Arc<Mutex<NodeState>>, chunked: bool) {
    stream.set_nodelay(true).ok();
    let Some((path, body)) = read_http_request(&mut stream) else { return };

    if path != "/rpc" {
        write_http_response(&mut stream, "HTTP/1.1 404 Not Found", "{}", chunked);
        return;
    }

    let Ok(request): Result<Value, _> = serde_json::from_slice(&body) else { return };
    let method = request.get("method").and_then(Value::as_str).unwrap_or_default();
    let params = request.get("params").cloned().unwrap_or(Value::Array(vec![]));
    let result = dispatch(method, &params, state);
    let response = json!({"jsonrpc": "2.0", "id": request.get("id").cloned().unwrap_or(Value::Null), "result": result}).to_string();
    write_http_response(&mut stream, "HTTP/1.1 200 OK", &response, chunked);
}

/// Reads one HTTP/1.1 request (`Content-Length`-framed; this node's
/// peer — `rust_watcher::rpc::JsonRpcClient` — never sends a chunked
/// *request*) and returns `(path, body)`.
fn read_http_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?;
    let path = request_line.split(' ').nth(1)?.to_string();
    let content_length: usize =
        lines.find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))?.parse().ok()?;
    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Some((path, buf[header_end..header_end + content_length].to_vec()))
}

/// Writes `body` either `Content-Length`-framed or, when `chunked`, split
/// across several `Transfer-Encoding: chunked` chunks — real multi-chunk
/// framing, not one chunk dressed up as "chunked".
fn write_http_response(stream: &mut TcpStream, status_line: &str, body: &str, chunked: bool) {
    if chunked {
        let mut out = format!("{status_line}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
        let bytes = body.as_bytes();
        let third = (bytes.len() / 3).max(1);
        let mut pos = 0;
        while pos < bytes.len() {
            let end = (pos + third).min(bytes.len());
            let part = &bytes[pos..end];
            out.push_str(&format!("{:x}\r\n", part.len()));
            out.push_str(std::str::from_utf8(part).expect("response body is valid utf-8 JSON"));
            out.push_str("\r\n");
            pos = end;
        }
        out.push_str("0\r\n\r\n");
        let _ = stream.write_all(out.as_bytes());
    } else {
        let http = format!("{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
        let _ = stream.write_all(http.as_bytes());
    }
}

fn dispatch(method: &str, params: &Value, state: &Arc<Mutex<NodeState>>) -> Value {
    let state = state.lock().unwrap();
    match method {
        "eth_blockNumber" => json!(format!("0x{:x}", state.tip)),
        "eth_getBlockByNumber" => {
            let number = params[0].as_str().map(parse_hex_u64).unwrap_or(0);
            match state.chain.get(&number) {
                Some(b) => json!({
                    "hash": format!("0x{:x}", b.hash),
                    "parentHash": format!("0x{:x}", b.parent),
                    "number": format!("0x{number:x}"),
                    "timestamp": format!("0x{number:x}"),
                    "receiptsRoot": hex0x(&receipts_root(&b.receipts)),
                }),
                None => Value::Null,
            }
        }
        "eth_getLogs" => {
            let from = params[0]["fromBlock"].as_str().map(parse_hex_u64).unwrap_or(0);
            let to = params[0]["toBlock"].as_str().map(parse_hex_u64).unwrap_or(0);
            let addr_filter: Option<Vec<Vec<u8>>> = params[0]["address"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().and_then(|s| hex::decode(s.trim_start_matches("0x")).ok())).collect());
            let mut out = Vec::new();
            for h in from..=to {
                let Some(b) = state.chain.get(&h) else { continue };
                for log in &b.logs {
                    if let Some(filter) = &addr_filter {
                        if !filter.contains(&log.address) {
                            continue;
                        }
                    }
                    out.push(json!({
                        "address": hex0x(&log.address),
                        "topics": [hex0x(&log.topic0)],
                        "data": hex0x(&log.data),
                        "transactionHash": hex0x(&log.tx_hash),
                        "transactionIndex": format!("0x{:x}", log.tx_index),
                        "blockNumber": format!("0x{h:x}"),
                    }));
                }
            }
            json!(out)
        }
        "debug_getRawReceipts" => {
            let hash_val = params[0].as_str().map(parse_hex_u64).unwrap_or(0);
            let block = state.chain.values().find(|b| b.hash == hash_val);
            match block {
                Some(b) => {
                    let mut receipts = b.receipts.clone();
                    if state.corrupt_receipts {
                        if let Some(last) = receipts.last_mut() {
                            if let Some(byte) = last.last_mut() {
                                *byte ^= 0xFF;
                            } else {
                                last.push(0xFF);
                            }
                        }
                    }
                    json!(receipts.iter().map(|r| hex0x(r)).collect::<Vec<_>>())
                }
                None => Value::Null,
            }
        }
        _ => Value::Null,
    }
}

// --- chunked_rpc_ok -----------------------------------------------------------

/// A URL with a non-root path (`http://host:port/rpc`) parses and
/// connects correctly, and a `Transfer-Encoding: chunked` HTTP/1.1
/// response (split across several real chunks) decodes correctly —
/// confirmed by a successfully parsed `eth_getBlockByNumber` response
/// over that connection. A request to the wrong path must genuinely fail,
/// proving the path component is load-bearing rather than ignored.
#[test]
fn chunked_rpc_ok() {
    let node = FakeEthNode::start(true);
    node.put_block(0, 500, 0, vec![b"r0".to_vec(), b"r1".to_vec()], vec![]);

    let good_url = format!("http://{}/rpc", node.addr());
    let watched = vec![WatchedContract { address: vec![0xAAu8; 20], kind: String::new(), start_block: 0 }];
    let mut source = JsonRpcBlockSource::connect_multi_contract(&good_url, 50_000, watched.clone())
        .expect("parsing a real http://host:port/path RPC URL must succeed");
    let header = source
        .try_next_header()
        .expect("a chunked (Transfer-Encoding: chunked) HTTP/1.1 JSON-RPC response must decode")
        .expect("a header must be delivered");
    assert_eq!(header.hash, BlockHash { val: 500 }, "the chunked-decoded eth_getBlockByNumber response must parse correctly");

    let wrong_url = format!("http://{}/", node.addr());
    let mut wrong_source =
        JsonRpcBlockSource::connect_multi_contract(&wrong_url, 50_000, watched).expect("the URL itself still parses");
    assert!(wrong_source.try_next_header().is_err(), "a request to the wrong HTTP path must not succeed");
}

// --- receipt_mpt_verified ------------------------------------------------------

/// A real Ethereum receipt-trie Merkle-Patricia proof: built from a
/// node's `debug_getRawReceipts` response, keyed by the RLP-encoded
/// (unhashed) transaction index, cross-checked against that block's own
/// `receiptsRoot` header field, and genuinely verifiable via
/// `ProofEnvelope::verify`. A node serving a receipt list whose rebuilt
/// root no longer matches its own `receiptsRoot` is rejected at the
/// adapter boundary, not silently accepted.
#[test]
fn receipt_mpt_verified() {
    let node = FakeEthNode::start(false);
    let addr = vec![0x11u8; 20];
    let receipts = vec![mk_receipt(0), mk_receipt(1), mk_receipt(2)];
    let logs = vec![LogFixture {
        address: addr.clone(),
        topic0: b"topic0".to_vec(),
        data: b"log-data".to_vec(),
        tx_hash: vec![0xABu8; 32],
        tx_index: 1,
    }];
    node.put_block(0, 700, 0, receipts, logs);

    let url = format!("http://{}/rpc", node.addr());
    let watched = vec![WatchedContract { address: addr, kind: String::new(), start_block: 0 }];

    let mut source = JsonRpcBlockSource::connect_multi_contract(&url, 50_000, watched.clone()).unwrap();
    let header = source.try_next_header().unwrap().expect("a header must be delivered");
    let events = source.try_logs_for(&header.hash).expect("a valid, root-consistent receipt trie must be accepted");
    assert_eq!(events.len(), 1, "exactly the one watched contract's log must be delivered");
    assert_eq!(events[0].proof.kind, ProofKind::Receipt);
    assert!(events[0].proof.verify(), "a real receipt-trie inclusion proof must verify");

    // Tampered rejection: the node now serves a receipt list whose
    // rebuilt trie root no longer matches its own receiptsRoot.
    node.set_corrupt_receipts(true);
    let mut source2 = JsonRpcBlockSource::connect_multi_contract(&url, 50_000, watched).unwrap();
    let header2 = source2.try_next_header().unwrap().expect("a header must be delivered");
    let err = source2.try_logs_for(&header2.hash).expect_err("a tampered receipt list must be rejected");
    assert!(matches!(err, RpcError::ReceiptRootMismatch), "the rejection must be a receipt-root mismatch, got {err:?}");
}

// --- multi_contract_reorg_cascade_ok -------------------------------------------

/// Two watched contracts' events, both derived from the same blocks'
/// receipt-trie proofs, are indexed through a real `WatcherEngine` + a
/// real `SqliteWatcherStore`, then a live 2-block fork reorg atomically
/// cascades BOTH contracts' orphaned events away (`ON DELETE CASCADE`)
/// while the new fork head's events for both contracts land correctly —
/// confirmed independently via `count_indexed_events` and
/// `list_events`.
#[test]
fn multi_contract_reorg_cascade_ok() {
    let node = FakeEthNode::start(false);
    let addr_a = vec![0xA1u8; 20];
    let addr_b = vec![0xB2u8; 20];
    let watched =
        vec![WatchedContract { address: addr_a.clone(), kind: String::new(), start_block: 0 }, WatchedContract { address: addr_b.clone(), kind: String::new(), start_block: 0 }];

    let mk_receipts = || vec![mk_receipt(0), mk_receipt(1)];
    let mk_logs = |addr_a: &[u8], addr_b: &[u8], tag: u8| {
        vec![
            LogFixture { address: addr_a.to_vec(), topic0: vec![0x70, tag], data: vec![tag, 0xA], tx_hash: vec![0xA, tag], tx_index: 0 },
            LogFixture { address: addr_b.to_vec(), topic0: vec![0x70, tag], data: vec![tag, 0xB], tx_hash: vec![0xB, tag], tx_index: 1 },
        ]
    };

    node.put_block(0, 100, 0, mk_receipts(), vec![]);
    node.put_block(1, 101, 100, mk_receipts(), mk_logs(&addr_a, &addr_b, 1));
    node.put_block(2, 102, 101, mk_receipts(), mk_logs(&addr_a, &addr_b, 2));
    node.put_block(3, 103, 102, mk_receipts(), mk_logs(&addr_a, &addr_b, 3));

    let fixture = SqliteFixture::new("multi-contract-reorg");
    let store = fixture.open();
    let url = format!("http://{}/rpc", node.addr());
    let source = JsonRpcBlockSource::connect_multi_contract(&url, 50_000, watched).unwrap();
    let mut engine = WatcherEngine::new(source, DummyContractWatcher, store);

    let actions = engine.run_to_tip().expect("ingesting the initial canonical chain must succeed");
    assert_eq!(actions, vec![WatcherAction::Extend; 4]);

    assert_eq!(count_indexed_events(engine.store(), &BlockHash { val: 102 }).unwrap(), 2, "both watched contracts' events for block 102");
    assert_eq!(count_indexed_events(engine.store(), &BlockHash { val: 103 }).unwrap(), 2, "both watched contracts' events for block 103");

    // Live fork: heights 2 and 3 are replaced by a competing fork with
    // different hashes and different derived values, for both contracts.
    node.truncate(1);
    node.put_block(2, 202, 101, mk_receipts(), mk_logs(&addr_a, &addr_b, 12));
    node.put_block(3, 203, 202, mk_receipts(), mk_logs(&addr_a, &addr_b, 13));

    let actions = engine.run_to_tip().expect("ingesting the fork must succeed");
    assert!(actions.iter().any(|a| matches!(a, WatcherAction::RollbackAndExtend { depth: 2 })), "the fork must be a 2-block rollback: {actions:?}");

    assert_eq!(count_indexed_events(engine.store(), &BlockHash { val: 102 }).unwrap(), 0, "both contracts' orphaned events must cascade away");
    assert_eq!(count_indexed_events(engine.store(), &BlockHash { val: 103 }).unwrap(), 0, "both contracts' orphaned events must cascade away");
    assert_eq!(count_indexed_events(engine.store(), &BlockHash { val: 202 }).unwrap(), 2, "both contracts' new fork-head events must be recorded");
    assert_eq!(count_indexed_events(engine.store(), &BlockHash { val: 203 }).unwrap(), 2, "both contracts' new fork-head events must be recorded");

    let mut contracts: Vec<Vec<u8>> = engine.store().list_events(&BlockHash { val: 202 }).unwrap().into_iter().map(|e| e.contract).collect();
    contracts.sort();
    let mut expected = vec![addr_a, addr_b];
    expected.sort();
    assert_eq!(contracts, expected, "the surviving fork-head block must carry an event for each watched contract, not just one");
}

// --- active_poll_live_http_ok ---------------------------------------------------

/// The compiled `rust-watcher` CLI's `serve --mode active --rpc-url
/// <url> --poll-interval-ms <ms> --watch <addr>@<start> --watch
/// <addr>@<start>` (a real subprocess) runs a background active poller
/// that continuously pulls from a real loopback `FakeEthNode` and
/// persists through a real `WatcherEngine`, with no manual `POST
/// /index-block` submission — confirmed by polling the SAME server's own
/// `GET /events` HTTP endpoint until both watched contracts' events show
/// up.
#[test]
fn active_poll_live_http_ok() {
    let node = FakeEthNode::start(false);
    let addr_a = vec![0xC3u8; 20];
    let addr_b = vec![0xD4u8; 20];
    let receipts = vec![mk_receipt(0), mk_receipt(1)];
    let logs = vec![
        LogFixture { address: addr_a.clone(), topic0: vec![0x70, 1], data: vec![1, 0xA], tx_hash: vec![0xA, 1], tx_index: 0 },
        LogFixture { address: addr_b.clone(), topic0: vec![0x70, 1], data: vec![1, 0xB], tx_hash: vec![0xB, 1], tx_index: 1 },
    ];
    node.put_block(0, 900, 0, receipts, logs);

    let db = SqliteFixture::new("active-poll-live-http");
    let rpc_url = format!("http://{}/rpc", node.addr());
    let bin = env!("CARGO_BIN_EXE_rust-watcher");
    let mut child: Child = Command::new(bin)
        .args([
            "serve",
            "--db",
            db.path.to_str().expect("scratch db path is valid utf-8"),
            "--listen",
            "127.0.0.1:0",
            "--mode",
            "active",
            "--rpc-url",
            &rpc_url,
            "--poll-interval-ms",
            "20",
            "--watch",
            &format!("{}@0", hex::encode(&addr_a)),
            "--watch",
            &format!("{}@0", hex::encode(&addr_b)),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawning the compiled rust-watcher binary must succeed");

    let stdout = child.stdout.take().expect("child stdout was piped");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("reading the BOUND_ADDR= line from rust-watcher serve");
    let server_addr = line.trim().strip_prefix("BOUND_ADDR=").unwrap_or_else(|| panic!("expected a BOUND_ADDR= line, got: {line:?}")).to_string();

    let get_events = |contract_hex: &str| -> Vec<Value> {
        let mut stream = TcpStream::connect(&server_addr).expect("connecting to the live server must succeed");
        stream.set_nodelay(true).ok();
        let req = format!("GET /events?contract={contract_hex} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).expect("writing the request must succeed");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).expect("reading the response must succeed");
        let text = String::from_utf8_lossy(&buf).into_owned();
        let (_head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), "{}"));
        let parsed: Value = serde_json::from_str(body).unwrap_or(json!({"events": []}));
        parsed["events"].as_array().cloned().unwrap_or_default()
    };

    let deadline = Instant::now() + Duration::from_secs(10);
    let (mut events_a, mut events_b) = (Vec::new(), Vec::new());
    while Instant::now() < deadline {
        events_a = get_events(&hex::encode(&addr_a));
        events_b = get_events(&hex::encode(&addr_b));
        if !events_a.is_empty() && !events_b.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    let _ = child.kill();
    let _ = child.wait();

    assert!(!events_a.is_empty(), "the background active poller must have indexed watched contract A's event via the live HTTP server");
    assert!(!events_b.is_empty(), "the background active poller must have indexed watched contract B's event via the live HTTP server");
}
