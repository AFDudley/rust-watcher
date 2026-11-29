# Glossary

Every public type in `lean/RustWatcher/Spec/` and `crates/core-model/` uses
one canonical term defined here (Stratum 0, `docs/process.md`).

| Term | Definition | Source |
|---|---|---|
| `block-progress` | Parent-hash-chained indexing record `(blockHash, parentHash, blockNumber, numEvents, lastProcessedEventIndex, isComplete, isPruned)` enabling deterministic fork rollback and mid-block crash recovery. | `mobymask-v2-watcher-ts/src/entity/BlockProgress.ts` |
| `reorg-cursor` | Pure chain-tip tracker deciding whether an incoming header extends the canonical tip, triggers a fork unwind to a common ancestor, or is a duplicate/stale block. | `docs/process.md` |
| `proof-envelope` | Content-addressed event or storage value paired with its Ethereum Merkle-Patricia receipt/storage proof anchored to a `blockHash`. | `mobymask-v2-watcher-ts/README.md` |
| `checkpoint-snapshot` | Portable, content-addressed export/import state boundary allowing new clients to bootstrap without scanning from genesis. | `mobymask-v2-watcher-ts/src/cli/export-state.ts` |
| `contract-watcher` | Protocol-supplied handler trait consuming verified decoded logs and emitting pure state updates or action effects. | `docs/process.md` |
| `core-model` | Single `#![no_std]` + `alloc`, `#![forbid(unsafe_code)]` Rust crate owning all pure watcher state transitions, emitted from Lean 4 and translation-validated back to Lean 4 via Charon + Aeneas. | `armada-laconic/labbook/2026-11-02-lean-as-the-unified-model.md` |
| `translation-validation` | Verification of an untrusted `Lean -> Rust` emitter by lifting the compiled Rust MIR back to Lean via Charon + Aeneas and proving equivalence to the Left Lean spec. | `armada-laconic/labbook/2026-11-02-lean-as-the-unified-model.md` |
| `gluing-invariant` | Relation connecting a refined state-machine chart level to its abstract predecessor. | `exophial/docs/process.md` |
