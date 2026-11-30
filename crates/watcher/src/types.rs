//! Protocol-agnostic watcher data types (glossary.md: `proof-envelope`,
//! `checkpoint-snapshot`, `contract-watcher`). RW-005: nothing in this
//! module names a specific protocol — addresses, topics, keys and values
//! are opaque bytes chosen by whatever `ContractWatcher` implementation a
//! caller supplies. The *cryptographic primitives* `ProofEnvelope::verify`
//! and `CheckpointSnapshot::verify` run on (keccak256 + a real Ethereum
//! Merkle-Patricia Trie proof check, and SHA-256) are not themselves a
//! protocol decision — any Merkle-proved state backend keyed by a 32-byte
//! root and RLP trie nodes can supply a `ProofEnvelope`; this module never
//! branches on what chain or contract produced one.
//!
//! [`BlockHash`], [`BlockHeader`], [`BlockProgress`] are re-exported from
//! `rust_watcher_core_model` (the single `reorg-cursor` chain shape); this
//! module adds the watcher-shell types layered on top of that pure core.

use alloy_primitives::{keccak256, Bytes, Keccak256, B256};
use alloy_rlp::Encodable;
use alloy_trie::{proof::{verify_proof, ProofRetainer}, HashBuilder, Nibbles};
use sha2::{Digest, Sha256};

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

/// A content-addressed event or storage value paired with a real Ethereum
/// Merkle-Patricia Trie inclusion proof, anchored to a `block_hash`
/// (glossary.md `proof-envelope`) and to `root` — the state/receipt trie
/// root the proof is checked against (RW-004).
///
/// `commitment_hash` is a keccak256 digest computed once at construction
/// over every other field: [`ProofEnvelope::verify`] recomputes it first,
/// so any field mutated in-place after construction (including `root`,
/// `key`, `value`, or any single `proof_nodes` entry) is caught before the
/// — separate, and strictly stronger — real trie-math check ever runs.
/// That second check is what [`alloy_trie::proof::verify_proof`] performs:
/// walking `proof_nodes` from `root` down to the leaf at `key` and
/// confirming it decodes to `value`. A proof whose commitment is
/// self-consistent (e.g. freshly reconstructed via [`Self::from_parts`]
/// over tampered fields) but whose nodes do not actually chain to `root`
/// is rejected by this second check, not the first — real cryptography,
/// not mere content-addressing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofEnvelope {
    pub block_hash: BlockHash,
    pub kind: ProofKind,
    /// The Merkle-Patricia trie root this proof is anchored to.
    pub root: [u8; 32],
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    /// Ordered RLP-encoded trie nodes from `root` down to the leaf
    /// containing `value` at `key` — a real inclusion proof, parsed and
    /// walked by `alloy_trie::proof::verify_proof`, not placeholder bytes.
    pub proof_nodes: Vec<Vec<u8>>,
    pub commitment_hash: [u8; 32],
}

impl ProofEnvelope {
    /// Builds an envelope and computes its commitment hash over every
    /// other field.
    #[must_use]
    pub fn new(
        block_hash: BlockHash,
        kind: ProofKind,
        root: [u8; 32],
        key: Vec<u8>,
        value: Vec<u8>,
        proof_nodes: Vec<Vec<u8>>,
    ) -> Self {
        let commitment_hash = Self::compute_hash(&block_hash, kind, &root, &key, &value, &proof_nodes);
        Self { block_hash, kind, root, key, value, proof_nodes, commitment_hash }
    }

    fn compute_hash(
        block_hash: &BlockHash,
        kind: ProofKind,
        root: &[u8; 32],
        key: &[u8],
        value: &[u8],
        proof_nodes: &[Vec<u8>],
    ) -> [u8; 32] {
        let kind_tag: &[u8] = match kind {
            ProofKind::Receipt => b"receipt",
            ProofKind::Storage => b"storage",
        };
        let mut hasher = Keccak256::new();
        hasher.update(block_hash.val.to_le_bytes());
        hasher.update(kind_tag);
        hasher.update(root);
        hasher.update((key.len() as u64).to_le_bytes());
        hasher.update(key);
        hasher.update((value.len() as u64).to_le_bytes());
        hasher.update(value);
        hasher.update((proof_nodes.len() as u64).to_le_bytes());
        for node in proof_nodes {
            hasher.update((node.len() as u64).to_le_bytes());
            hasher.update(node);
        }
        hasher.finalize().0
    }

