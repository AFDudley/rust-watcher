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
//!
//! [`JsonRpcClient`] connects to an arbitrary `http://host:port/path`
//! endpoint ([`parse_http_url`] parses that once, at the boundary) and
//! decodes either a `Content-Length`-framed or a chunked
//! (`Transfer-Encoding: chunked`) response body — a real JSON-RPC node
//! behind a reverse proxy commonly serves the latter, and commonly at a
//! path other than `/`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;

use alloy_rlp::Decodable;
use alloy_trie::nodes::TrieNode;
use serde_json::{json, Value};

use crate::traits::BlockSource;
use crate::types::{BlockHash, BlockHeader, IndexedEvent, ProofEnvelope, ProofKind, WatchedContract};

/// Every way a [`JsonRpcBlockSource`] call can fail.
#[derive(Debug)]
pub enum RpcError {
    Io(std::io::Error),
    Json(serde_json::Error),
    /// The HTTP response had no blank-line-terminated header block, or an
    /// unparseable/missing `Content-Length` with no
    /// `Transfer-Encoding: chunked` fallback, or a malformed chunked
    /// framing (a non-hex chunk-size line, or the stream ending before the
    /// terminating zero-length chunk).
    MalformedHttpResponse,
    /// An `http://host:port/path` URL [`parse_http_url`] could not parse
    /// (missing `http://` scheme, or an empty host).
    MalformedUrl,
    /// The JSON-RPC envelope's own `error` field was set.
    JsonRpc { code: i64, message: String },
    /// A `result` field was missing, or did not have the shape this client
    /// expected for the method just called.
    UnexpectedShape(&'static str),
    /// A hex string in a response did not decode to valid RLP trie-node
    /// structure (the stratum_3 parse-at-the-boundary check).
    MalformedProofNode(alloy_rlp::Error),
    /// A receipt-trie root freshly rebuilt from a node's own
    /// `debug_getRawReceipts` response (via
    /// [`crate::types::receipt_trie_root_and_proof`]) did not match that
    /// same block's `receiptsRoot` header field — the node served a
    /// receipt list inconsistent with its own header, or a receipt was
    /// tampered in transit.
    ReceiptRootMismatch,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "json-rpc transport error: {e}"),
            Self::Json(e) => write!(f, "json-rpc response was not valid JSON: {e}"),
            Self::MalformedHttpResponse => write!(f, "malformed HTTP/1.1 response"),
            Self::MalformedUrl => write!(f, "malformed http:// RPC URL"),
            Self::JsonRpc { code, message } => write!(f, "json-rpc error {code}: {message}"),
            Self::UnexpectedShape(what) => write!(f, "json-rpc response missing or malformed field: {what}"),
            Self::MalformedProofNode(e) => write!(f, "eth_getProof returned a malformed RLP trie node: {e}"),
            Self::ReceiptRootMismatch => write!(f, "rebuilt receipt-trie root did not match the block header's receiptsRoot"),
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

/// Low-level HTTP/1.1 JSON-RPC 2.0 client over a fresh `TcpStream` per
/// call. `path` is the request target (`/` for a plain node, something
/// else for a node behind a reverse proxy or gateway that namespaces it)
/// — [`parse_http_url`] is what derives it from a caller-supplied
/// `http://host:port/path` string.
struct JsonRpcClient {
    host: String,
    port: u16,
    path: String,
}

/// Parses an `http://host:port/path` URL into `(host, port, path)` — the
/// one place this module accepts a URL string rather than
/// already-split connection parameters. No scheme other than `http`, no
/// query string, no userinfo: this is a boundary for a plain
/// loopback/private JSON-RPC endpoint, not a general-purpose URL parser.
/// A missing port defaults to `80`; a missing path defaults to `/`.
fn parse_http_url(url: &str) -> Result<(String, u16, String), RpcError> {
    let rest = url.strip_prefix("http://").ok_or(RpcError::MalformedUrl)?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    if authority.is_empty() {
        return Err(RpcError::MalformedUrl);
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() => (h.to_string(), p.parse::<u16>().map_err(|_| RpcError::MalformedUrl)?),
        _ => (authority.to_string(), 80u16),
    };
    Ok((host, port, path))
}

impl JsonRpcClient {
    fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
        let request = format!(
            "POST {} HTTP/1.1\r\nHost: {}:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            self.path,
            self.host,
            self.port,
            body.len(),
            body,
        );

