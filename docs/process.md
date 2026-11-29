# Process

Adapted from `exophial/docs/process.md`, `armada-laconic/docs/process.md`, and
`lean-mend/docs/process.md` for `rust-watcher`.

## The one rule every source shares

**BUILD THE WHOLE MACHINE, SHALLOW AND RUNNING, BEFORE ANY PART OF IT IS DEEP.**

Stage 0 delivers one flat `BlockProgress` + `reorg-cursor` state machine in Lean 4
(`lean/RustWatcher/Spec/`), emitted into `#![no_std]` + `alloc` `crates/core-model`,
exercised end to end through `crates/watcher` against a substitute RPC and in-memory
SQLite store, and checked by all three gate kinds before deepening any single slice.

## Layers

1. **Specification (`lean/RustWatcher/Spec/`):** Lean 4.35.0 pure types, single
   invariant (`Invariant.lean` imports no `Machine.lean`), flat step transitions,
   zero `sorry`, `#print axioms` lists only declared primitives.
2. **Pure Core (`crates/core-model/`):** `#![no_std]`, `alloc`,
   `#![forbid(unsafe_code)]`, zero ambient clock/RNG/IO. Emitted by a tiny
   ADT/match `Lean -> Rust` emitter plus hand-authored Aeneas-safe Rust glue,
   and translation-validated back to Lean 4 via Charon + Aeneas so no unverified
   translator sits in the TCB.
3. **Audited Libraries + Imperative Shell (`crates/watcher/`):** `alloy` for
   chunked RPC ingestion and Ethereum MPT receipt/storage proofs, `rusqlite`
   for unified SQLite (`WAL`, `FOREIGN KEY ON DELETE CASCADE`, checkpoints),
   and `ContractWatcher` trait for protocol consumers (`armada-client`).
4. **System:** Driven against live EVM fixturenets (`armada-nitro` fixturenet)
   via `armada-client`.

## Strata and Executable Gates

Every gate emits one flat JSON object on stdout and exits non-zero on failure.
No skipped tests, no `xfail`, no ratchets.

- **Stratum 0 (Vocabulary):** Static gate checks every `Spec`/`Core` type appears in `glossary.md`.
- **Stratum 1 (State space as types):** One type per legal state, closed unions, named absences.
- **Stratum 2 (Invariant first):** Static gate checks `Invariant.lean` does not import `Machine.lean`; `#print axioms` and `NoSorry` pass.
- **Stratum 3 (Parse once at the edge):** Static gate checks zero `std::fs`/`std::net`/`serde_json` in `crates/core-model`.
- **Stratum 4 (Flat chart first):** Every transition has a reachability ("can happen") theorem.
- **Stratum 5 (Totality):** Mutation gate adds a variant to the core enum in a temp copy and asserts `lake build` and `cargo check` fail for non-exhaustive match.
- **Stratum 6 (Shallow E2E):** Execution gate drives extend -> crash-resume -> fork-reorg -> checkpoint end to end against substitutes, then real adapters.
- **Tour (7) & Properties (8) & Gluing Refinements (9):** Computed minimal transition tour ledger; property tests including generator properties; gluing invariants for each chart refinement.
