//! HTTP/CLI wire boundary types (stratum_3: "parse HTTP query params, POST
//! bodies, and CLI flags once at the server and CLI boundaries"). Every
//! type here is a plain, serde-derived shape with byte fields hex-encoded
//! (`BlockHash` stays a bare decimal `u64` — it already is one in the
//! domain model, there is no second encoding to invent for it); every
//! `TryFrom`/`From` conversion below is the ONE place a wire value becomes
//! (or stops being) a domain value. Nothing outside this module ever
//! hand-parses a hex string or a query parameter.
//!
//! [`DtoError`] distinguishes "the wire value could not even be parsed"
//! (bad hex, wrong length, unknown tag — a 400) from the domain-level
//! checks [`crate::types::ProofEnvelope::verify`] /
//! [`crate::types::CheckpointSnapshot::verify`] perform afterward (a real
//! tamper, a 422) — collapsing the two into one error would hide which
//! case actually happened.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::types::{BlockHash, BlockHeader, BlockProgress, CheckpointSnapshot, IndexedEvent, ProofEnvelope, ProofKind, StateEntry};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DtoError {
    InvalidHex { field: &'static str },
    InvalidLength { field: &'static str, expected: usize },
    InvalidTag { field: &'static str, got: String },
}

impl fmt::Display for DtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DtoError::InvalidHex { field } => write!(f, "field '{field}' is not valid hex"),
            DtoError::InvalidLength { field, expected } => write!(f, "field '{field}' must decode to exactly {expected} bytes"),
            DtoError::InvalidTag { field, got } => write!(f, "field '{field}' has unrecognized value '{got}'"),
        }
    }
}

impl std::error::Error for DtoError {}

fn decode_hex(field: &'static str, s: &str) -> Result<Vec<u8>, DtoError> {
    hex::decode(s).map_err(|_| DtoError::InvalidHex { field })
}

fn decode_hex32(field: &'static str, s: &str) -> Result<[u8; 32], DtoError> {
    let bytes = decode_hex(field, s)?;
    <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| DtoError::InvalidLength { field, expected: 32 })
}

fn encode_hex(bytes: &[u8]) -> String {
    hex::encode(bytes)
}

// --- headers ----------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeaderDto {
    pub hash: u64,
    pub parent_hash: u64,
    pub number: u64,
    pub timestamp: u64,
}

impl From<&HeaderDto> for BlockHeader {
    fn from(d: &HeaderDto) -> Self {
        BlockHeader { hash: BlockHash { val: d.hash }, parent_hash: BlockHash { val: d.parent_hash }, number: d.number, timestamp: d.timestamp }
    }
}

impl From<&BlockHeader> for HeaderDto {
    fn from(h: &BlockHeader) -> Self {
        HeaderDto { hash: h.hash.val, parent_hash: h.parent_hash.val, number: h.number, timestamp: h.timestamp }
    }
}

// --- proofs -------------------------------------------------------------------

pub(crate) fn proof_kind_to_tag(kind: ProofKind) -> &'static str {
    match kind {
        ProofKind::Receipt => "receipt",
        ProofKind::Storage => "storage",
    }
}

fn proof_kind_from_tag(tag: &str) -> Result<ProofKind, DtoError> {
    match tag {
        "receipt" => Ok(ProofKind::Receipt),
        "storage" => Ok(ProofKind::Storage),
        other => Err(DtoError::InvalidTag { field: "proof.kind", got: other.to_string() }),
    }
}

/// The shape a caller supplies when asking the server/CLI to index a fresh
/// event (`POST /index-block`, `rust-watcher index-block`): no
/// `commitment_hash` field — the server always recomputes it via
/// [`ProofEnvelope::new`] rather than trusting a caller-chosen digest for
/// data it is constructing for the first time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProofInputDto {
    pub kind: String,
    pub root: String,
    pub key: String,
    pub value: String,
    pub proof_nodes: Vec<String>,
}

impl ProofInputDto {
    pub fn into_envelope(self, block_hash: BlockHash) -> Result<ProofEnvelope, DtoError> {
        let kind = proof_kind_from_tag(&self.kind)?;
        let root = decode_hex32("proof.root", &self.root)?;
        let key = decode_hex("proof.key", &self.key)?;
        let value = decode_hex("proof.value", &self.value)?;
        let proof_nodes = self.proof_nodes.iter().map(|n| decode_hex("proof.proof_nodes[]", n)).collect::<Result<Vec<_>, _>>()?;
        Ok(ProofEnvelope::new(block_hash, kind, root, key, value, proof_nodes))
    }
}

/// The shape already-persisted proof data is served back as (`GET
/// /proof`, `GET /events`, `GET /v1/logs`): carries `commitment_hash`
/// because it is reporting what was actually committed, not asking the
/// caller to trust one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProofOutputDto {
    pub block_hash: u64,
    pub kind: String,
    pub root: String,
    pub key: String,
    pub value: String,
    pub proof_nodes: Vec<String>,
    pub commitment_hash: String,
}

impl From<&ProofEnvelope> for ProofOutputDto {
    fn from(p: &ProofEnvelope) -> Self {
        ProofOutputDto {
            block_hash: p.block_hash.val,
            kind: proof_kind_to_tag(p.kind).to_string(),
            root: encode_hex(&p.root),
            key: encode_hex(&p.key),
            value: encode_hex(&p.value),
            proof_nodes: p.proof_nodes.iter().map(|n| encode_hex(n)).collect(),
            commitment_hash: encode_hex(&p.commitment_hash),
        }
    }
}

// --- events ---------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventInputDto {
    pub log_index: u64,
    pub tx_hash: String,
    pub contract: String,
    pub topic0: String,
    pub data: String,
    pub proof: ProofInputDto,
}

