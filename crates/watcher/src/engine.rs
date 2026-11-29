//! `WatcherEngine`: the Seemann sandwich composing `BlockSource` (read) ->
//! `rust_watcher_core_model::step` (pure) -> `WatcherStore` (write). This is
//! the only place the pure core-model chain-tip machine is driven from live
//! data; everything either side of `step` is an adapter.
//!
//! Header indexing ([`WatcherEngine::index_block`]) and per-event draining
//! ([`WatcherEngine::process_one_event`] / [`WatcherEngine::drain_pending_events`])
//! are deliberately separate primitives rather than one call that always
//! runs both to completion: a real process can be killed between any two
//! events of a block, and the only way to prove crash-resume genuinely
//! resumes (no duplicate, no skipped event) is to be able to stop after one
//! event and build a fresh engine on the same store. [`WatcherEngine::index_block_and_drain`]
//! and [`WatcherEngine::run_to_tip`] compose both for the common
//! continuous-stepping case.

use rust_watcher_core_model::{step, WatcherAction, WatcherRequest};

use crate::traits::{BlockSource, ContractWatcher, WatcherStore};
use crate::types::{BlockHash, BlockHeader, CheckpointSnapshot};

/// Every way indexing a header or draining an event can fail: a store I/O
/// failure, or the watcher boundary refusing a tampered proof before it is
/// ever handed to the `ContractWatcher` (stratum_3: "validate proof
/// commitments ... before importing or serving state").
#[derive(Debug)]
pub enum EngineError<E> {
    Store(E),
    /// `ProofEnvelope::verify` failed for an event the `BlockSource`
    /// offered — RW-004, enforced at the watcher boundary, not deferred to
    /// the store.
    InvalidProof { block_hash: BlockHash, log_index: u64 },
}

impl<E: std::fmt::Debug> std::fmt::Display for EngineError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(e) => write!(f, "watcher store error: {e:?}"),
            Self::InvalidProof { block_hash, log_index } => {
                write!(f, "proof envelope failed verification for block {:016x} log index {log_index}", block_hash.val)
            }
        }
    }
}

impl<E: std::fmt::Debug> std::error::Error for EngineError<E> {}

pub struct WatcherEngine<B, W, S> {
    block_source: B,
    contract_watcher: W,
    store: S,
}

impl<B: BlockSource, W: ContractWatcher, S: WatcherStore> WatcherEngine<B, W, S> {
    pub fn new(block_source: B, contract_watcher: W, store: S) -> Self {
        Self { block_source, contract_watcher, store }
    }

    #[must_use]
    pub fn store(&self) -> &S {
        &self.store
    }

    #[must_use]
    pub fn store_mut(&mut self) -> &mut S {
        &mut self.store
    }

    /// Consumes the engine, yielding its store back out — used to simulate
    /// "the process crashed and a fresh engine was built on the same
    /// store" in tests without an actual process restart.
    pub fn into_store(self) -> S {
        self.store
    }

    /// Runs the pure `step` for `header` against the store's current chain
    /// and persists whatever it decided: a plain extend, or a multi-block
    /// rollback-and-extend that deletes every orphaned ancestor so the
    /// store cascades their derived events/state. Does not drain the new
    /// head's events — call [`Self::drain_pending_events`] (or
    /// [`Self::index_block_and_drain`]) separately. Headers may arrive out
    /// of order (sparse indexing): `step` is what decides
    /// extend/reorg/reject, this method only ever persists whatever action
    /// it returned.
    pub fn index_block(&mut self, header: BlockHeader) -> Result<WatcherAction, EngineError<S::Error>> {
        let old_chain = self.store.load_chain().map_err(EngineError::Store)?;
        let num_events = self.block_source.logs_for(&header.hash).len() as u64;
        let result = step(&old_chain, &WatcherRequest::IncomingHeader { header, num_events });

        match &result.action {
            WatcherAction::Extend => {
                let head = result.chain.first().expect("Extend always yields a non-empty chain");
                self.store.apply_extend(head).map_err(EngineError::Store)?;
            }
            WatcherAction::RollbackAndExtend { depth } => {
                let removed: Vec<BlockHash> = old_chain[..*depth as usize].iter().map(|bp| bp.hash.clone()).collect();
                self.store.rollback_blocks(&removed).map_err(EngineError::Store)?;
                let head = result.chain.first().expect("RollbackAndExtend always yields a non-empty chain");
                self.store.apply_extend(head).map_err(EngineError::Store)?;
            }
            WatcherAction::NoopDuplicate | WatcherAction::RejectGap | WatcherAction::ResumeEvent => {}
        }
        Ok(result.action)
    }

