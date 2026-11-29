//! `crates/watcher`: the imperative shell around `rust_watcher_core_model`'s
//! pure `reorg-cursor` state machine (glossary.md). Everything here is
//! protocol-agnostic (RW-005) — the only chain-specific decision anywhere
//! upstream is `rust_watcher_core_model::step` itself, which this crate
//! calls but never reimplements.
//!
//! - [`types`]: `WatchedContract`, `IndexedEvent`, `ProofEnvelope` (RW-004),
//!   `CheckpointSnapshot` (RW-003).
//! - [`traits`]: `BlockSource`, `ContractWatcher`, `WatcherStore`.
//! - [`store`] / [`sqlite`]: `InMemoryWatcherStore` and `SqliteWatcherStore`
//!   (the real `ON DELETE CASCADE` store, shelled out to the `sqlite3`
//!   binary — RW-003).
//! - [`engine`]: `WatcherEngine`, the read -> pure `step` -> write sandwich.
#![forbid(unsafe_code)]

mod digest;
pub mod engine;
pub mod sqlite;
pub mod store;
pub mod traits;
pub mod types;

pub use engine::{EngineError, WatcherEngine};
pub use sqlite::{SqliteError, SqliteWatcherStore};
pub use store::{InMemoryError, InMemoryWatcherStore};
pub use traits::{BlockSource, ContractWatcher, ContractWatcherOutput, WatcherStore};
pub use types::{
    ActionIntent, BlockHash, BlockHeader, BlockProgress, CheckpointSnapshot, IndexedEvent, ProofEnvelope, ProofKind,
    StateEntry, WatchedContract,
};

// Re-exported for callers that still want direct access to the pure
// core-model primitives alongside the shell built on top of them.
pub use rust_watcher_core_model::{action_label, cursor_of, step, CursorState, StepResult, WatcherAction, WatcherRequest};

#[cfg(test)]
mod tests {
    use super::{step, BlockHash, BlockHeader, CursorState, WatcherAction, WatcherRequest};

    #[test]
    fn exposes_the_core_model_step_function() {
        let header = BlockHeader {
            hash: BlockHash { val: 1 },
            parent_hash: BlockHash { val: 0 },
            number: 0,
            timestamp: 0,
        };
        let result = step(&[], &WatcherRequest::IncomingHeader { header, num_events: 0 });
        assert_eq!(result.action, WatcherAction::Extend);
        assert!(matches!(super::cursor_of(&result.chain), CursorState::Synced { .. }));
    }
}
