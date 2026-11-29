//! `InMemoryWatcherStore`: the Stratum 6.1 substitute [`WatcherStore`]
//! implementation. It implements the exact same cascade semantics the real
//! `SqliteWatcherStore` ([`crate::sqlite`]) gets from `ON DELETE CASCADE` —
//! `rollback_blocks` removing a `block-progress` row also removes every
//! `indexed_event`/`contract_state` row that named it — so the two stores
//! are interchangeable behind [`crate::traits::WatcherStore`] for tests that
//! run the same scenario against both.

use std::fmt;

use crate::traits::WatcherStore;
use crate::types::{BlockHash, BlockProgress, CheckpointSnapshot, IndexedEvent, StateEntry};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InMemoryError(pub String);

impl fmt::Display for InMemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "in-memory watcher store error: {}", self.0)
    }
}

impl std::error::Error for InMemoryError {}

#[derive(Debug, Default)]
pub struct InMemoryWatcherStore {
    /// Newest-first, mirroring `rust_watcher_core_model`'s chain shape.
    chain: Vec<BlockProgress>,
    events: Vec<IndexedEvent>,
    state: Vec<StateEntry>,
}

impl InMemoryWatcherStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl WatcherStore for InMemoryWatcherStore {
    type Error = InMemoryError;

    fn load_chain(&self) -> Result<Vec<BlockProgress>, Self::Error> {
        Ok(self.chain.clone())
    }

    fn apply_extend(&mut self, progress: &BlockProgress) -> Result<(), Self::Error> {
        self.chain.insert(0, progress.clone());
        Ok(())
    }

    fn apply_event_progress(
        &mut self,
        event: &IndexedEvent,
        last_processed_event_index: u64,
        is_complete: bool,
    ) -> Result<(), Self::Error> {
        let head = self
            .chain
            .first_mut()
            .ok_or_else(|| InMemoryError("apply_event_progress: chain is empty".into()))?;
        if head.hash != event.block_hash {
            return Err(InMemoryError(
                "apply_event_progress: event's block_hash is not the current head".into(),
            ));
        }
        head.last_processed_event_index = last_processed_event_index;
        head.is_complete = is_complete;
        let already_recorded = self
            .events
            .iter()
            .any(|e| e.block_hash == event.block_hash && e.log_index == event.log_index);
        if !already_recorded {
            self.events.push(event.clone());
        }
        Ok(())
    }

    fn rollback_blocks(&mut self, removed: &[BlockHash]) -> Result<(), Self::Error> {
        self.chain.retain(|bp| !removed.contains(&bp.hash));
        self.events.retain(|e| !removed.contains(&e.block_hash));
        self.state.retain(|s| !removed.contains(&s.block_hash));
        Ok(())
    }

    fn upsert_state(&mut self, entries: &[StateEntry]) -> Result<(), Self::Error> {
        for entry in entries {
            let existing = self.state.iter_mut().find(|s| {
                s.block_hash == entry.block_hash && s.contract == entry.contract && s.key == entry.key
            });
            match existing {
                Some(slot) => slot.value = entry.value.clone(),
                None => self.state.push(entry.clone()),
            }
        }
        Ok(())
    }

    fn list_events(&self, block_hash: &BlockHash) -> Result<Vec<IndexedEvent>, Self::Error> {
        let mut out: Vec<IndexedEvent> =
            self.events.iter().filter(|e| e.block_hash == *block_hash).cloned().collect();
        out.sort_by_key(|e| e.log_index);
        Ok(out)
    }

    fn export_checkpoint(&self, chain_id: u64) -> Result<CheckpointSnapshot, Self::Error> {
        let head = self
            .chain
            .first()
            .ok_or_else(|| InMemoryError("export_checkpoint: chain is empty".into()))?;
        Ok(CheckpointSnapshot::new(
            chain_id,
            head.hash.clone(),
            head.number,
            self.chain.clone(),
            self.state.clone(),
        ))
    }

    fn import_checkpoint(&mut self, snapshot: &CheckpointSnapshot) -> Result<(), Self::Error> {
        if !snapshot.verify() {
            return Err(InMemoryError(
                "import_checkpoint: snapshot failed integrity verification".into(),
            ));
        }
        self.chain = snapshot.progress.clone();
        self.state = snapshot.state_entries.clone();
        self.events.clear();
        Ok(())
    }
}