    /// Reconstructs an envelope from already-persisted fields without
    /// recomputing `commitment_hash` — used when reading a stored row
    /// back. Recomputing here would silently "fix" a row tampered after
    /// the fact instead of surfacing the mismatch via `verify`.
    #[must_use]
    pub fn from_parts(
        block_hash: BlockHash,
        kind: ProofKind,
        root: [u8; 32],
        key: Vec<u8>,
        value: Vec<u8>,
        proof_nodes: Vec<Vec<u8>>,
        commitment_hash: [u8; 32],
    ) -> Self {
        Self { block_hash, kind, root, key, value, proof_nodes, commitment_hash }
    }

    /// RW-004: true iff BOTH (1) `commitment_hash` matches a fresh
    /// recomputation over the envelope's own fields, catching any
    /// post-construction in-place tamper, AND (2) `proof_nodes` is a real
    /// Merkle-Patricia inclusion proof chaining `key` -> `value` under
    /// `root` — `alloy_trie::proof::verify_proof` rejects a tampered
    /// value, key, root, or any single proof node even when it was
    /// re-committed (e.g. via [`Self::from_parts`]) to look
    /// content-address-consistent.
    ///
    /// The trie path walked depends on `kind`, matching real Ethereum's
    /// own two trie-key conventions: [`ProofKind::Storage`] walks
    /// `keccak256(key)` — the "hashed-key" layout the state/storage
    /// tries use, since a storage trie is keyed by `keccak256(slot)`,
    /// never the raw slot. [`ProofKind::Receipt`] walks `key` itself,
    /// unhashed — the receipt (and transaction) tries are the one trie
    /// family Ethereum keys by the raw RLP-encoded integer index, never
    /// a hash of it; [`receipt_trie_root_and_proof`] is what produces
    /// that RLP-encoded index as `key`.
    ///
    /// Hashing the `Storage` key also sidesteps a real `alloy_trie` edge
    /// case: the library's `root()` always force-hashes the top-level
    /// node (matching the real protocol), but `verify_proof`'s
    /// node-matching only hashes a node when it is >= 32 bytes — a
    /// one-leaf trie keyed by a short raw key can serialize under 32
    /// bytes and the two rules then disagree. `keccak256(key)` is always
    /// 32 bytes, so the leaf's encoded path alone already pushes the
    /// leaf node over the 32-byte line, keeping both rules consistent
    /// even for a single-entry trie. A `Receipt` proof does not get this
    /// for free (a one-transaction block's receipt trie is a genuine
    /// single-leaf trie with a short raw key) — callers of
    /// [`receipt_trie_root_and_proof`] are real multi-transaction blocks
    /// in practice, and this module does not paper over that edge case
    /// by hashing a key real Ethereum nodes serve unhashed.
    #[must_use]
    pub fn verify(&self) -> bool {
        if self.commitment_hash != Self::compute_hash(&self.block_hash, self.kind, &self.root, &self.key, &self.value, &self.proof_nodes) {
            return false;
        }
        let nibbles = match self.kind {
            ProofKind::Storage => Nibbles::unpack(keccak256(&self.key)),
            ProofKind::Receipt => Nibbles::unpack(&self.key),
        };
        let nodes: Vec<Bytes> = self.proof_nodes.iter().map(|n| Bytes::copy_from_slice(n)).collect();
        verify_proof(B256::from(self.root), nibbles, Some(self.value.clone()), nodes.iter()).is_ok()
    }
}

