//! Adapter integration oracle for pebble rus-27d: drives
//! [`rust_watcher::sqlite::SqliteWatcherStore`] (a real `rusqlite`
//! connection) and [`rust_watcher::rpc::JsonRpcBlockSource`] (a real
//! HTTP/1.1 JSON-RPC 2.0 client over `std::net::TcpStream`) against a real
//! loopback TCP JSON-RPC server this file also implements —
//! [`FakeEthServer`] is a real server exercising real code on both ends of
//! the socket, not a mock of either.
//!
//! Each `#[test]` function name here is also what `scripts/gate.sh
//! --verify-adapters` invokes by exact name to populate its flat JSON flags
//! (`rusqlite_ok`, `mpt_proof_ok`, `rpc_chunking_ok`, `rpc_reorg_ok`).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use alloy_trie::{proof::ProofRetainer, HashBuilder, Nibbles};
use serde_json::{json, Value};
use rust_watcher::rpc::JsonRpcBlockSource;
use rust_watcher::sqlite::count_indexed_events;
use rust_watcher::{
    BlockHash, BlockSource, ContractWatcher, ContractWatcherOutput, IndexedEvent, ProofEnvelope, ProofKind, SqliteWatcherStore,
    StateEntry, WatcherAction, WatcherEngine, WatcherStore,
};

// --- shared fixtures -----------------------------------------------------

/// A unique scratch sqlite db path per test, cleaned up on drop (mirrors
/// `tests/watcher_e2e.rs`'s `SqliteFixture`).
struct SqliteFixture {
    path: PathBuf,
}

impl SqliteFixture {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let path = std::env::temp_dir().join(format!("rus27d-watcher-{name}-{}-{nanos}.db", std::process::id()));
        Self::wipe(&path);
        Self { path }
    }

    fn wipe(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    fn open(&self) -> Result<SqliteWatcherStore, Box<dyn std::error::Error>> {
        Ok(SqliteWatcherStore::open(&self.path)?)
    }
}

impl Drop for SqliteFixture {
    fn drop(&mut self) {
        Self::wipe(&self.path);
    }
}

/// Builds a real single-leaf Ethereum Merkle-Patricia trie whose path is
/// `keccak256(key)` (mirrors `ProofEnvelope::verify`'s own hashing)
/// containing `value`, returning `(root, proof_nodes)`.
fn build_leaf_proof(key: &[u8], value: &[u8]) -> ([u8; 32], Vec<Vec<u8>>) {
    let path = alloy_primitives::keccak256(key);
    let nibbles = Nibbles::unpack(path);
    let retainer = ProofRetainer::from_iter([nibbles.clone()]);
    let mut hash_builder = HashBuilder::default().with_proof_retainer(retainer);
    hash_builder.add_leaf(nibbles, value);
    let root = hash_builder.root();
    let nodes: Vec<Vec<u8>> = hash_builder.take_proof_nodes().into_nodes_sorted().into_iter().map(|(_, n)| n.to_vec()).collect();
    (root.0, nodes)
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

// --- FakeEthServer: a real loopback TCP HTTP/1.1 JSON-RPC 2.0 server ------

/// One block's log + the real per-block storage trie fixture backing its
/// `eth_getProof` response.
struct BlockFixture {
    hash: u64,
    parent: u64,
    log_data: Vec<u8>,
    value: Vec<u8>,
    root: [u8; 32],
    proof_nodes: Vec<Vec<u8>>,
}

#[derive(Default)]
struct ServerState {
    /// height -> fixture; a reorg mutates this map in place.
    chain: HashMap<u64, BlockFixture>,
    tip: u64,
    watched_address: Vec<u8>,
    watched_storage_key: Vec<u8>,
    get_logs_calls: Vec<(u64, u64)>,
    /// When set, every `eth_getProof` response has this many bytes of its
    /// last proof node corrupted — exercises `mpt_proof_ok`'s "a tampered
    /// proof served by the node is rejected" path through the real RPC
    /// decode.
    corrupt_proofs: bool,
}

struct FakeEthServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    state: Arc<Mutex<ServerState>>,
}

