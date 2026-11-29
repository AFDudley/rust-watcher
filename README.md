# rust-watcher

Protocol-agnostic, verifiable Ethereum chain watcher library in Rust with a
`Lean -> Rust -> Lean` proved `#![no_std]` + `alloc` pure state-machine core.

Carries forward the `watcher-ts` -> `mobymask-v2-watcher-ts` lineage
(parent-hash-chained `BlockProgress`, intra-block resume, `ON DELETE CASCADE`
reorg rollback, proof-carrying receipt/storage queries, active/lazy sparse
block indexing, and portable checkpoint export/import) while deprecating
`cerc-io/watcher-v2`, `watcher-ts`, and Ponder.

Consumed as a pinned Cargo library crate by `armada-client` (and reusable by
any EVM protocol).
