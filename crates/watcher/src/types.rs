//! Protocol-agnostic watcher data types (glossary.md: `proof-envelope`,
//! `checkpoint-snapshot`, `contract-watcher`). RW-005: nothing in this
//! module names a specific protocol — addresses, topics, keys and values
//! are opaque bytes chosen by whatever `ContractWatcher` implementation a
//! caller supplies.
//!
//! [`BlockHash`], [`BlockHeader`], [`BlockProgress`] are re-exported from
//! `rust_watcher_core_model` (the single `reorg-cursor` chain shape); this
//! module adds the watcher-shell types layered on top of that pure core.

use crate::digest::digest_parts;
pub use rust_watcher_core_model::{BlockHash, BlockHeader, BlockProgress};

/// A protocol-supplied contract registration: which address to watch, a
/// free-form caller-chosen classification tag, and the block at which
/// watching starts. `kind` is opaque text owned entirely by the caller
/// (RW-005): this crate never branches on its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedContract {
    pub address: Vec<u8>,
    pub kind: String,
    pub start_block: u64,
}

/// One decoded, block-anchored log entry, carrying the [`ProofEnvelope`]
/// that attests it was actually present at `block_hash`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedEvent {
    pub block_hash: BlockHash,
    pub block_number: u64,
    pub tx_hash: Vec<u8>,
    pub log_index: u64,
    pub contract: Vec<u8>,
    pub topic0: Vec<u8>,
    pub data: Vec<u8>,
    pub proof: ProofEnvelope,
}

/// Which side of the state trie a [`ProofEnvelope`] attests to: the
/// transaction/receipt that produced an event, or a point read of contract
/// storage. Generic to any Merkle-proved state backend (RW-005): no
/// protocol-specific proof format is named here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofKind {
    Receipt,
    Storage,
}

/// A content-addressed event or storage value paired with its inclusion
/// proof, anchored to a `block_hash` (glossary.md `proof-envelope`).
/// `commitment_hash` is computed once at construction over every other
/// field (RW-004): [`ProofEnvelope::verify`] recomputes it and any field
/// mutated after construction — including the proof bytes themselves —
/// makes the envelope fail verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofEnvelope {
    pub block_hash: BlockHash,
    pub kind: ProofKind,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    pub proof_bytes: Vec<u8>,
    pub commitment_hash: u64,
}

impl ProofEnvelope {
    /// Builds an envelope and computes its commitment hash over
    /// `(block_hash, kind, key, value, proof_bytes)`.
    #[must_use]
    pub fn new(block_hash: BlockHash, kind: ProofKind, key: Vec<u8>, value: Vec<u8>, proof_bytes: Vec<u8>) -> Self {
        let commitment_hash = Self::compute_hash(&block_hash, kind, &key, &value, &proof_bytes);
        Self { block_hash, kind, key, value, proof_bytes, commitment_hash }
    }

    fn compute_hash(block_hash: &BlockHash, kind: ProofKind, key: &[u8], value: &[u8], proof_bytes: &[u8]) -> u64 {
        let kind_tag: &[u8] = match kind {
            ProofKind::Receipt => b"receipt",
            ProofKind::Storage => b"storage",
        };
        digest_parts(&[&block_hash.val.to_le_bytes(), kind_tag, key, value, proof_bytes])
    }


    /// Reconstructs an envelope from already-persisted fields without
    /// recomputing `commitment_hash` — used when reading a stored row
    /// back. Recomputing here would silently "fix" a row tampered after
    /// the fact instead of surfacing the mismatch via `verify`.
    #[must_use]
    pub fn from_parts(
        block_hash: BlockHash,
        kind: ProofKind,
        key: Vec<u8>,
        value: Vec<u8>,
        proof_bytes: Vec<u8>,
        commitment_hash: u64,
    ) -> Self {
        Self { block_hash, kind, key, value, proof_bytes, commitment_hash }
    }
    /// RW-004: true iff `commitment_hash` matches a fresh recomputation
    /// over the envelope's own fields — the deterministic proof commitment
    /// check the watcher boundary runs before an event's proof is trusted.
    #[must_use]
    pub fn verify(&self) -> bool {
        self.commitment_hash == Self::compute_hash(&self.block_hash, self.kind, &self.key, &self.value, &self.proof_bytes)
    }
}

/// One derived, protocol-defined contract state record, anchored to the
/// block whose event produced it so a reorg rollback of that block can
/// cascade-delete it (RW-001/RW-003).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateEntry {
    pub block_hash: BlockHash,
    pub contract: Vec<u8>,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
}

/// A protocol-agnostic side effect a [`crate::traits::ContractWatcher`] asks
/// the shell to carry out alongside persisting derived state. `label` is
/// opaque, caller-chosen text (RW-005).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionIntent {
    pub label: String,
    pub payload: Vec<u8>,
}

/// Portable, content-addressed export/import state boundary
/// (glossary.md `checkpoint-snapshot`) letting a new client bootstrap from
/// a snapshot instead of scanning from genesis. `snapshot_hash` is computed
/// once at construction over every other field; [`CheckpointSnapshot::verify`]
/// is the RW-003 integrity check a store must run before importing one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointSnapshot {
    pub chain_id: u64,
    pub head_hash: BlockHash,
    pub head_number: u64,
    pub progress: Vec<BlockProgress>,
    pub state_entries: Vec<StateEntry>,
    pub snapshot_hash: u64,
}

impl CheckpointSnapshot {
    #[must_use]
    pub fn new(chain_id: u64, head_hash: BlockHash, head_number: u64, progress: Vec<BlockProgress>, state_entries: Vec<StateEntry>) -> Self {
        let snapshot_hash = Self::compute_hash(chain_id, &head_hash, head_number, &progress, &state_entries);
        Self { chain_id, head_hash, head_number, progress, state_entries, snapshot_hash }
    }

    fn compute_hash(chain_id: u64, head_hash: &BlockHash, head_number: u64, progress: &[BlockProgress], state_entries: &[StateEntry]) -> u64 {
        let mut parts: Vec<Vec<u8>> = Vec::with_capacity(2 + progress.len() * 7 + state_entries.len() * 4);
        parts.push(chain_id.to_le_bytes().to_vec());
        parts.push(head_hash.val.to_le_bytes().to_vec());
        parts.push(head_number.to_le_bytes().to_vec());
        for bp in progress {
            parts.push(bp.hash.val.to_le_bytes().to_vec());
            parts.push(bp.parent_hash.val.to_le_bytes().to_vec());
            parts.push(bp.number.to_le_bytes().to_vec());
            parts.push(bp.num_events.to_le_bytes().to_vec());
            parts.push(bp.last_processed_event_index.to_le_bytes().to_vec());
            parts.push(vec![u8::from(bp.is_complete)]);
            parts.push(vec![u8::from(bp.is_pruned)]);
        }
        for entry in state_entries {
            parts.push(entry.block_hash.val.to_le_bytes().to_vec());
            parts.push(entry.contract.clone());
            parts.push(entry.key.clone());
            parts.push(entry.value.clone());
        }
        let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        digest_parts(&refs)
    }

    /// RW-003: true iff `snapshot_hash` matches a fresh recomputation over
    /// the snapshot's own fields. A store must call this before importing
    /// and refuse (leaving its own state untouched) when it returns false.
    #[must_use]
    pub fn verify(&self) -> bool {
        self.snapshot_hash == Self::compute_hash(self.chain_id, &self.head_hash, self.head_number, &self.progress, &self.state_entries)
    }
}