impl FakeEthServer {
    fn start() -> Result<Self, Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(ServerState::default()));

        let stop_bg = stop.clone();
        let state_bg = state.clone();
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => handle_connection(stream, &state_bg),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(2)),
                    Err(_) => break,
                }
            }
        });

        Ok(Self { addr, stop, handle: Some(handle), state })
    }

    fn host(&self) -> String {
        self.addr.ip().to_string()
    }

    fn port(&self) -> u16 {
        self.addr.port()
    }

    fn set_watched(&self, address: Vec<u8>, storage_key: Vec<u8>) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.watched_address = address;
        state.watched_storage_key = storage_key;
    }

    /// Inserts (or overwrites, for a reorg) one block's fixture, building
    /// its real storage-trie proof for `value` over the server's currently
    /// configured watched address/key.
    fn put_block(&self, height: u64, hash: u64, parent: u64, log_data: Vec<u8>, value: Vec<u8>) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = state.watched_storage_key.clone();
        let (root, proof_nodes) = build_leaf_proof(&key, &value);
        state.chain.insert(height, BlockFixture { hash, parent, log_data, value, root, proof_nodes });
        state.tip = state.tip.max(height);
    }

    /// Truncates the chain to heights `<= keep_up_to`, for a reorg test.
    fn truncate(&self, keep_up_to: u64) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.chain.retain(|h, _| *h <= keep_up_to);
        state.tip = keep_up_to;
    }

    fn set_corrupt_proofs(&self, corrupt: bool) {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).corrupt_proofs = corrupt;
    }

    fn get_logs_calls(&self) -> Vec<(u64, u64)> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get_logs_calls.clone()
    }
}

impl Drop for FakeEthServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Nudge the accept() loop past its nonblocking poll promptly.
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn hex0x(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(bytes))
}

fn handle_connection(mut stream: TcpStream, state: &Arc<Mutex<ServerState>>) {
    // BSD/macOS `accept()` inherits O_NONBLOCK from a nonblocking
    // `TcpListener` (unlike Linux, where an accepted socket is always
    // blocking regardless of the listener's mode); left unset, the
    // subsequent blocking-style `read`/`write_all` calls below hit
    // `WouldBlock` on a short read instead of blocking for more data.
    let _ = stream.set_nonblocking(false);
    stream.set_nodelay(true).ok();
    let Some(body) = read_http_body(&mut stream) else { return };
    let Ok(request): Result<Value, _> = serde_json::from_slice(&body) else { return };
    let method = request.get("method").and_then(Value::as_str).unwrap_or_default();
    let params = request.get("params").cloned().unwrap_or(Value::Array(vec![]));
    let result = dispatch(method, &params, state);
    let response = json!({"jsonrpc": "2.0", "id": request.get("id").cloned().unwrap_or(Value::Null), "result": result}).to_string();
    let http = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response.len(),
        response,
    );
    let _ = stream.write_all(http.as_bytes());
}

fn read_http_body(stream: &mut TcpStream) -> Option<Vec<u8>> {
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
    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let content_length: usize =
        header_text.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))?.parse().ok()?;
    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Some(buf[header_end..header_end + content_length].to_vec())
}

fn dispatch(method: &str, params: &Value, state: &Arc<Mutex<ServerState>>) -> Value {
    let mut state = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match method {
        "eth_blockNumber" => json!(format!("0x{:x}", state.tip)),
        "eth_getBlockByNumber" => {
            let number = params[0].as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
            match state.chain.get(&number) {
                Some(b) => json!({
                    "hash": format!("0x{:x}", b.hash),
                    "parentHash": format!("0x{:x}", b.parent),
                    "number": format!("0x{number:x}"),
                    "timestamp": format!("0x{number:x}"),
                }),
                None => Value::Null,
            }
        }
        "eth_getLogs" => {
            let from = params[0]["fromBlock"].as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
            let to = params[0]["toBlock"].as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
            state.get_logs_calls.push((from, to));
            let address = state.watched_address.clone();
            let logs: Vec<Value> = (from..=to)
                .filter_map(|h| state.chain.get(&h).map(|b| (h, b.log_data.clone())))
                .map(|(h, data)| {
                    json!({
                        "address": hex0x(&address),
                        "topics": [hex0x(b"topic0-fixed")],
                        "data": hex0x(&data),
                        "transactionHash": format!("0x{:064x}", h),
                        "blockNumber": format!("0x{h:x}"),
                    })
                })
                .collect();
            json!(logs)
        }
        "eth_getProof" => {
            let address = params[0].as_str().map(|s| hex::decode(s.trim_start_matches("0x")).unwrap_or_default()).unwrap_or_default();
            let keys: Vec<String> = params[1].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
            let block_number =
                params[2].as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(state.tip);
            let Some(block) = state.chain.get(&block_number) else { return Value::Null };
            let mut nodes = block.proof_nodes.clone();
            if state.corrupt_proofs {
                if let Some(last) = nodes.last_mut() {
                    if let Some(byte) = last.last_mut() {
                        *byte ^= 0xFF;
                    }
                }
            }
            json!({
                "address": hex0x(&address),
                "storageHash": hex0x(&block.root),
                "storageProof": [{
                    "key": keys.first().cloned().unwrap_or_default(),
                    "value": hex0x(&block.value),
                    "proof": nodes.iter().map(|n| hex0x(n)).collect::<Vec<_>>(),
                }],
            })
        }
        _ => Value::Null,
    }
}

