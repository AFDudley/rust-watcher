//! `JsonRpcBlockSource`: a [`BlockSource`] over a plain HTTP/1.1 JSON-RPC
//! 2.0 Ethereum node connection, using nothing more than
//! `std::net::TcpStream` + `serde_json`. This is the one adapter in this
//! crate that *does* speak a specific protocol's wire format (Ethereum's
//! `eth_*` JSON-RPC methods) — but it turns that wire format into the exact
//! same protocol-agnostic `BlockHeader` / `IndexedEvent` / `ProofEnvelope`
//! every other `BlockSource` produces (RW-005); nothing downstream of this
//! module ever sees an `eth_*` shape.
//!
//! Every JSON-RPC response is parsed exactly once, in [`JsonRpcClient::call`],
//! and every `eth_getProof` proof-node hex string is decoded and validated
//! as well-formed RLP trie-node structure exactly once, in
//! [`decode_and_validate_node`] — the stratum_3 "parse once at the
//! `rpc.rs`/`mpt` boundary" requirement.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;

use alloy_rlp::Decodable;
use alloy_trie::nodes::TrieNode;
use serde_json::{json, Value};

use crate::traits::BlockSource;
use crate::types::{BlockHash, BlockHeader, IndexedEvent, ProofEnvelope, ProofKind};

/// Every way a [`JsonRpcBlockSource`] call can fail.
#[derive(Debug)]
pub enum RpcError {
    Io(std::io::Error),
    Json(serde_json::Error),
    /// The HTTP response had no blank-line-terminated header block, or an
    /// unparseable/missing `Content-Length`.
    MalformedHttpResponse,
    /// The JSON-RPC envelope's own `error` field was set.
    JsonRpc { code: i64, message: String },
    /// A `result` field was missing, or did not have the shape this client
    /// expected for the method just called.
    UnexpectedShape(&'static str),
    /// A hex string in a response did not decode to valid RLP trie-node
    /// structure (the stratum_3 parse-at-the-boundary check).
    MalformedProofNode(alloy_rlp::Error),
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "json-rpc transport error: {e}"),
            Self::Json(e) => write!(f, "json-rpc response was not valid JSON: {e}"),
            Self::MalformedHttpResponse => write!(f, "malformed HTTP/1.1 response"),
            Self::JsonRpc { code, message } => write!(f, "json-rpc error {code}: {message}"),
            Self::UnexpectedShape(what) => write!(f, "json-rpc response missing or malformed field: {what}"),
            Self::MalformedProofNode(e) => write!(f, "eth_getProof returned a malformed RLP trie node: {e}"),
        }
    }
}

impl std::error::Error for RpcError {}

impl From<std::io::Error> for RpcError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<serde_json::Error> for RpcError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

/// Parses one RLP-encoded proof-node byte string as well-formed trie-node
/// structure (not yet checked against any root — that happens later, in
/// `ProofEnvelope::verify`). Rejecting a malformed node here, at the
/// boundary, means a `ProofEnvelope` this module constructs always holds
/// syntactically valid trie nodes even before cryptographic verification
/// runs.
fn decode_and_validate_node(bytes: &[u8]) -> Result<(), RpcError> {
    TrieNode::decode(&mut &bytes[..]).map(|_| ()).map_err(RpcError::MalformedProofNode)
}

fn hex_to_bytes(s: &str) -> Result<Vec<u8>, RpcError> {
    let s = s.strip_prefix("0x").unwrap_or(s);
    hex::decode(s).map_err(|_| RpcError::UnexpectedShape("expected a 0x-prefixed hex string"))
}

fn hex_to_32(s: &str) -> Result<[u8; 32], RpcError> {
    let bytes = hex_to_bytes(s)?;
    <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| RpcError::UnexpectedShape("expected a 32-byte 0x-prefixed hex string"))
}

fn hex_to_u64(s: &str) -> Result<u64, RpcError> {
    let s = s.strip_prefix("0x").unwrap_or(s);
    u64::from_str_radix(s, 16).map_err(|_| RpcError::UnexpectedShape("expected a 0x-prefixed hex quantity"))
}

fn as_str<'a>(v: &'a Value, what: &'static str) -> Result<&'a str, RpcError> {
    v.as_str().ok_or(RpcError::UnexpectedShape(what))
}

