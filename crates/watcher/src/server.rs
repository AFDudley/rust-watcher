//! `crates/watcher/src/server.rs`: the HTTP query server (pebble rus-ca2,
//! deliverable 2) — pure `std::net::TcpListener` + `serde_json` + the
//! already-real `rusqlite`-backed [`crate::WatcherStore`], mirroring the
//! same hand-rolled HTTP/1.1 parsing
//! `crates/watcher/tests/rpc_mpt_e2e.rs`'s `FakeEthServer` already uses on
//! the client side of this crate's own `rpc.rs` adapter. No new
//! crates.io dependency: everything here is `std` plus deps this crate
//! already has.
//!
//! Routes: `GET /health`, `GET /latest-block`, `GET /v1/logs` (a
//! Ponder-style `{"items":[...],"pageInfo":{...}}` cursor feed), `GET
//! /events` (the same filter, a flat array), `GET /proof`, `GET
//! /checkpoint/export`, `POST /checkpoint/import`, `POST /index-block`.
//!
//! [`IndexMode`] is the one behavioral fork `--mode active|lazy` makes:
//! [`IndexMode::Active`] runs `POST /index-block` through the real
//! `rust_watcher_core_model::step` first, refusing a non-contiguous
//! (gap/gapped-ancestor) block with `409`, exactly like
//! [`crate::engine::WatcherEngine::index_block`] would. [`IndexMode::Lazy`]
//! skips that chain-linkage check entirely and persists the given block as
//! a standalone sparse entry regardless of whether it connects to anything
//! already indexed — "lazy on-demand sparse indexing": fetch one
//! historical block's logs on demand without having walked every block
//! before it.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::{json, Value};

use rust_watcher_core_model::{step, WatcherAction, WatcherRequest};

use crate::dto::{CheckpointSnapshotDto, EventOutputDto, IndexBlockRequestDto, IndexBlockResponseDto, ProofOutputDto};
use crate::traits::WatcherStore;
use crate::types::{BlockHash, BlockProgress, CheckpointSnapshot, IndexedEvent};

/// `active` validates `POST /index-block` against the canonical chain
/// before persisting; `lazy` persists exactly the block it is given,
/// unconditionally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexMode {
    Active,
    Lazy,
}

impl IndexMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(IndexMode::Active),
            "lazy" => Some(IndexMode::Lazy),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            IndexMode::Active => "active",
            IndexMode::Lazy => "lazy",
        }
    }
}

pub struct ServerState<S> {
    pub store: S,
    pub mode: IndexMode,
    pub chain_id: u64,
}

/// A parsed HTTP/1.1 request: method, path (no query string), the raw
/// query string, and the body bytes (empty for a bodyless method).
struct Request {
    method: String,
    path: String,
    query: String,
    body: Vec<u8>,
}

/// An HTTP status + JSON body pair. Public so `src/bin/rust-watcher.rs`'s
/// non-HTTP subcommands (`index-block`, `export-state`, `import-state`)
/// can drive the exact same handler functions this module's routing table
/// calls, rather than re-implementing their request/response shape.
pub struct Response {
    pub status: u16,
    pub body: String,
}

impl Response {
    fn json(status: u16, value: Value) -> Self {
        Response { status, body: value.to_string() }
    }

    fn ok(value: Value) -> Self {
        Self::json(200, value)
    }

    fn error(status: u16, message: impl std::fmt::Display) -> Self {
        Self::json(status, json!({ "error": message.to_string() }))
    }
}

/// Serializes `value` to a `200` JSON response, or a `500` naming `context`
/// if serialization itself fails (every DTO here is derived `Serialize`
/// over plain owned data, so this is not expected to fail in practice —
/// but ASP301 forbids assuming that with an `.unwrap()`/`.expect()`, so the
/// failure is a reported `Response` like any other instead of a panic).
fn ok_json(value: impl serde::Serialize, context: &str) -> Response {
    match serde_json::to_value(value) {
        Ok(v) => Response::ok(v),
        Err(e) => Response::error(500, format!("failed to serialize {context}: {e}")),
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        422 => "Unprocessable Entity",
        500 => "Internal Server Error",
        _ => "Unknown",
    }
}

/// Percent-decodes a query string component (`+` is NOT treated as space —
/// this is a plain query string, not an `application/x-www-form-urlencoded`
/// body). Malformed escapes pass through literally rather than erroring:
/// every query parameter this server reads is further validated by its own
/// typed parse (a decimal `u64`, a hex string) immediately after, so a
/// garbled escape just becomes a value that parse rejects.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| match kv.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(kv), String::new()),
        })
        .collect()
}