impl EventInputDto {
    pub fn into_event(self, block_hash: BlockHash, block_number: u64) -> Result<IndexedEvent, DtoError> {
        let tx_hash = decode_hex("tx_hash", &self.tx_hash)?;
        let contract = decode_hex("contract", &self.contract)?;
        let topic0 = decode_hex("topic0", &self.topic0)?;
        let data = decode_hex("data", &self.data)?;
        let proof = self.proof.into_envelope(block_hash.clone())?;
        Ok(IndexedEvent { block_hash, block_number, tx_hash, log_index: self.log_index, contract, topic0, data, proof })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventOutputDto {
    pub block_hash: u64,
    pub block_number: u64,
    pub log_index: u64,
    pub tx_hash: String,
    pub contract: String,
    pub topic0: String,
    pub data: String,
    pub proof: ProofOutputDto,
}

impl From<&IndexedEvent> for EventOutputDto {
    fn from(e: &IndexedEvent) -> Self {
        EventOutputDto {
            block_hash: e.block_hash.val,
            block_number: e.block_number,
            log_index: e.log_index,
            tx_hash: encode_hex(&e.tx_hash),
            contract: encode_hex(&e.contract),
            topic0: encode_hex(&e.topic0),
            data: encode_hex(&e.data),
            proof: ProofOutputDto::from(&e.proof),
        }
    }
}

// --- index-block --------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexBlockRequestDto {
    pub header: HeaderDto,
    #[serde(default)]
    pub events: Vec<EventInputDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexBlockResponseDto {
    pub action: String,
    pub indexed_events: u64,
}

// --- checkpoint -----------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockProgressDto {
    pub hash: u64,
    pub parent_hash: u64,
    pub number: u64,
    pub num_events: u64,
    pub last_processed_event_index: u64,
    pub is_complete: bool,
    pub is_pruned: bool,
}

impl From<&BlockProgress> for BlockProgressDto {
    fn from(bp: &BlockProgress) -> Self {
        BlockProgressDto {
            hash: bp.hash.val,
            parent_hash: bp.parent_hash.val,
            number: bp.number,
            num_events: bp.num_events,
            last_processed_event_index: bp.last_processed_event_index,
            is_complete: bp.is_complete,
            is_pruned: bp.is_pruned,
        }
    }
}

impl From<&BlockProgressDto> for BlockProgress {
    fn from(d: &BlockProgressDto) -> Self {
        BlockProgress {
            hash: BlockHash { val: d.hash },
            parent_hash: BlockHash { val: d.parent_hash },
            number: d.number,
            num_events: d.num_events,
            last_processed_event_index: d.last_processed_event_index,
            is_complete: d.is_complete,
            is_pruned: d.is_pruned,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateEntryDto {
    pub block_hash: u64,
    pub contract: String,
    pub key: String,
    pub value: String,
}

impl From<&StateEntry> for StateEntryDto {
    fn from(e: &StateEntry) -> Self {
        StateEntryDto { block_hash: e.block_hash.val, contract: encode_hex(&e.contract), key: encode_hex(&e.key), value: encode_hex(&e.value) }
    }
}

impl TryFrom<&StateEntryDto> for StateEntry {
    type Error = DtoError;

    fn try_from(d: &StateEntryDto) -> Result<Self, Self::Error> {
        Ok(StateEntry {
            block_hash: BlockHash { val: d.block_hash },
            contract: decode_hex("state_entries[].contract", &d.contract)?,
            key: decode_hex("state_entries[].key", &d.key)?,
            value: decode_hex("state_entries[].value", &d.value)?,
        })
    }
}

/// Symmetric export/import shape (`GET /checkpoint/export`, `POST
/// /checkpoint/import`, `rust-watcher export-state`/`import-state`).
/// `snapshot_hash` is carried through literally in both directions —
/// [`CheckpointSnapshotDto::into_snapshot`] never recomputes it, so a
/// snapshot whose other fields were tampered after export but whose
/// `snapshot_hash` was not updated to match is reconstructed exactly as
/// tampered, and [`CheckpointSnapshot::verify`] (run by every
/// [`crate::traits::WatcherStore::import_checkpoint`]) is what then
/// rejects it with RW-003's integrity failure, not this conversion.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointSnapshotDto {
    pub chain_id: u64,
    pub head_hash: u64,
    pub head_number: u64,
    pub progress: Vec<BlockProgressDto>,
    pub state_entries: Vec<StateEntryDto>,
    pub snapshot_hash: String,
}

impl From<&CheckpointSnapshot> for CheckpointSnapshotDto {
    fn from(s: &CheckpointSnapshot) -> Self {
        CheckpointSnapshotDto {
            chain_id: s.chain_id,
            head_hash: s.head_hash.val,
            head_number: s.head_number,
            progress: s.progress.iter().map(BlockProgressDto::from).collect(),
            state_entries: s.state_entries.iter().map(StateEntryDto::from).collect(),
            snapshot_hash: encode_hex(&s.snapshot_hash),
        }
    }
}

impl CheckpointSnapshotDto {
    pub fn into_snapshot(&self) -> Result<CheckpointSnapshot, DtoError> {
        let progress: Vec<BlockProgress> = self.progress.iter().map(BlockProgress::from).collect();
        let state_entries: Vec<StateEntry> = self.state_entries.iter().map(StateEntry::try_from).collect::<Result<_, _>>()?;
        let snapshot_hash = decode_hex32("snapshot_hash", &self.snapshot_hash)?;
        Ok(CheckpointSnapshot {
            chain_id: self.chain_id,
            head_hash: BlockHash { val: self.head_hash },
            head_number: self.head_number,
            progress,
            state_entries,
            snapshot_hash,
        })
    }
}