fn get<'a>(v: &'a Value, field: &'static str, what: &'static str) -> Result<&'a Value, RpcError> {
    v.get(field).ok_or(RpcError::UnexpectedShape(what))
}

/// Low-level HTTP/1.1 JSON-RPC 2.0 client over a fresh `TcpStream` per call.
struct JsonRpcClient {
    host: String,
    port: u16,
}

impl JsonRpcClient {
    fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
        let request = format!(
            "POST / HTTP/1.1\r\nHost: {}:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            self.host,
            self.port,
            body.len(),
            body,
        );

        let mut stream = TcpStream::connect((self.host.as_str(), self.port))?;
        stream.write_all(request.as_bytes())?;

        // Read the status line + headers first (growing the buffer one
        // read at a time until the blank-line terminator shows up), then
        // use the response's own `Content-Length` to read exactly the
        // remaining body bytes — not "read until EOF", which would also
        // work against this crate's own loopback test server but would
        // not against a real keep-alive-capable HTTP/1.1 peer.
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                break pos + 4;
            }
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                return Err(RpcError::MalformedHttpResponse);
            }
            buf.extend_from_slice(&chunk[..n]);
        };

        let header_text = String::from_utf8_lossy(&buf[..header_end]);
        let content_length: usize = header_text
            .lines()
            .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().to_string()))
            .ok_or(RpcError::MalformedHttpResponse)?
            .parse()
            .map_err(|_| RpcError::MalformedHttpResponse)?;

        while buf.len() < header_end + content_length {
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                return Err(RpcError::MalformedHttpResponse);
            }
            buf.extend_from_slice(&chunk[..n]);
        }

        let body_bytes = &buf[header_end..header_end + content_length];
        let envelope: Value = serde_json::from_slice(body_bytes)?;
        if let Some(err) = envelope.get("error") {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
            let message = err.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            return Err(RpcError::JsonRpc { code, message });
        }
        envelope.get("result").cloned().ok_or(RpcError::UnexpectedShape("missing top-level result"))
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// A [`BlockSource`] over a live Ethereum JSON-RPC 2.0 endpoint.
///
/// `watched_address` / `watched_storage_key` are the one account/slot this
/// adapter requests an `eth_getProof` inclusion proof for per log (RW-005:
/// this is a caller-supplied configuration value, not a protocol decision
/// baked into the adapter — a real deployment would derive these per-event
/// from the log itself; this stage proves the wire format end-to-end
/// against one watched slot).
pub struct JsonRpcBlockSource {
    client: JsonRpcClient,
    max_block_range: u64,
    next_block: u64,
    /// `(height, hash)` this source has already delivered via
    /// `next_header`, newest-last — used to detect a live reorg: if a
    /// fresh `eth_getBlockByNumber` at a previously-delivered height now
    /// returns a different hash, the node's canonical chain moved under
    /// us.
    delivered: Vec<(u64, BlockHash)>,
    block_number_of: HashMap<u64, u64>,
    watched_address: Vec<u8>,
    watched_storage_key: Vec<u8>,
}

impl JsonRpcBlockSource {
    #[must_use]
    pub fn new(host: impl Into<String>, port: u16, start_block: u64, max_block_range: u64, watched_address: Vec<u8>, watched_storage_key: Vec<u8>) -> Self {
        Self {
            client: JsonRpcClient { host: host.into(), port },
            max_block_range,
            next_block: start_block,
            delivered: Vec::new(),
            block_number_of: HashMap::new(),
            watched_address,
            watched_storage_key,
        }
    }

    fn fetch_block_number(&self) -> Result<u64, RpcError> {
        let result = self.client.call("eth_blockNumber", json!([]))?;
        hex_to_u64(as_str(&result, "eth_blockNumber result")?)
    }