fn query_get<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn query_u64(params: &[(String, String)], key: &str, default: u64) -> Result<u64, Response> {
    match query_get(params, key) {
        None | Some("") => Ok(default),
        Some(v) => v.parse().map_err(|_| Response::error(400, format!("query parameter '{key}' is not a valid u64"))),
    }
}

// --- read a request off the wire --------------------------------------------

fn read_request(stream: &mut TcpStream) -> Option<Request> {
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
        if buf.len() > 1 << 20 {
            return None; // refuse an unreasonably large header rather than loop forever
        }
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split(' ');
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let (path, query) = target.split_once('?').map(|(p, q)| (p.to_string(), q.to_string())).unwrap_or((target, String::new()));

    let content_length: usize =
        lines.find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string())).and_then(|v| v.parse().ok()).unwrap_or(0);

    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = buf.get(header_end..header_end + content_length).unwrap_or_default().to_vec();

    Some(Request { method, path, query, body })
}

fn write_response(stream: &mut TcpStream, response: Response) {
    let http = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response.status,
        reason_phrase(response.status),
        response.body.len(),
        response.body,
    );
    let _ = stream.write_all(http.as_bytes());
}

// --- route handlers ----------------------------------------------------------

fn events_in_range<S: WatcherStore>(store: &S, from_block: u64, to_block: u64, contract: Option<&[u8]>) -> Result<Vec<IndexedEvent>, S::Error> {
    let chain = store.load_chain()?;
    let mut blocks: Vec<&BlockProgress> = chain.iter().filter(|bp| bp.number >= from_block && bp.number <= to_block).collect();
    blocks.sort_by_key(|bp| bp.number);
    let mut out = Vec::new();
    for bp in blocks {
        let mut events = store.list_events(&bp.hash)?;
        if let Some(c) = contract {
            events.retain(|e| e.contract == c);
        }
        out.extend(events);
    }
    Ok(out)
}

pub fn handle_health<S>(state: &ServerState<S>) -> Response {
    Response::ok(json!({ "status": "ok", "mode": state.mode.as_str() }))
}

pub fn handle_latest_block<S: WatcherStore>(state: &ServerState<S>) -> Response {
    match state.store.load_chain() {
        Ok(chain) => match chain.first() {
            Some(head) => Response::ok(json!({ "number": head.number, "hash": head.hash.val })),
            None => Response::ok(json!({ "number": Value::Null, "hash": Value::Null })),
        },
        Err(e) => Response::error(500, format!("{e:?}")),
    }
}

fn decode_contract_filter(params: &[(String, String)]) -> Result<Option<Vec<u8>>, Response> {
    match query_get(params, "contract") {
        None | Some("") => Ok(None),
        Some(hex_str) => hex::decode(hex_str).map(Some).map_err(|_| Response::error(400, "query parameter 'contract' is not valid hex")),
    }
}

pub fn handle_v1_logs<S: WatcherStore>(state: &ServerState<S>, query: &str) -> Response {
    let params = parse_query(query);
    let from_block = match query_u64(&params, "fromBlock", 0) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let to_block = match query_u64(&params, "toBlock", u64::MAX) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let contract = match decode_contract_filter(&params) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match events_in_range(&state.store, from_block, to_block, contract.as_deref()) {
        Ok(events) => {
            let items: Vec<EventOutputDto> = events.iter().map(EventOutputDto::from).collect();
            Response::ok(json!({
                "items": items,
                "pageInfo": { "fromBlock": from_block, "toBlock": to_block, "hasNextPage": false, "endCursor": Value::Null },
            }))
        }
        Err(e) => Response::error(500, format!("{e:?}")),
    }
}

pub fn handle_events<S: WatcherStore>(state: &ServerState<S>, query: &str) -> Response {
    let params = parse_query(query);
    let from_block = match query_u64(&params, "fromBlock", 0) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let to_block = match query_u64(&params, "toBlock", u64::MAX) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let contract = match decode_contract_filter(&params) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match events_in_range(&state.store, from_block, to_block, contract.as_deref()) {
        Ok(events) => {
            let out: Vec<EventOutputDto> = events.iter().map(EventOutputDto::from).collect();
            Response::ok(json!({ "events": out }))
        }
        Err(e) => Response::error(500, format!("{e:?}")),
    }
}