        let mut stream = TcpStream::connect((self.host.as_str(), self.port))?;
        stream.write_all(request.as_bytes())?;

        // Read the status line + headers first (growing the buffer one
        // read at a time until the blank-line terminator shows up), then
        // frame the body either by the response's own `Content-Length`
        // or, if `Transfer-Encoding: chunked` instead, by decoding the
        // chunked framing — not "read until EOF", which would also work
        // against this crate's own loopback test server but would not
        // against a real keep-alive-capable HTTP/1.1 peer.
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

        let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let is_chunked = header_text.lines().any(|line| {
            line.to_ascii_lowercase().strip_prefix("transfer-encoding:").is_some_and(|v| v.trim().eq_ignore_ascii_case("chunked"))
        });

        let body_bytes = if is_chunked {
            decode_chunked_body(&mut stream, buf[header_end..].to_vec())?
        } else {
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
            buf[header_end..header_end + content_length].to_vec()
        };

        let envelope: Value = serde_json::from_slice(&body_bytes)?;
        if let Some(err) = envelope.get("error") {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
            let message = err.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            return Err(RpcError::JsonRpc { code, message });
        }
        envelope.get("result").cloned().ok_or(RpcError::UnexpectedShape("missing top-level result"))
    }
}

/// Decodes an HTTP/1.1 chunked (`Transfer-Encoding: chunked`) response
/// body: repeated `<hex-size>\r\n<size bytes>\r\n` chunks terminated by a
/// zero-size chunk and a blank line (any trailer header lines between
/// them are skipped, not parsed — this client sends no header asking a
/// peer for one and has no use for one it gets). `already_read` is
/// whatever body bytes [`JsonRpcClient::call`]'s header-scan loop already
/// buffered past the blank-line header terminator.
fn decode_chunked_body(stream: &mut TcpStream, already_read: Vec<u8>) -> Result<Vec<u8>, RpcError> {
    let mut buf = already_read;
    let mut pos = 0usize;
    let mut out = Vec::new();
    let mut read_chunk = [0u8; 4096];

    loop {
        let size_line_end = loop {
            if let Some(rel) = find_subslice(&buf[pos..], b"\r\n") {
                break pos + rel;
            }
            let n = stream.read(&mut read_chunk)?;
            if n == 0 {
                return Err(RpcError::MalformedHttpResponse);
            }
            buf.extend_from_slice(&read_chunk[..n]);
        };
        let size_line = std::str::from_utf8(&buf[pos..size_line_end]).map_err(|_| RpcError::MalformedHttpResponse)?;
        // A chunk-size line may carry `;`-separated extensions, ignored.
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| RpcError::MalformedHttpResponse)?;
        pos = size_line_end + 2;

        if size == 0 {
            loop {
                let Some(rel) = find_subslice(&buf[pos..], b"\r\n") else {
                    let n = stream.read(&mut read_chunk)?;
                    if n == 0 {
                        return Err(RpcError::MalformedHttpResponse);
                    }
                    buf.extend_from_slice(&read_chunk[..n]);
                    continue;
                };
                let line_is_empty = rel == 0;
                pos += rel + 2;
                if line_is_empty {
                    break;
                }
            }
            return Ok(out);
        }

        while buf.len() < pos + size + 2 {
            let n = stream.read(&mut read_chunk)?;
            if n == 0 {
                return Err(RpcError::MalformedHttpResponse);
            }
            buf.extend_from_slice(&read_chunk[..n]);
        }
        out.extend_from_slice(&buf[pos..pos + size]);
        pos += size + 2; // skip the chunk data's trailing `\r\n`
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// A [`BlockSource`] over a live Ethereum JSON-RPC 2.0 endpoint.
///
/// Two independent configurations, selected by which constructor built
/// the source:
///
/// - [`Self::new`] (legacy, single-slot mode): `watched_address` /
///   `watched_storage_key` are the one account/slot this adapter requests
///   an `eth_getProof` inclusion proof for per log (RW-005: a
///   caller-supplied configuration value, not a protocol decision baked
///   into the adapter), and every event's proof is [`ProofKind::Storage`]
///   at that one fixed slot.
/// - [`Self::connect_multi_contract`] (multi-contract, receipt-trie
///   mode): `watched_contracts` is the set of addresses/start-blocks this
///   source filters `eth_getLogs` to (RW-005: again caller-supplied
///   configuration, not a protocol decision), and every event's proof is
///   a real [`ProofKind::Receipt`] inclusion proof built by
///   [`crate::types::receipt_trie_root_and_proof`] from the block's own
///   `debug_getRawReceipts` response, cross-checked against that block's
///   `receiptsRoot` header field.
///
/// `watched_contracts` empty selects the first mode; non-empty selects
/// the second — the two are mutually exclusive, never blended, so a
/// `JsonRpcBlockSource` never has to decide per-event which proof shape
/// to build.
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
    watched_contracts: Vec<WatchedContract>,
}