    /// Processes exactly one pending event for `block_hash`'s head, if any:
    /// `Ok(true)` if an event was verified and persisted, `Ok(false)` if
    /// there was nothing to do (chain empty, `block_hash` is not the
    /// current head, the head is already complete, or the source has no
    /// more logs for it). Always re-derives the next index from
    /// `store.load_chain()`, so calling this on a fresh `WatcherEngine`
    /// backed by the same store resumes from exactly where a prior,
    /// crashed engine left off.
    pub fn process_one_event(&mut self, block_hash: &BlockHash) -> Result<bool, EngineError<S::Error>> {
        let chain = self.store.load_chain().map_err(EngineError::Store)?;
        let Some(head) = chain.first() else { return Ok(false) };
        if head.hash != *block_hash || head.is_complete {
            return Ok(false);
        }
        let next_index = head.last_processed_event_index;
        let events = self.block_source.logs_for(block_hash);
        let Some(event) = events.get(next_index as usize) else { return Ok(false) };

        if !event.proof.verify() {
            return Err(EngineError::InvalidProof { block_hash: block_hash.clone(), log_index: event.log_index });
        }

        let outcome = self.contract_watcher.handle_event(event);
        let advance = step(&chain, &WatcherRequest::AdvanceEvent);
        if advance.action != WatcherAction::ResumeEvent {
            return Ok(false);
        }
        let new_head = advance.chain.first().expect("ResumeEvent always yields a head");
        self.store
            .apply_event_progress(event, new_head.last_processed_event_index, new_head.is_complete)
            .map_err(EngineError::Store)?;
        self.store.upsert_state(&outcome.state_entries).map_err(EngineError::Store)?;
        Ok(true)
    }

    /// Repeatedly calls [`Self::process_one_event`] until it reports
    /// nothing left to do, returning how many events were processed.
    pub fn drain_pending_events(&mut self, block_hash: &BlockHash) -> Result<u64, EngineError<S::Error>> {
        let mut processed = 0u64;
        while self.process_one_event(block_hash)? {
            processed += 1;
        }
        Ok(processed)
    }

    /// [`Self::index_block`] followed by [`Self::drain_pending_events`] for
    /// the new head, when the header was accepted (extended or
    /// rolled-back-and-extended) — the common case for continuous
    /// stepping.
    pub fn index_block_and_drain(&mut self, header: BlockHeader) -> Result<WatcherAction, EngineError<S::Error>> {
        let hash = header.hash.clone();
        let action = self.index_block(header)?;
        if matches!(action, WatcherAction::Extend | WatcherAction::RollbackAndExtend { .. }) {
            self.drain_pending_events(&hash)?;
        }
        Ok(action)
    }

    /// Active continuous stepping: pulls headers from the `BlockSource` via
    /// `next_header` until exhausted, indexing and draining each in turn.
    pub fn run_to_tip(&mut self) -> Result<Vec<WatcherAction>, EngineError<S::Error>> {
        let mut actions = Vec::new();
        while let Some(header) = self.block_source.next_header() {
            actions.push(self.index_block_and_drain(header)?);
        }
        Ok(actions)
    }

    pub fn export_checkpoint(&self, chain_id: u64) -> Result<CheckpointSnapshot, EngineError<S::Error>> {
        self.store.export_checkpoint(chain_id).map_err(EngineError::Store)
    }

    /// Imports `snapshot`; the store itself is the boundary that calls
    /// `CheckpointSnapshot::verify` and refuses a tampered one (RW-003) —
    /// this method only forwards.
    pub fn import_checkpoint(&mut self, snapshot: &CheckpointSnapshot) -> Result<(), EngineError<S::Error>> {
        self.store.import_checkpoint(snapshot).map_err(EngineError::Store)
    }
}