pub fn handle_proof<S: WatcherStore>(state: &ServerState<S>, query: &str) -> Response {
    let params = parse_query(query);
    let Some(block_hash_str) = query_get(&params, "blockHash") else {
        return Response::error(400, "missing required query parameter 'blockHash'");
    };
    let Ok(block_hash_val) = block_hash_str.parse::<u64>() else {
        return Response::error(400, "query parameter 'blockHash' is not a valid u64");
    };
    let key = match query_get(&params, "key") {
        Some(k) => match hex::decode(k) {
            Ok(b) => Some(b),
            Err(_) => return Response::error(400, "query parameter 'key' is not valid hex"),
        },
        None => None,
    };
    let kind_filter = query_get(&params, "kind");

    let block_hash = BlockHash { val: block_hash_val };
    let events = match state.store.list_events(&block_hash) {
        Ok(events) => events,
        Err(e) => return Response::error(500, format!("{e:?}")),
    };
    let found = events.iter().find(|e| {
        key.as_ref().is_none_or(|k| &e.proof.key == k)
            && kind_filter.is_none_or(|k| k == crate::dto::proof_kind_to_tag(e.proof.kind))
    });
    match found {
        Some(event) => {
            if !event.proof.verify() {
                return Response::error(500, "stored proof envelope failed verification");
            }
            ok_json(ProofOutputDto::from(&event.proof), "proof output")
        }
        None => Response::error(404, "no matching proof found for the given blockHash/kind/key"),
    }
}

pub fn handle_checkpoint_export<S: WatcherStore>(state: &ServerState<S>, query: &str) -> Response {
    let params = parse_query(query);
    let chain_id = match query_u64(&params, "chainId", state.chain_id) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match state.store.export_checkpoint(chain_id) {
        Ok(snapshot) => ok_json(CheckpointSnapshotDto::from(&snapshot), "checkpoint snapshot"),
        Err(e) => Response::error(404, format!("no checkpoint to export: {e:?}")),
    }
}

pub fn handle_checkpoint_import<S: WatcherStore>(state: &mut ServerState<S>, body: &[u8]) -> Response {
    let dto: CheckpointSnapshotDto = match serde_json::from_slice(body) {
        Ok(d) => d,
        Err(e) => return Response::error(400, format!("malformed checkpoint snapshot body: {e}")),
    };
    let snapshot: CheckpointSnapshot = match dto.into_snapshot() {
        Ok(s) => s,
        Err(e) => return Response::error(400, format!("{e}")),
    };
    if !snapshot.verify() {
        return Response::error(422, "checkpoint snapshot failed integrity verification (snapshot_hash does not match its own fields)");
    }
    match state.store.import_checkpoint(&snapshot) {
        Ok(()) => Response::ok(json!({ "status": "ok" })),
        Err(e) => Response::error(422, format!("{e:?}")),
    }
}

/// Persists `header`/`events` directly: an `apply_extend` for the fresh
/// head followed by one `apply_event_progress` per event (each proof
/// verified first, RW-004) — the same writes
/// [`crate::engine::WatcherEngine::index_block_and_drain`] performs, just
/// driven from an already-known event list instead of a live
/// [`crate::traits::BlockSource`]. Shared by both [`IndexMode`]s: `active`
/// calls this only after confirming via `step` that the block is not a
/// gap; `lazy` calls it unconditionally.
fn apply_block_direct<S: WatcherStore>(store: &mut S, header: &rust_watcher_core_model::BlockHeader, events: &[IndexedEvent]) -> Result<u64, S::Error> {
    let progress = BlockProgress {
        hash: header.hash.clone(),
        parent_hash: header.parent_hash.clone(),
        number: header.number,
        num_events: events.len() as u64,
        last_processed_event_index: 0,
        is_complete: events.is_empty(),
        is_pruned: false,
    };
    store.apply_extend(&progress)?;
    for (i, event) in events.iter().enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        let processed = (i + 1) as u64;
        store.apply_event_progress(event, processed, processed == events.len() as u64)?;
    }
    Ok(events.len() as u64)
}
/// Wraps an `IndexBlockResponseDto` into a `200` response via [`ok_json`] —
/// shared by every `/index-block` outcome branch below (`lazy`'s single
/// path plus `active`'s `noop_duplicate`/`rollback_and_extend`/`extend`).
fn index_block_response(action: &str, indexed_events: u64) -> Response {
    ok_json(IndexBlockResponseDto { action: action.to_string(), indexed_events }, "index-block response")
}

