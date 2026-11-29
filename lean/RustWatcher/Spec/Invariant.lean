/-
Stratum 2 — invariant first (docs/process.md).

`machineInvariant` is defined over the canonical `BlockProgress` chain alone,
with no reference to `Machine.lean` (the static gate in `scripts/gate.sh`
greps this file's imports to enforce that: the invariant must be statable
without the step function that is supposed to preserve it, or it is not an
independent check).
-/
import RustWatcher.Spec.Types

namespace RustWatcher

/-- Every adjacent pair in the chain (ordered tip-first: `head :: ancestors`)
is parent-linked and strictly descending in block number. Holds vacuously on
`[]` and singletons — there is nothing to link yet. -/
def chainLinked : List BlockProgress → Prop
  | [] => True
  | [_] => True
  | a :: b :: rest => a.number > b.number ∧ a.parentHash = b.hash ∧ chainLinked (b :: rest)

/-- Dropping the newest entries of a linked chain leaves a linked chain: the
property is defined over adjacent pairs *within* the list, so a suffix never
loses a pair it didn't already contain. Used by the fork-rollback case of
`Machine.step`, which drops a prefix of orphaned blocks. -/
theorem chainLinked_tail (a : BlockProgress) (rest : List BlockProgress)
    (h : chainLinked (a :: rest)) : chainLinked rest := by
  cases rest with
  | nil => trivial
  | cons b bs => exact h.2.2

/-- Precondition `chainLinked_cons` needs on the current tip of `chain`
before prepending `bp`: nothing, if `chain` is empty; otherwise `bp` must
strictly extend it. -/
def headLinks (bp : BlockProgress) : List BlockProgress → Prop
  | [] => True
  | b :: _ => bp.number > b.number ∧ bp.parentHash = b.hash

/-- Prepending a new tip `bp` preserves `chainLinked`, given `bp` links to the
current tip (or the chain was empty). -/
theorem chainLinked_cons (bp : BlockProgress) (chain : List BlockProgress)
    (h : chainLinked chain) (hHead : headLinks bp chain) :
    chainLinked (bp :: chain) := by
  cases chain with
  | nil => trivial
  | cons b bs => exact ⟨hHead.1, hHead.2, h⟩

/-- Per-entry progress bookkeeping is internally consistent: the processed
index never exceeds the event count, and completion is exactly reaching it. -/
def progressSane (bp : BlockProgress) : Prop :=
  bp.lastProcessedEventIndex ≤ bp.numEvents ∧
    (bp.isComplete ↔ bp.lastProcessedEventIndex = bp.numEvents)

/-- The single invariant the `reorg-cursor`'s canonical chain must hold at
every observable step: parent-hash-linked and strictly monotonic block
numbers, and sane per-entry progress bookkeeping on every entry. -/
def machineInvariant (chain : List BlockProgress) : Prop :=
  chainLinked chain ∧ ∀ bp ∈ chain, progressSane bp

/-- What `Machine.step` may assume of the chain it is handed. -/
def machinePrecondition (chain : List BlockProgress) : Prop := machineInvariant chain

/-- What `Machine.step` must leave true of the chain it returns. -/
def machinePostcondition (chain : List BlockProgress) : Prop := machineInvariant chain

theorem machineInvariant_tail (a : BlockProgress) (rest : List BlockProgress)
    (h : machineInvariant (a :: rest)) : machineInvariant rest :=
  ⟨chainLinked_tail a rest h.1, fun bp hbp => h.2 bp (List.mem_cons_of_mem a hbp)⟩

theorem machineInvariant_cons (bp : BlockProgress) (chain : List BlockProgress)
    (h : machineInvariant chain) (hp : progressSane bp) (hHead : headLinks bp chain) :
    machineInvariant (bp :: chain) :=
  ⟨chainLinked_cons bp chain h.1 hHead, by
    intro x hx
    cases List.mem_cons.mp hx with
    | inl heq => exact heq ▸ hp
    | inr hmem => exact h.2 x hmem⟩

end RustWatcher
