//! Protocol-agnostic watcher-shell traits (RW-005). These are the three
//! seams the imperative shell is built from: where blocks/proofs come from
//! ([`BlockSource`]), what a protocol does with a verified log
//! ([`ContractWatcher`]), and where derived state lives
//! ([`WatcherStore`]). None of them mention a specific chain or protocol.

use crate::types::{
    ActionIntent, BlockHash, BlockHeader, BlockProgress, CheckpointSnapshot, IndexedEvent,
    ProofEnvelope, ProofKind, StateEntry,
};

/// Supplies block headers, the decoded logs anchored to a block, and
/// receipt/storage inclusion proofs for a given key. The watcher engine
/// never reaches past this trait for chain data (RW-005: no protocol RPC
/// shape leaks into the engine).
pub trait BlockSource {
    /// The next header to index, in the order the source wants it applied —
    /// may be out of order with respect to the canonical chain (sparse
    /// indexing); the core-model `step` function is what decides whether an
    /// out-of-order header extends, reorgs, or is rejected as a gap.
    fn next_header(&mut self) -> Option<BlockHeader>;

    /// The decoded logs anchored to `block_hash`, in canonical `log_index`
    /// order, each already carrying its own [`ProofEnvelope`].
    fn logs_for(&self, block_hash: &BlockHash) -> Vec<IndexedEvent>;

    /// A standalone inclusion proof for `key` under `kind` at `block_hash`,
    /// independent of any specific event (used for e.g. a storage read a
    /// `ContractWatcher` requests out of band).
    fn fetch_proof(&self, block_hash: &BlockHash, kind: ProofKind, key: &[u8]) -> Option<ProofEnvelope>;
}

/// Output of handling one verified [`IndexedEvent`]: the pure derived state
/// records to persist, plus any side-effect intents to carry out alongside
/// them. Both are plain data — the trait method is pure.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContractWatcherOutput {
    pub state_entries: Vec<StateEntry>,
    pub action_intents: Vec<ActionIntent>,
}

/// A protocol-supplied handler (glossary.md `contract-watcher`): given one
/// verified, decoded log, it returns the derived state it implies. This is
/// the only seam where protocol-specific decoding logic lives; everything
/// upstream and downstream of it is generic over `Self`.
pub trait ContractWatcher {
    /// Handles one verified event. Pure: no I/O, no storage access — the
    /// shell persists whatever this returns.
    fn handle_event(&self, event: &IndexedEvent) -> ContractWatcherOutput;
}

/// The watcher's persistence boundary. Every method is named for the
/// write/read it performs; `rollback_blocks` is the one RW-001/RW-003 care
/// about — deleting the named orphaned `block-progress` rows must cascade
/// every derived `indexed_event`/`contract_state` row that depended on
/// them, whether the implementation is in-memory or the real SQLite
/// `ON DELETE CASCADE` store.
pub trait WatcherStore {
    type Error: core::fmt::Debug;

    /// The full canonical chain, newest-first — the same shape
    /// `rust_watcher_core_model::step` consumes and produces.
    fn load_chain(&self) -> Result<Vec<BlockProgress>, Self::Error>;

    /// Persists a single freshly-extended (or rolled-back-and-extended)
    /// head row.
    fn apply_extend(&mut self, progress: &BlockProgress) -> Result<(), Self::Error>;

    /// Persists one verified event plus the advanced per-block event
    /// cursor it represents, atomically.
    fn apply_event_progress(&mut self, event: &IndexedEvent, last_processed_event_index: u64, is_complete: bool) -> Result<(), Self::Error>;

    /// Deletes the named orphaned `block-progress` rows for a fork
    /// rollback. Every `indexed_event`/`contract_state` row derived from
    /// them must be gone afterward too.
    fn rollback_blocks(&mut self, removed: &[BlockHash]) -> Result<(), Self::Error>;

    /// Persists (merging by `(block_hash, contract, key)`) derived
    /// contract-state records.
    fn upsert_state(&mut self, entries: &[StateEntry]) -> Result<(), Self::Error>;

    /// Every event recorded for `block_hash`, in `log_index` order.
    fn list_events(&self, block_hash: &BlockHash) -> Result<Vec<IndexedEvent>, Self::Error>;

    /// A content-addressed export of the entire store: the full chain plus
    /// every live state entry (glossary.md `checkpoint-snapshot`).
    fn export_checkpoint(&self, chain_id: u64) -> Result<CheckpointSnapshot, Self::Error>;

    /// Replaces the store's chain and state with `snapshot`'s, after the
    /// caller has already verified [`CheckpointSnapshot::verify`] — a store
    /// implementation does not need to re-check integrity, but must not
    /// partially apply a snapshot it is given.
    fn import_checkpoint(&mut self, snapshot: &CheckpointSnapshot) -> Result<(), Self::Error>;
}
