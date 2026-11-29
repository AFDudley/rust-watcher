/-
Stratum 1 — state space as types (docs/process.md).

Closed algebraic types for the `block-progress` / `reorg-cursor` state
machine (glossary.md). Every constructor here is total and every field is
required — no field is ever optional/nullable inside this module ("parse,
don't validate", AGENTS.md "Functional core, imperative shell").

This file is read verbatim by `scripts/emit_rust.py`, which emits
`crates/core-model/src/generated.rs` from it. Keep the shape
(`structure ... where` / `inductive ... where` with one constructor per
line, `deriving` on its own trailing line) stable: the emitter is a
deterministic textual parser over exactly this grammar, not a general Lean
parser.
-/
namespace RustWatcher

/-- Fixed-width content-addressed block identifier. -/
structure BlockHash where
  val : UInt64
  deriving Repr, DecidableEq, Inhabited

/-- The zero hash, used as the parent of a genesis header. -/
def BlockHash.zero : BlockHash := ⟨0⟩

/-- A header as delivered by the upstream chain (mobymask-v2-watcher-ts
`BlockHeader`-shaped payload: hash, parent, number, timestamp). -/
structure BlockHeader where
  hash : BlockHash
  parentHash : BlockHash
  number : Nat
  timestamp : Nat
  deriving Repr, DecidableEq, Inhabited

/-- `block-progress` (glossary.md): a parent-hash-chained indexing record
enabling deterministic fork rollback and mid-block crash recovery. -/
structure BlockProgress where
  hash : BlockHash
  parentHash : BlockHash
  number : Nat
  numEvents : Nat
  lastProcessedEventIndex : Nat
  isComplete : Bool
  isPruned : Bool
  deriving Repr, DecidableEq, Inhabited

/-- Derived view of the `reorg-cursor`'s current position, computed from the
canonical chain's tip (`Machine.cursorOf`). -/
inductive CursorState where
  | empty
  | synced (head : BlockProgress)
  | midBlock (head : BlockProgress) (nextEventIndex : Nat)
  deriving Repr, DecidableEq, Inhabited

/-- What the `reorg-cursor` is asked to validate: either a newly observed
header (with the event count the ingester counted for it), or a request to
advance one event within the in-progress head block. -/
inductive WatcherRequest where
  | incomingHeader (header : BlockHeader) (numEvents : Nat)
  | advanceEvent
  deriving Repr, DecidableEq, Inhabited

/-- The result the `reorg-cursor` reports for a validated request — exactly
one of these five, chosen by `Machine.step`, which is total. -/
inductive WatcherAction where
  | extend
  | resumeEvent
  | rollbackAndExtend (depth : Nat)
  | noopDuplicate
  | rejectGap
  deriving Repr, DecidableEq, Inhabited

/-- `Machine.step`'s total result: the (possibly updated) canonical chain
plus the action taken to reach it. -/
structure StepResult where
  chain : List BlockProgress
  action : WatcherAction
  deriving Repr, DecidableEq, Inhabited

end RustWatcher