    fn fetch_header(&self, number: u64) -> Result<BlockHeader, RpcError> {
        let result = self.client.call("eth_getBlockByNumber", json!([format!("0x{number:x}"), false]))?;
        let hash = hex_to_u64(as_str(get(&result, "hash", "eth_getBlockByNumber.hash")?, "block.hash")?)?;
        let parent_hash = hex_to_u64(as_str(get(&result, "parentHash", "eth_getBlockByNumber.parentHash")?, "block.parentHash")?)?;
        let block_number = hex_to_u64(as_str(get(&result, "number", "eth_getBlockByNumber.number")?, "block.number")?)?;
        let timestamp = hex_to_u64(as_str(get(&result, "timestamp", "eth_getBlockByNumber.timestamp")?, "block.timestamp")?)?;
        Ok(BlockHeader { hash: BlockHash { val: hash }, parent_hash: BlockHash { val: parent_hash }, number: block_number, timestamp })
    }

    fn fetch_logs_raw(&self, from: u64, to: u64) -> Result<Vec<Value>, RpcError> {
        let result = self.client.call("eth_getLogs", json!([{"fromBlock": format!("0x{from:x}"), "toBlock": format!("0x{to:x}")}]))?;
        result.as_array().cloned().ok_or(RpcError::UnexpectedShape("eth_getLogs result"))
    }

    /// Chunked `eth_getLogs`: splits `[from, to]` into sub-ranges no wider
    /// than `max_block_range` and issues one `eth_getLogs` call per chunk,
    /// merging the results in range order. A real Ethereum JSON-RPC
    /// endpoint commonly caps the block range a single `eth_getLogs` call
    /// may span (e.g. 50_000 blocks for public Sepolia RPC providers);
    /// this is the adapter behavior that works around that cap
    /// transparently instead of pushing the cap onto every caller.
    pub fn fetch_logs_in_range(&self, from: u64, to: u64) -> Result<Vec<Value>, RpcError> {
        let mut out = Vec::new();
        let mut chunk_start = from;
        while chunk_start <= to {
            let chunk_end = (chunk_start + self.max_block_range - 1).min(to);
            out.extend(self.fetch_logs_raw(chunk_start, chunk_end)?);
            chunk_start = chunk_end + 1;
        }
        Ok(out)
    }

    fn fetch_proof_raw(&self, address: &[u8], storage_keys: &[Vec<u8>], block_number: u64) -> Result<Value, RpcError> {
        let address_hex = format!("0x{}", hex::encode(address));
        let keys_hex: Vec<String> = storage_keys.iter().map(|k| format!("0x{}", hex::encode(k))).collect();
        self.client.call("eth_getProof", json!([address_hex, keys_hex, format!("0x{block_number:x}")]))
    }

    /// Parses one `eth_getProof` JSON response into a [`ProofEnvelope`] for
    /// `ProofKind::Storage` at `storage_key` — the boundary where every
    /// RLP proof-node hex string is decoded and validated as well-formed
    /// trie-node structure exactly once (stratum_3).
    fn parse_storage_proof(block_hash: BlockHash, response: &Value, storage_key: &[u8]) -> Result<ProofEnvelope, RpcError> {
        let root = hex_to_32(as_str(get(response, "storageHash", "eth_getProof.storageHash")?, "storageHash")?)?;
        let storage_proof =
            get(response, "storageProof", "eth_getProof.storageProof")?.as_array().ok_or(RpcError::UnexpectedShape("eth_getProof.storageProof"))?;
        let entry = storage_proof
            .iter()
            .find(|e| e.get("key").and_then(Value::as_str).and_then(|k| hex_to_bytes(k).ok()).is_some_and(|k| k == storage_key))
            .ok_or(RpcError::UnexpectedShape("storageProof entry for the requested key"))?;
        let value = hex_to_bytes(as_str(get(entry, "value", "storageProof.value")?, "storageProof.value")?)?;
        let proof_hex = get(entry, "proof", "storageProof.proof")?.as_array().ok_or(RpcError::UnexpectedShape("storageProof.proof"))?;
        let proof_nodes: Vec<Vec<u8>> = proof_hex
            .iter()
            .map(|n| {
                let bytes = hex_to_bytes(as_str(n, "storageProof.proof entry")?)?;
                decode_and_validate_node(&bytes)?;
                Ok(bytes)
            })
            .collect::<Result<_, RpcError>>()?;
        Ok(ProofEnvelope::new(block_hash, ProofKind::Storage, root, storage_key.to_vec(), value, proof_nodes))
    }

