# rust-watcher

Protocol-agnostic, verifiable Ethereum chain watcher library in Rust with a
`Lean -> Rust -> Lean` proved `#![no_std]` + `alloc` pure state-machine core.

## Overview & Lineage

`rust-watcher` carries forward the `watcher-ts` -> `mobymask-v2-watcher-ts`
lineage — parent-hash-chained `BlockProgress`, intra-block crash-resume,
`ON DELETE CASCADE` reorg rollback, proof-carrying receipt/storage queries,
active/lazy sparse block indexing, and portable checkpoint export/import —
re-expressed as a Lean-specified, translation-validated Rust library instead
of a TypeScript service.

It deprecates:

- **`cerc-io/watcher-v2`** and **`watcher-ts`** — the original TypeScript
  watcher services this crate's data model and CLI surface are derived from.
- **Ponder** — an indexing framework with overlapping surface area
  (`/v1/logs` cursor pagination mirrors Ponder's own feed shape) but no
  machine-checked core and no proof-carrying query responses.

Consumed as a pinned Cargo library crate by `armada-client` (and reusable by
any EVM protocol via the `ContractWatcher` trait), and run against live EVM
fixturenets through `armada-nitro`.

## Architecture

```
Lean 4.35.0 spec  -->  #![no_std] + alloc core-model  -->  imperative shell
(lean/RustWatcher)     (crates/core-model)                (crates/watcher)
```

1. **Specification — `lean/RustWatcher/Spec/`.** Lean 4.35.0 pure types and a
   single invariant (`Invariant.lean` imports no `Machine.lean`). Zero
   `sorry`; `#print axioms` lists only declared primitives.
2. **Pure core — `crates/core-model/`.** `#![no_std]`, `alloc`,
   `#![forbid(unsafe_code)]`, zero ambient clock/RNG/IO. Emitted from the
   Lean spec by a tiny ADT/match emitter (`scripts/emit_rust.py`) plus
   hand-authored Aeneas-safe Rust glue, and translation-validated back to
   Lean 4 via Charon + Aeneas so no unverified translator sits in the
   trusted computing base. Owns every pure state transition
   (`rust_watcher_core_model::step`): extend, rollback-and-extend,
   reject-gap, resume-event, noop-duplicate.
3. **Imperative shell — `crates/watcher/`.** Everything either side of
   `step` is an adapter:
   - **`rusqlite`** against the system `libsqlite3`, `PRAGMA journal_mode =
     WAL` for concurrent reader/poller access, and `PRAGMA foreign_keys = ON`
     with `ON DELETE CASCADE` so deleting an orphaned `block_progress` row on
     reorg automatically removes every derived `indexed_event`/
     `contract_state` row — the database engine owns that cascade, not
     application code.
   - **`alloy-trie`** Storage and Receipt Merkle-Patricia-Trie proofs: every
     served event or state value carries a `ProofEnvelope` anchored to its
     `blockHash`, verified at the watcher boundary (`WatcherEngine`) before
     it is ever persisted or handed to a `ContractWatcher`.
   - **A chunked HTTP/1.1 JSON-RPC client** (`rpc.rs`) and a hand-rolled
     HTTP/1.1 query server (`server.rs`) — both `std::net` plus
     `serde_json`, no async runtime, no new crates.io dependency beyond what
     the crate already pins.

`WatcherEngine` (`crates/watcher/src/engine.rs`) is the Seemann sandwich
composing `BlockSource` (read) -> `rust_watcher_core_model::step` (pure) ->
`WatcherStore` (write) — the only place the pure chain-tip machine is driven
from live data.

## Repository Layout

| Path | Contents |
|---|---|
| `lean/RustWatcher/` | Lean 4 specification: state machine, invariant, conformance harness. |
| `crates/core-model/` | `#![no_std]` + `alloc` pure state machine emitted from the Lean spec. |
| `crates/watcher/src/` | Imperative shell library: `engine.rs`, `sqlite.rs`, `server.rs`, `rpc.rs`, `store.rs`, `traits.rs`, `types.rs`, `dto.rs`. |
| `crates/watcher/src/bin/rust-watcher.rs` | CLI binary wiring the library's subcommands to argv. |
| `crates/watcher/tests/` | End-to-end tests: watcher lifecycle, SQLite/MPT/RPC adapters, CLI + HTTP conformance, live chunked RPC. |
| `scripts/gate.sh` | Single executable gate entrypoint: static purity checks, Lean build, mutation gate, Rust test suites. |
| `scripts/emit_rust.py` | Lean -> Rust core-model emitter (drift-checked by the gate). |
| `docs/` | Process, testing, and verification-methodology notes. |
| `glossary.md` | Canonical term definitions shared by the Lean spec and the core model. |

## Prerequisites & Quickstart

Requires a pinned Rust 1.86.0 toolchain (see `nix/pins.nix`) and, for the Lean
gates, `lake`/`leanprover/lean4:v4.35.0` (see `lean-toolchain`). The Nix flake
(`flake.nix`) provides both reproducibly and offline.

```sh
# Build the library and CLI binary
cargo build --offline

# Run the full Rust test suite (unit + integration/e2e)
cargo test --offline

# Run the full verification gate (Lean + Rust + mutation + static checks)
bash scripts/gate.sh
```

### As a library dependency

```toml
[dependencies]
rust-watcher = { git = "https://github.com/AFDudley/rust-watcher.git" }
```

Implement `ContractWatcher` for your protocol's log decoding and hand it to
`WatcherEngine::new(block_source, contract_watcher, store)`.

### CLI commands

The `rust-watcher` binary (`crates/watcher/src/bin/rust-watcher.rs`) exposes
one subcommand per lifecycle operation, each a thin wrapper over the same
library functions the HTTP server calls — the CLI and the server can never
disagree about what a request means.

| Subcommand | Purpose |
|---|---|
| `watch-contract --db <path> --address <hex> --kind <text> --start-block <n>` | Registers a protocol-supplied contract to watch in a standalone table. |
| `index-block --db <path> --mode active\|lazy [--input <path>]` | Indexes one block (header + events) read from `--input` (or stdin). |
| `export-state --db <path> [--chain-id <n>] [--out <path>]` | Exports a portable `CheckpointSnapshot` to `--out` (or stdout). |
| `import-state --db <path> [--input <path>]` | Imports and integrity-verifies a `CheckpointSnapshot`. |
| `serve --db <path> [--listen <addr>] --mode active\|lazy [--rpc-url <url> --watch <addr_hex>@<start_block> ...]` | Runs the HTTP query server; `--mode active` additionally validates `/index-block` headers against the canonical chain, and `--rpc-url` starts a background `ActivePoller` driving live multi-contract indexing. |

## HTTP Query API

Routes served by `serve` (`crates/watcher/src/server.rs`), all JSON:

| Method | Path | Purpose |
|---|---|---|
| `GET` | `/health` | Liveness + configured `mode`. |
| `GET` | `/latest-block` | Current canonical chain head. |
| `GET` | `/v1/logs` | Ponder-style cursor-paginated log feed: `{"items":[...],"pageInfo":{...}}`. |
| `GET` | `/events` | Same filter as `/v1/logs`, returned as a flat array. |
| `GET` | `/proof` | Proof-carrying lookup by `blockHash`/`kind`/`key`; verifies the stored `ProofEnvelope` before serving it. |
| `GET` | `/checkpoint/export` | Exports a portable `CheckpointSnapshot` for the given `chainId`. |
| `POST` | `/checkpoint/import` | Imports a `CheckpointSnapshot`, rejecting one that fails integrity verification. |
| `POST` | `/index-block` | Indexes a block; in `active` mode rejects (`409`) a header that does not connect to the canonical chain. |

## Verification Gate

`scripts/gate.sh` is the single executable gate entrypoint — every mode emits
one flat JSON object on stdout and exits non-zero on failure:

| Mode | Verifies |
|---|---|
| `all` (default) | Static purity, Lean build + zero-`sorry`, emitter drift, the Stratum-5 mutation gate, `cargo test`. |
| `--verify-core-model` | The pure core-model subset of `all` (purity, Lean, emitter, mutation, `cargo test`), without the watcher-shell/invariant-independence checks. |
| `--verify-watcher` | Watcher lifecycle e2e: extend, crash-resume, reorg cascade, proof envelopes, checkpoints, SQLite cascade. |
| `--verify-adapters` | Adapter integration e2e: real `rusqlite` cascade, MPT proofs, RPC chunking/reorg. |
| `--verify-cli-conformance` | Lean-vs-Rust conformance plus CLI/HTTP e2e: logs, proof, checkpoint, lazy indexing. |
| `--verify-live-rpc` | Live chunked RPC, receipt-trie verification, multi-contract reorg cascade, active-poll HTTP. |
| `--verify-readme-asp301` | This README's completeness and zero production `.unwrap()`/`.expect()` calls outside `#[cfg(test)]` in `crates/watcher/src/`, in addition to running every check above. |

## Related Repositories

| Repository | Relationship |
|---|---|
| `AFDudley/armada-client` | Consumes `rust-watcher` as a pinned library crate via its `ContractWatcher` trait. |
| `AFDudley/armada-nitro` | Live EVM fixturenet this watcher is driven against for system-level verification. |
| `AFDudley/armada-lean` | Shared Lean 4 verification methodology and tooling this repo's `lean/` layer follows. |
| `cerc-io/watcher-v2` (deprecated) | Original TypeScript watcher service this crate's data model and CLI surface are derived from. |