/// Builds a real Ethereum receipt-trie Merkle-Patricia proof for
/// `tx_index` within a block whose RLP-encoded receipts (one per
/// transaction, in transaction order — e.g. as a real node's
/// `debug_getRawReceipts` serves them) are `receipts_rlp`. Returns
/// `(receipts_root, key, proof_nodes)`, where `key` is
/// `alloy_rlp::encode(tx_index)` — the raw, UNHASHED trie key real
/// Ethereum receipt/transaction tries use (unlike the hashed-key
/// state/storage tries [`ProofKind::Storage`] walks).
///
/// This builds the FULL trie from every receipt in the block rather than
/// trusting a proof a node handed back: standard Ethereum JSON-RPC has no
/// `eth_getProof`-equivalent for the receipt trie, so the only way a
/// client can obtain a genuine inclusion proof is to fetch every receipt
/// a block committed to (the node already attests to all of them via
/// `receiptsRoot` in the block header) and derive the proof itself — the
/// returned root is what the caller must then cross-check against that
/// header field, not trust implicitly.
///
/// A multi-transaction block's receipts are always well over 32 bytes
/// each (a real RLP receipt's `logsBloom` field alone is 256 bytes), so
/// every leaf — and every branch above it — in a real receipt trie is
/// referenced by a 32-byte hash, never encoded in-place. A synthetic
/// multi-leaf trie built from genuinely tiny receipt bytes can instead
/// embed a leaf directly inside its parent branch node; the leaf's own
/// entry in `proof_nodes` then becomes a redundant node
/// `alloy_trie::proof::verify_proof` does not expect to see standing
/// alone, and verification fails even though the trie itself is correct.
/// This is an argument for realistic (>=32-byte) receipt fixtures in
/// anything that tests this function, not a defect this function papers
/// over.
#[must_use]
pub fn receipt_trie_root_and_proof(receipts_rlp: &[Vec<u8>], tx_index: u64) -> ([u8; 32], Vec<u8>, Vec<Vec<u8>>) {
    let mut target_key = Vec::new();
    tx_index.encode(&mut target_key);
    let target = Nibbles::unpack(&target_key);

    let mut entries: Vec<(Nibbles, usize)> = receipts_rlp
        .iter()
        .enumerate()
        .map(|(i, _)| {
            let mut key = Vec::new();
            (i as u64).encode(&mut key);
            (Nibbles::unpack(key), i)
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let retainer = ProofRetainer::from_iter([target.clone()]);
    let mut hash_builder = HashBuilder::default().with_proof_retainer(retainer);
    for (nibbles, idx) in entries {
        hash_builder.add_leaf(nibbles, &receipts_rlp[idx]);
    }
    let root = hash_builder.root();
    let proof_nodes: Vec<Vec<u8>> = hash_builder.take_proof_nodes().into_nodes_sorted().into_iter().map(|(_, n)| n.to_vec()).collect();
    (root.0, target_key, proof_nodes)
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
/// a snapshot instead of scanning from genesis. `snapshot_hash` is a
/// SHA-256 digest computed once at construction over every other field;
/// [`CheckpointSnapshot::verify`] is the RW-003 integrity check a store
/// must run before importing one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointSnapshot {
    pub chain_id: u64,
    pub head_hash: BlockHash,
    pub head_number: u64,
    pub progress: Vec<BlockProgress>,
    pub state_entries: Vec<StateEntry>,
    pub snapshot_hash: [u8; 32],
}

impl CheckpointSnapshot {
    #[must_use]
    pub fn new(chain_id: u64, head_hash: BlockHash, head_number: u64, progress: Vec<BlockProgress>, state_entries: Vec<StateEntry>) -> Self {
        let snapshot_hash = Self::compute_hash(chain_id, &head_hash, head_number, &progress, &state_entries);
        Self { chain_id, head_hash, head_number, progress, state_entries, snapshot_hash }
    }

    fn compute_hash(chain_id: u64, head_hash: &BlockHash, head_number: u64, progress: &[BlockProgress], state_entries: &[StateEntry]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(chain_id.to_le_bytes());
        hasher.update(head_hash.val.to_le_bytes());
        hasher.update(head_number.to_le_bytes());
        hasher.update((progress.len() as u64).to_le_bytes());
        for bp in progress {
            hasher.update(bp.hash.val.to_le_bytes());
            hasher.update(bp.parent_hash.val.to_le_bytes());
            hasher.update(bp.number.to_le_bytes());
            hasher.update(bp.num_events.to_le_bytes());
            hasher.update(bp.last_processed_event_index.to_le_bytes());
            hasher.update([u8::from(bp.is_complete)]);
            hasher.update([u8::from(bp.is_pruned)]);
        }
        hasher.update((state_entries.len() as u64).to_le_bytes());
        for entry in state_entries {
            hasher.update(entry.block_hash.val.to_le_bytes());
            hasher.update((entry.contract.len() as u64).to_le_bytes());
            hasher.update(&entry.contract);
            hasher.update((entry.key.len() as u64).to_le_bytes());
            hasher.update(&entry.key);
            hasher.update((entry.value.len() as u64).to_le_bytes());
            hasher.update(&entry.value);
        }
        hasher.finalize().into()
    }

    /// RW-003: true iff `snapshot_hash` matches a fresh recomputation over
    /// the snapshot's own fields. A store must call this before importing
    /// and refuse (leaving its own state untouched) when it returns false.
    #[must_use]
    pub fn verify(&self) -> bool {
        self.snapshot_hash == Self::compute_hash(self.chain_id, &self.head_hash, self.head_number, &self.progress, &self.state_entries)
    }
}
