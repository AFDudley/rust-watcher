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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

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
    /// `rust_watcher_core_model::step` returned an action whose documented
    /// postcondition (a non-empty `chain`) did not hold. This is a
    /// core-model defect, never a store or proof failure, so it is kept
    /// distinct from both: a caller that only expects `Store`/`InvalidProof`
    /// must not silently treat a broken invariant as one of those.
    Invariant(&'static str),
}

impl<E: std::fmt::Debug> std::fmt::Display for EngineError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(e) => write!(f, "watcher store error: {e:?}"),
            Self::InvalidProof { block_hash, log_index } => {
                write!(f, "proof envelope failed verification for block {:016x} log index {log_index}", block_hash.val)
            }
            Self::Invariant(msg) => write!(f, "watcher engine invariant violated: {msg}"),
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
                let head = result.chain.first().ok_or(EngineError::Invariant("step returned Extend with an empty chain"))?;
                self.store.apply_extend(head).map_err(EngineError::Store)?;
            }
            WatcherAction::RollbackAndExtend { depth } => {
                let removed: Vec<BlockHash> = old_chain[..*depth as usize].iter().map(|bp| bp.hash.clone()).collect();
                self.store.rollback_blocks(&removed).map_err(EngineError::Store)?;
                let head = result.chain.first().ok_or(EngineError::Invariant("step returned RollbackAndExtend with an empty chain"))?;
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
        let new_head = advance.chain.first().ok_or(EngineError::Invariant("step returned ResumeEvent with an empty chain"))?;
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

/// A cleanly stoppable, continuous background polling loop driving a
/// [`WatcherEngine`] (the multi-contract "active" serving mode's poller):
/// calls [`WatcherEngine::run_to_tip`] every `poll_interval`, checked in
/// short ticks between full-interval waits so a caller is never stuck
/// waiting out a long configured interval for [`Self::stop`] to actually
/// stop the thread. The first `EngineError` this loop ever sees (e.g. a
/// node serving a tampered proof, RW-004) stops the loop rather than
/// silently re-attempting the same failed check on the next tick — fail
/// fast, no retry — and [`Self::stop`] reports that error's message back
/// to the caller.
pub struct ActivePoller {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<Option<String>>>,
}

impl ActivePoller {
    /// Spawns the poll loop in a background thread, taking ownership of
    /// `engine`.
    pub fn spawn<B, W, S>(mut engine: WatcherEngine<B, W, S>, poll_interval: Duration) -> Self
    where
        B: BlockSource + Send + 'static,
        W: ContractWatcher + Send + 'static,
        S: WatcherStore + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let tick = Duration::from_millis(5);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                if let Err(e) = engine.run_to_tip() {
                    return Some(e.to_string());
                }
                let mut waited = Duration::ZERO;
                while waited < poll_interval {
                    if stop_bg.load(Ordering::SeqCst) {
                        return None;
                    }
                    thread::sleep(tick);
                    waited += tick;
                }
            }
            None
        });
        Self { stop, handle: Some(handle) }
    }

    /// Signals the loop to stop and blocks until the background thread
    /// has actually exited, returning the first `EngineError`'s rendered
    /// message if the loop stopped because of one rather than because of
    /// this call.
    pub fn stop(mut self) -> Option<String> {
        self.stop.store(true, Ordering::SeqCst);
        self.handle.take().and_then(|h| h.join().ok().flatten())
    }
}

impl Drop for ActivePoller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod active_poller_tests {
    use super::{ActivePoller, WatcherEngine};
    use crate::store::InMemoryWatcherStore;
    use crate::traits::{BlockSource, ContractWatcher, ContractWatcherOutput};
    use crate::types::{BlockHash, BlockHeader, IndexedEvent};
    use std::time::Duration;

    /// Never yields a header — stands in for a live node already at tip,
    /// so `run_to_tip` is a no-op every poll and the loop only ever stops
    /// via [`ActivePoller::stop`], not an `EngineError`.
    struct NoHeaders;
    impl BlockSource for NoHeaders {
        fn next_header(&mut self) -> Option<BlockHeader> {
            None
        }
        fn logs_for(&self, _block_hash: &BlockHash) -> Vec<IndexedEvent> {
            Vec::new()
        }
        fn fetch_proof(&self, _block_hash: &BlockHash, _kind: crate::types::ProofKind, _key: &[u8]) -> Option<crate::types::ProofEnvelope> {
            None
        }
    }

    struct Noop;
    impl ContractWatcher for Noop {
        fn handle_event(&self, _event: &IndexedEvent) -> ContractWatcherOutput {
            ContractWatcherOutput::default()
        }
    }

    /// `stop()` must return well inside one configured `poll_interval`,
    /// not after waiting one out — proves the short-tick stop check is
    /// actually load-bearing and not merely a single `sleep(poll_interval)`
    /// in disguise.
    #[test]
    fn stop_returns_promptly_within_one_long_poll_interval() {
        let engine = WatcherEngine::new(NoHeaders, Noop, InMemoryWatcherStore::new());
        let poller = ActivePoller::spawn(engine, Duration::from_secs(3600));
        std::thread::sleep(Duration::from_millis(20));
        let started = std::time::Instant::now();
        let last_error = poller.stop();
        assert!(last_error.is_none(), "a poller that never errors must report no last error on a clean stop");
        assert!(started.elapsed() < Duration::from_secs(1), "stop() must not block for anywhere near the configured poll_interval");
    }
}