impl JsonRpcBlockSource {
    /// Legacy single-slot constructor: every event this source delivers
    /// carries a [`ProofKind::Storage`] proof for the one fixed
    /// `(watched_address, watched_storage_key)` slot, regardless of
    /// which contract's log it came from.
    #[must_use]
    pub fn new(host: impl Into<String>, port: u16, start_block: u64, max_block_range: u64, watched_address: Vec<u8>, watched_storage_key: Vec<u8>) -> Self {
        Self {
            client: JsonRpcClient { host: host.into(), port, path: "/".to_string() },
            max_block_range,
            next_block: start_block,
            delivered: Vec::new(),
            block_number_of: HashMap::new(),
            watched_address,
            watched_storage_key,
            watched_contracts: Vec::new(),
        }
    }

    /// Multi-contract, receipt-trie constructor: `url` is an
    /// `http://host:port/path` endpoint ([`parse_http_url`] parses it),
    /// `watched` is every contract this source filters `eth_getLogs` to
    /// and reports events for — each at its own `start_block`, below
    /// which an event is filtered out even if the node returns it
    /// (`eth_getLogs`'s own `fromBlock` is the lowest watched
    /// `start_block` across all of `watched`, so a node commonly returns
    /// a contract's logs from before that contract's own start height).
    /// Every event this source delivers carries a real
    /// [`ProofKind::Receipt`] inclusion proof (RW-004) rather than a
    /// storage proof.
    pub fn connect_multi_contract(url: &str, max_block_range: u64, watched: Vec<WatchedContract>) -> Result<Self, RpcError> {
        let (host, port, path) = parse_http_url(url)?;
        let next_block = watched.iter().map(|w| w.start_block).min().unwrap_or(0);
        Ok(Self {
            client: JsonRpcClient { host, port, path },
            max_block_range,
            next_block,
            delivered: Vec::new(),
            block_number_of: HashMap::new(),
            watched_address: Vec::new(),
            watched_storage_key: Vec::new(),
            watched_contracts: watched,
        })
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
        let mut filter = json!({"fromBlock": format!("0x{from:x}"), "toBlock": format!("0x{to:x}")});
        if !self.watched_contracts.is_empty() {
            let addresses: Vec<String> = self.watched_contracts.iter().map(|w| format!("0x{}", hex::encode(&w.address))).collect();
            filter["address"] = json!(addresses);
        }
        let result = self.client.call("eth_getLogs", json!([filter]))?;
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

    /// The block header's own `receiptsRoot` field — what a
    /// `ProofKind::Receipt` proof this source builds must be
    /// cross-checked against, since a receipt trie is rebuilt locally
    /// from `debug_getRawReceipts` rather than proved by the node itself
    /// (standard Ethereum JSON-RPC has no `eth_getProof`-equivalent for
    /// receipts).
    fn fetch_receipts_root(&self, block_number: u64) -> Result<[u8; 32], RpcError> {
        let result = self.client.call("eth_getBlockByNumber", json!([format!("0x{block_number:x}"), false]))?;
        hex_to_32(as_str(get(&result, "receiptsRoot", "eth_getBlockByNumber.receiptsRoot")?, "block.receiptsRoot")?)
    }

    /// Every receipt in `block_hash`'s block, in transaction order, as
    /// its raw RLP bytes (mirrors a real node's `debug_getRawReceipts`,
    /// which geth/Erigon support) — opaque to this adapter beyond "one
    /// byte string per transaction, in order": it never decodes a
    /// receipt's internal fields (status, logs, logsBloom), only feeds
    /// the bytes whole into [`crate::types::receipt_trie_root_and_proof`].
    fn fetch_raw_receipts(&self, block_hash: &BlockHash) -> Result<Vec<Vec<u8>>, RpcError> {
        let result = self.client.call("debug_getRawReceipts", json!([format!("0x{:064x}", block_hash.val)]))?;
        let entries = result.as_array().ok_or(RpcError::UnexpectedShape("debug_getRawReceipts result"))?;
        entries.iter().map(|v| hex_to_bytes(as_str(v, "debug_getRawReceipts entry")?)).collect()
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

    /// Multi-contract, receipt-trie counterpart to [`Self::parse_log`]:
    /// `Ok(None)` filters a log out (its address does not match any
    /// `watched_contracts` entry, or it is older than that contract's own
    /// `start_block`) rather than ever guessing which watched contract a
    /// log belongs to. The receipt-trie root this rebuilds from
    /// `receipts` is cross-checked against `receipts_root` (the block
    /// header's own field, fetched once per block by the caller) before
    /// this ever constructs a [`ProofEnvelope`] — a node serving receipts
    /// inconsistent with its own header is rejected here, at the
    /// boundary, rather than producing an envelope whose `verify()` a
    /// caller might forget to check.
    fn parse_log_receipt(
        &self,
        block_hash: BlockHash,
        block_number: u64,
        log_index: u64,
        log: &Value,
        receipts: &[Vec<u8>],
        receipts_root: [u8; 32],
    ) -> Result<Option<IndexedEvent>, RpcError> {
        let contract = hex_to_bytes(as_str(get(log, "address", "log.address")?, "log.address")?)?;
        let Some(watched) = self.watched_contracts.iter().find(|w| w.address == contract) else {
            return Ok(None);
        };
        if block_number < watched.start_block {
            return Ok(None);
        }

        let topic0 = match get(log, "topics", "log.topics")?.as_array().and_then(|t| t.first()) {
            Some(t) => hex_to_bytes(as_str(t, "log.topics[0]")?)?,
            None => Vec::new(),
        };
        let data = hex_to_bytes(as_str(get(log, "data", "log.data")?, "log.data")?)?;
        let tx_hash = hex_to_bytes(as_str(get(log, "transactionHash", "log.transactionHash")?, "log.transactionHash")?)?;
        let tx_index = hex_to_u64(as_str(get(log, "transactionIndex", "log.transactionIndex")?, "log.transactionIndex")?)?;

        let (root, key, proof_nodes) = crate::types::receipt_trie_root_and_proof(receipts, tx_index);
        if root != receipts_root {
            return Err(RpcError::ReceiptRootMismatch);
        }
        let value = receipts.get(tx_index as usize).cloned().ok_or(RpcError::UnexpectedShape("transactionIndex out of range of debug_getRawReceipts"))?;
        let proof = ProofEnvelope::new(block_hash.clone(), ProofKind::Receipt, root, key, value, proof_nodes);

        Ok(Some(IndexedEvent { block_hash, block_number, tx_hash, log_index, contract, topic0, data, proof }))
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

    /// Fallible form of [`BlockSource::logs_for`]. In legacy single-slot
    /// mode (`watched_contracts` empty) every log becomes an event with a
    /// storage proof, as before. In multi-contract mode, this fetches the
    /// block's receipts and `receiptsRoot` exactly once (shared by every
    /// log in the block, regardless of which watched contract it
    /// belongs to) and builds a real receipt-trie proof per surviving
    /// event via [`Self::parse_log_receipt`].
    pub fn try_logs_for(&self, block_hash: &BlockHash) -> Result<Vec<IndexedEvent>, RpcError> {
        let Some(&number) = self.block_number_of.get(&block_hash.val) else {
            return Ok(Vec::new());
        };
        let raw_logs = self.fetch_logs_in_range(number, number)?;
        if self.watched_contracts.is_empty() {
            return raw_logs.iter().enumerate().map(|(i, log)| self.parse_log(block_hash.clone(), number, i as u64, log)).collect();
        }

        let receipts = self.fetch_raw_receipts(block_hash)?;
        let receipts_root = self.fetch_receipts_root(number)?;
        let mut events = Vec::with_capacity(raw_logs.len());
        for (i, log) in raw_logs.iter().enumerate() {
            if let Some(event) = self.parse_log_receipt(block_hash.clone(), number, i as u64, log, &receipts, receipts_root)? {
                events.push(event);
            }
        }
        Ok(events)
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