    fn parse_log(&self, block_hash: BlockHash, block_number: u64, log_index: u64, log: &Value) -> Result<IndexedEvent, RpcError> {
        let contract = hex_to_bytes(as_str(get(log, "address", "log.address")?, "log.address")?)?;
        let topic0 = match get(log, "topics", "log.topics")?.as_array().and_then(|t| t.first()) {
            Some(t) => hex_to_bytes(as_str(t, "log.topics[0]")?)?,
            None => Vec::new(),
        };
        let data = hex_to_bytes(as_str(get(log, "data", "log.data")?, "log.data")?)?;
        let tx_hash = hex_to_bytes(as_str(get(log, "transactionHash", "log.transactionHash")?, "log.transactionHash")?)?;

        let response = self.fetch_proof_raw(&self.watched_address, std::slice::from_ref(&self.watched_storage_key), block_number)?;
        let proof = Self::parse_storage_proof(block_hash.clone(), &response, &self.watched_storage_key)?;

        Ok(IndexedEvent { block_hash, block_number, tx_hash, log_index, contract, topic0, data, proof })
    }

    /// Fallible form of [`BlockSource::next_header`]. Also runs this
    /// source's live-reorg detection: before fetching a new header, it
    /// re-fetches the header at the last height it delivered and compares
    /// hashes; a mismatch means the node's canonical chain moved, and this
    /// re-delivers that height's corrected header instead of advancing —
    /// `rust_watcher_core_model::step`'s own ancestor search (not this
    /// adapter) then decides how deep the resulting rollback is.
    pub fn try_next_header(&mut self) -> Result<Option<BlockHeader>, RpcError> {
        if let Some((last_height, last_hash)) = self.delivered.last().cloned() {
            let refreshed = self.fetch_header(last_height)?;
            if refreshed.hash != last_hash {
                self.delivered.pop();
                self.next_block = last_height;
                self.block_number_of.insert(refreshed.hash.val, last_height);
                return Ok(Some(refreshed));
            }
        }

        let tip = self.fetch_block_number()?;
        if self.next_block > tip {
            return Ok(None);
        }
        let header = self.fetch_header(self.next_block)?;
        self.delivered.push((self.next_block, header.hash.clone()));
        self.block_number_of.insert(header.hash.val, self.next_block);
        self.next_block += 1;
        Ok(Some(header))
    }

    /// Fallible form of [`BlockSource::logs_for`].
    pub fn try_logs_for(&self, block_hash: &BlockHash) -> Result<Vec<IndexedEvent>, RpcError> {
        let Some(&number) = self.block_number_of.get(&block_hash.val) else {
            return Ok(Vec::new());
        };
        let raw_logs = self.fetch_logs_in_range(number, number)?;
        raw_logs.iter().enumerate().map(|(i, log)| self.parse_log(block_hash.clone(), number, i as u64, log)).collect()
    }
}

impl BlockSource for JsonRpcBlockSource {
    /// A transient RPC failure surfaces as "nothing more to deliver this
    /// call" rather than panicking the whole engine — callers that need
    /// to distinguish "caught up" from "the node is unreachable" use
    /// [`Self::try_next_header`] directly.
    fn next_header(&mut self) -> Option<BlockHeader> {
        self.try_next_header().ok().flatten()
    }

    fn logs_for(&self, block_hash: &BlockHash) -> Vec<IndexedEvent> {
        self.try_logs_for(block_hash).unwrap_or_default()
    }

    fn fetch_proof(&self, block_hash: &BlockHash, kind: ProofKind, key: &[u8]) -> Option<ProofEnvelope> {
        if kind != ProofKind::Storage {
            // Standard Ethereum JSON-RPC has no `eth_getProof`-equivalent
            // for a receipt-trie inclusion proof (receipts are not
            // state-trie members); a `ProofKind::Receipt` standalone
            // request is honestly unsupported by this adapter rather than
            // silently answered with the wrong trie.
            return None;
        }
        let block_number = *self.block_number_of.get(&block_hash.val)?;
        let keys = [key.to_vec()];
        let response = self.fetch_proof_raw(&self.watched_address, &keys, block_number).ok()?;
        Self::parse_storage_proof(block_hash.clone(), &response, key).ok()
    }
}