// --- rusqlite_ok -----------------------------------------------------------

/// Proves `SqliteWatcherStore` is a real `rusqlite::Connection` (WAL mode,
/// `ON DELETE CASCADE` genuinely removing derived rows, atomic checkpoint
/// export/import) by cross-checking every assertion through a SECOND, fully
/// independent `rusqlite::Connection` opened against the same database
/// file — not merely through the store's own `WatcherStore` methods.
#[test]
fn rusqlite_ok() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = SqliteFixture::new("rusqlite-ok");
    let mut store = fixture.open()?;

    let independent = rusqlite::Connection::open(fixture.path.as_path())?;
    let journal_mode: String = independent.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    assert_eq!(journal_mode, "wal", "SqliteWatcherStore::open must leave the database in WAL mode");

    let parent = rust_watcher::BlockProgress {
        hash: BlockHash { val: 1 },
        parent_hash: BlockHash { val: 0 },
        number: 1,
        num_events: 1,
        last_processed_event_index: 1,
        is_complete: true,
        is_pruned: false,
    };
    store.apply_extend(&parent)?;
    let key = b"rusqlite-ok-slot".to_vec();
    let value = b"rusqlite-ok-value".to_vec();
    let (root, proof_nodes) = build_leaf_proof(&key, &value);
    let proof = ProofEnvelope::new(BlockHash { val: 1 }, ProofKind::Storage, root, key, value, proof_nodes);
    let event = IndexedEvent { block_hash: BlockHash { val: 1 }, block_number: 1, tx_hash: vec![9], log_index: 0, contract: vec![1], topic0: vec![2], data: vec![3], proof };
    store.apply_event_progress(&event, 1, true)?;
    store.upsert_state(&[StateEntry { block_hash: BlockHash { val: 1 }, contract: vec![1], key: vec![2], value: vec![3] }])?;

    let independent_event_count: i64 = independent.query_row("SELECT COUNT(*) FROM indexed_event WHERE block_hash = 1", [], |r| r.get(0))?;
    assert_eq!(independent_event_count, 1, "the indexed_event row must be independently visible");
    let independent_state_count: i64 = independent.query_row("SELECT COUNT(*) FROM contract_state WHERE block_hash = 1", [], |r| r.get(0))?;
    assert_eq!(independent_state_count, 1, "the contract_state row must be independently visible");
    assert_eq!(count_indexed_events(&store, &BlockHash { val: 1 })?, 1);

    // ON DELETE CASCADE: deleting the parent block_progress row must
    // remove both derived rows, confirmed by the independent connection.
    store.rollback_blocks(&[BlockHash { val: 1 }])?;
    let after_event_count: i64 = independent.query_row("SELECT COUNT(*) FROM indexed_event WHERE block_hash = 1", [], |r| r.get(0))?;
    assert_eq!(after_event_count, 0, "ON DELETE CASCADE must have removed the indexed_event row");
    let after_state_count: i64 = independent.query_row("SELECT COUNT(*) FROM contract_state WHERE block_hash = 1", [], |r| r.get(0))?;
    assert_eq!(after_state_count, 0, "ON DELETE CASCADE must have removed the contract_state row");

    // Atomic checkpoint export/import round trip.
    let fresh = rust_watcher::BlockProgress {
        hash: BlockHash { val: 2 },
        parent_hash: BlockHash { val: 0 },
        number: 1,
        num_events: 0,
        last_processed_event_index: 0,
        is_complete: true,
        is_pruned: false,
    };
    store.apply_extend(&fresh)?;
    let checkpoint = store.export_checkpoint(7)?;
    assert!(checkpoint.verify());

    let target_fixture = SqliteFixture::new("rusqlite-ok-target");
    let mut target = target_fixture.open()?;
    target.import_checkpoint(&checkpoint)?;
    assert_eq!(target.load_chain()?, store.load_chain()?);
    Ok(())
}

// --- mpt_proof_ok ------------------------------------------------------------

