//! `crates/watcher`: the imperative shell around `rust_watcher_core_model`'s
//! pure `reorg-cursor` state machine (glossary.md). Everything here is
//! protocol-agnostic (RW-005) — the only chain-specific decision anywhere
//! upstream is `rust_watcher_core_model::step` itself, which this crate
//! calls but never reimplements.
//!
//! - [`types`]: `WatchedContract`, `IndexedEvent`, `ProofEnvelope` (RW-004,
//!   a real Ethereum Merkle-Patricia Trie inclusion proof verified via
//!   `alloy_trie::proof::verify_proof`), `CheckpointSnapshot` (RW-003, a
//!   SHA-256 content digest).
//! - [`traits`]: `BlockSource`, `ContractWatcher`, `WatcherStore`.
//! - [`store`] / [`sqlite`]: `InMemoryWatcherStore` and `SqliteWatcherStore`
//!   (the real `ON DELETE CASCADE` store, backed by an in-process
//!   `rusqlite::Connection` against the system `libsqlite3` — RW-003).
//! - [`rpc`]: `JsonRpcBlockSource`, a `BlockSource` over a plain HTTP/1.1
//!   JSON-RPC 2.0 Ethereum node connection (`std::net::TcpStream` +
//!   `serde_json`), with automatic chunked `eth_getLogs` and
//!   `eth_getProof`-sourced `ProofEnvelope`s.
//! - [`engine`]: `WatcherEngine`, the read -> pure `step` -> write sandwich.
#![forbid(unsafe_code)]

pub mod dto;
pub mod engine;
pub mod rpc;
pub mod server;
pub mod sqlite;
pub mod store;
pub mod traits;
pub mod types;

pub use engine::{ActivePoller, EngineError, WatcherEngine};
pub use server::{serve, serve_forever, IndexMode, ServerState};
pub use sqlite::{SqliteError, SqliteWatcherStore};
pub use store::{InMemoryError, InMemoryWatcherStore};
pub use traits::{BlockSource, ContractWatcher, ContractWatcherOutput, WatcherStore};
pub use types::{
    receipt_trie_root_and_proof, ActionIntent, BlockHash, BlockHeader, BlockProgress, CheckpointSnapshot, IndexedEvent,
    ProofEnvelope, ProofKind, StateEntry, WatchedContract,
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