pub fn handle_index_block<S: WatcherStore>(state: &mut ServerState<S>, body: &[u8]) -> Response {
    let dto: IndexBlockRequestDto = match serde_json::from_slice(body) {
        Ok(d) => d,
        Err(e) => return Response::error(400, format!("malformed index-block request body: {e}")),
    };
    let header = rust_watcher_core_model::BlockHeader::from(&dto.header);
    let block_hash = header.hash.clone();
    let events: Vec<IndexedEvent> = match dto.events.into_iter().map(|e| e.into_event(block_hash.clone(), header.number)).collect() {
        Ok(v) => v,
        Err(e) => return Response::error(400, format!("{e}")),
    };
    for event in &events {
        if !event.proof.verify() {
            return Response::error(422, format!("event at log_index {} carries a proof envelope that fails verification", event.log_index));
        }
    }

    match state.mode {
        IndexMode::Lazy => match apply_block_direct(&mut state.store, &header, &events) {
            Ok(n) => index_block_response("lazy_applied", n),
            Err(e) => Response::error(500, format!("{e:?}")),
        },
        IndexMode::Active => {
            let chain = match state.store.load_chain() {
                Ok(c) => c,
                Err(e) => return Response::error(500, format!("{e:?}")),
            };
            let num_events = events.len() as u64;
            let result = step(&chain, &WatcherRequest::IncomingHeader { header: header.clone(), num_events });
            match &result.action {
                WatcherAction::RejectGap => Response::error(409, "header does not connect to the recorded canonical chain"),
                WatcherAction::NoopDuplicate => index_block_response("noop_duplicate", 0),
                WatcherAction::RollbackAndExtend { depth } => {
                    let removed: Vec<BlockHash> = chain[..*depth as usize].iter().map(|bp| bp.hash.clone()).collect();
                    if let Err(e) = state.store.rollback_blocks(&removed) {
                        return Response::error(500, format!("{e:?}"));
                    }
                    match apply_block_direct(&mut state.store, &header, &events) {
                        Ok(n) => index_block_response("rollback_and_extend", n),
                        Err(e) => Response::error(500, format!("{e:?}")),
                    }
                }
                WatcherAction::Extend => match apply_block_direct(&mut state.store, &header, &events) {
                    Ok(n) => index_block_response("extend", n),
                    Err(e) => Response::error(500, format!("{e:?}")),
                },
                WatcherAction::ResumeEvent => Response::error(500, "unreachable: IncomingHeader never yields ResumeEvent"),
            }
        }
    }
}

/// Locks `state`, recovering the guard even if a previous request's
/// handler panicked while holding it (poisoning the mutex): one
/// misbehaving request must not deny service to every request after it.
/// `rusqlite::Transaction` commits atomically, so a panic mid-handler
/// leaves the store itself consistent — there is no partially-written
/// invariant in `ServerState` for a recovered guard to expose.
fn lock_state<S>(state: &Mutex<ServerState<S>>) -> MutexGuard<'_, ServerState<S>> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn route<S: WatcherStore>(state: &Mutex<ServerState<S>>, req: &Request) -> Response {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") => handle_health(&lock_state(state)),
        ("GET", "/latest-block") => handle_latest_block(&lock_state(state)),
        ("GET", "/v1/logs") => handle_v1_logs(&lock_state(state), &req.query),
        ("GET", "/events") => handle_events(&lock_state(state), &req.query),
        ("GET", "/proof") => handle_proof(&lock_state(state), &req.query),
        ("GET", "/checkpoint/export") => handle_checkpoint_export(&lock_state(state), &req.query),
        ("POST", "/checkpoint/import") => handle_checkpoint_import(&mut lock_state(state), &req.body),
        ("POST", "/index-block") => handle_index_block(&mut lock_state(state), &req.body),
        _ => Response::error(404, format!("no route for {} {}", req.method, req.path)),
    }
}

/// Binds `listener` and serves requests sequentially (one at a time, like
/// `tests/rpc_mpt_e2e.rs`'s `FakeEthServer`) until `should_stop` returns
/// `true`. `listener` must already be in non-blocking mode so the stop
/// check is actually reachable between connections.
pub fn serve<S: WatcherStore>(listener: &TcpListener, state: &Mutex<ServerState<S>>, mut should_stop: impl FnMut() -> bool) {
    loop {
        if should_stop() {
            return;
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                // BSD/macOS `accept()` inherits O_NONBLOCK from a
                // nonblocking `TcpListener` (unlike Linux); reset it so a
                // caller that passes a nonblocking `listener` (per this
                // function's own doc comment above) never hands
                // `read_request`/`write_response` a stream that can
                // return `WouldBlock` mid-request.
                let _ = stream.set_nonblocking(false);
                stream.set_nodelay(true).ok();
                if let Some(req) = read_request(&mut stream) {
                    let response = route(state, &req);
                    write_response(&mut stream, response);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(std::time::Duration::from_millis(2)),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(2)),
        }
    }
}

/// Serves forever — the shape the `serve` CLI subcommand runs as its
/// foreground loop.
pub fn serve_forever<S: WatcherStore>(listener: &TcpListener, state: &Mutex<ServerState<S>>) {
    serve(listener, state, || false);
}