/// Real Ethereum Merkle-Patricia Trie proof verification: a freshly built
/// proof verifies, and `alloy_trie::proof::verify_proof` genuinely rejects
/// a tampered value, key, root, or proof node even when `ProofEnvelope::new`
/// recomputed a self-consistent commitment over the tampered fields (so the
/// rejection is cryptographic, not merely the content-address check) — both
/// directly, and through `JsonRpcBlockSource::fetch_proof` against a real
/// loopback `eth_getProof` response.
#[test]
fn mpt_proof_ok() -> Result<(), Box<dyn std::error::Error>> {
    let key = b"mpt-proof-ok-slot".to_vec();
    let value = b"mpt-proof-ok-value".to_vec();
    let (root, proof_nodes) = build_leaf_proof(&key, &value);

    let envelope = ProofEnvelope::new(BlockHash { val: 1 }, ProofKind::Storage, root, key.clone(), value.clone(), proof_nodes.clone());
    assert!(envelope.verify(), "a freshly built real inclusion proof must verify");

    let tampered_value = ProofEnvelope::new(BlockHash { val: 1 }, ProofKind::Storage, root, key.clone(), b"forged-value".to_vec(), proof_nodes.clone());
    assert!(!tampered_value.verify(), "a forged value must fail real trie verification even with a self-consistent commitment");

    let tampered_key = ProofEnvelope::new(BlockHash { val: 1 }, ProofKind::Storage, root, b"wrong-slot-name".to_vec(), value.clone(), proof_nodes.clone());
    assert!(!tampered_key.verify(), "a forged key must fail real trie verification even with a self-consistent commitment");

    let mut bad_root = root;
    bad_root[0] ^= 0xFF;
    let tampered_root = ProofEnvelope::new(BlockHash { val: 1 }, ProofKind::Storage, bad_root, key.clone(), value.clone(), proof_nodes.clone());
    assert!(!tampered_root.verify(), "a forged root must fail real trie verification even with a self-consistent commitment");

    let mut tampered_nodes = proof_nodes.clone();
    let last = tampered_nodes.len() - 1;
    *tampered_nodes[last].last_mut().ok_or("tampered proof node must have at least one byte")? ^= 0xFF;
    let tampered_node_env = ProofEnvelope::new(BlockHash { val: 1 }, ProofKind::Storage, root, key.clone(), value.clone(), tampered_nodes);
    assert!(!tampered_node_env.verify(), "a forged proof node must fail real trie verification even with a self-consistent commitment");

    // Through the real RPC decode path: a valid node-served proof verifies,
    // a node-served tampered proof does not.
    let server = FakeEthServer::start()?;
    server.set_watched(vec![0xAAu8; 20], key.clone());
    server.put_block(1, 1, 0, vec![], value.clone());

    let mut source = JsonRpcBlockSource::new(server.host(), server.port(), 1, 50_000, vec![0xAAu8; 20], key.clone());
    let _ = source.try_next_header()?; // populates block_number_of for height 1

    let envelope = source.fetch_proof(&BlockHash { val: 1 }, ProofKind::Storage, &key).ok_or("a valid served proof must parse")?;
    assert!(envelope.verify(), "a valid proof served over the real loopback RPC connection must verify");

    server.set_corrupt_proofs(true);
    let mut source2 = JsonRpcBlockSource::new(server.host(), server.port(), 1, 50_000, vec![0xAAu8; 20], key.clone());
    let _ = source2.try_next_header()?;
    let tampered_envelope = source2
        .fetch_proof(&BlockHash { val: 1 }, ProofKind::Storage, &key)
        .ok_or("a tampered-but-well-formed served proof must still parse")?;
    assert!(!tampered_envelope.verify(), "a proof tampered by the served node must fail real trie verification");
    Ok(())
}

// --- rpc_chunking_ok ---------------------------------------------------------

/// Automatic chunked `eth_getLogs`: a range wider than `max_block_range`
/// splits into multiple real RPC calls, each observed (via the real
/// loopback server's own call log) to be no wider than the configured cap,
/// and together tiling the requested range exactly with no gap or overlap.
#[test]
fn rpc_chunking_ok() -> Result<(), Box<dyn std::error::Error>> {
    let server = FakeEthServer::start()?;
    server.set_watched(vec![0xBBu8; 20], b"rpc-chunking-slot".to_vec());

    let max_block_range = 50_000u64;
    let source = JsonRpcBlockSource::new(server.host(), server.port(), 0, max_block_range, vec![0xBBu8; 20], b"rpc-chunking-slot".to_vec());

    let from = 0u64;
    let to = 125_000u64;
    let logs = source.fetch_logs_in_range(from, to).map_err(|e| format!("chunked eth_getLogs must succeed: {e}"))?;
    assert!(logs.is_empty(), "no blocks were registered, so every chunk must report zero logs");

    let mut calls = server.get_logs_calls();
    calls.sort_unstable();
    assert_eq!(calls.len(), 3, "a 125_001-block range at a 50_000 cap must split into exactly 3 eth_getLogs calls");
    for &(chunk_from, chunk_to) in &calls {
        assert!(chunk_to - chunk_from + 1 <= max_block_range, "no chunk may exceed max_block_range");
    }
    assert_eq!(calls[0], (0, 49_999));
    assert_eq!(calls[1], (50_000, 99_999));
    assert_eq!(calls[2], (100_000, 125_000));
    for pair in calls.windows(2) {
        assert_eq!(pair[0].1 + 1, pair[1].0, "chunks must tile the requested range with no gap or overlap");
    }
    Ok(())
}

// --- rpc_reorg_ok -------------------------------------------------------------

/// Live fork reorg driven entirely over the real loopback JSON-RPC
/// connection: `WatcherEngine` + a real `SqliteWatcherStore` ingest a
/// 3-block canonical chain (each block carrying a real event derived
/// through a real `eth_getProof`-sourced `ProofEnvelope`), the server then
/// mutates its canonical chain under a live fork at height 2,
/// `JsonRpcBlockSource` detects the divergence and re-delivers the
/// corrected header, and the resulting `RollbackAndExtend` cascades the
/// orphaned blocks' derived SQLite rows away — confirmed independently via
/// `count_indexed_events`.
#[test]
fn rpc_reorg_ok() -> Result<(), Box<dyn std::error::Error>> {
    let server = FakeEthServer::start()?;
    let watched_address = vec![0xCCu8; 20];
    let watched_key = b"rpc-reorg-slot".to_vec();
    server.set_watched(watched_address.clone(), watched_key.clone());

    server.put_block(0, 100, 0, vec![], b"genesis".to_vec());
    server.put_block(1, 101, 100, b"log-1".to_vec(), b"value-1".to_vec());
    server.put_block(2, 102, 101, b"log-2".to_vec(), b"value-2".to_vec());
    server.put_block(3, 103, 102, b"log-3".to_vec(), b"value-3".to_vec());

    let fixture = SqliteFixture::new("rpc-reorg");
    let store = fixture.open()?;
    let source = JsonRpcBlockSource::new(server.host(), server.port(), 0, 50_000, watched_address.clone(), watched_key.clone());
    let mut engine = WatcherEngine::new(source, DummyContractWatcher, store);

    let actions = engine.run_to_tip().map_err(|e| format!("ingesting the initial canonical chain must succeed: {e}"))?;
    assert_eq!(actions, vec![WatcherAction::Extend; 4]);

    let chain = engine.store().load_chain()?;
    assert_eq!(chain.len(), 4);
    assert_eq!(chain[0].hash, BlockHash { val: 103 });
    assert_eq!(count_indexed_events(engine.store(), &BlockHash { val: 102 })?, 1);
    assert_eq!(count_indexed_events(engine.store(), &BlockHash { val: 103 })?, 1);

    // Live fork: heights 2 and 3 are replaced by a competing fork with
    // different hashes and different derived values.
    server.truncate(1);
    server.put_block(2, 202, 101, b"log-2b".to_vec(), b"value-2b".to_vec());
    server.put_block(3, 203, 202, b"log-3b".to_vec(), b"value-3b".to_vec());

    let actions = engine.run_to_tip().map_err(|e| format!("ingesting the fork must succeed: {e}"))?;
    assert!(actions.iter().any(|a| matches!(a, WatcherAction::RollbackAndExtend { depth: 2 })), "the fork must be reported as a 2-block rollback: {actions:?}");

    let chain = engine.store().load_chain()?;
    assert_eq!(chain.len(), 4, "common ancestor (100, 101) plus the new fork head (202, 203)");
    assert_eq!(chain[0].hash, BlockHash { val: 203 }, "the new fork head must be canonical");

    assert_eq!(count_indexed_events(engine.store(), &BlockHash { val: 102 })?, 0, "the orphaned block's derived event must be cascaded away");
    assert_eq!(count_indexed_events(engine.store(), &BlockHash { val: 103 })?, 0, "the orphaned block's derived event must be cascaded away");
    assert_eq!(count_indexed_events(engine.store(), &BlockHash { val: 202 })?, 1, "the new fork head's own derived event must be recorded");
    assert_eq!(count_indexed_events(engine.store(), &BlockHash { val: 203 })?, 1, "the new fork head's own derived event must be recorded");

    let checkpoint = engine.export_checkpoint(1)?;
    assert!(
        checkpoint.state_entries.iter().all(|e| e.block_hash != BlockHash { val: 102 } && e.block_hash != BlockHash { val: 103 }),
        "no state entry derived from a rolled-back block may survive the reorg",
    );
    Ok(())
}
