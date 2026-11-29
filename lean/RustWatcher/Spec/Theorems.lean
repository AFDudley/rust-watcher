/-
Stratum 4/5 — totality and invariant preservation; Stratum 8 reachability.

`step_preserves_invariant` proves `machineInvariant` holds across every
constructor `Machine.step` can produce (duplicate/no-op, canonical
extension, intra-block resume, and fork rollback alike). The three
`_reachable` theorems below witness that `extend`, `resumeEvent`, and
`rollbackAndExtend` are not merely defined but actually producible ("can
happen", docs/process.md Stratum 4) from some real chain and request.

Zero `sorry` anywhere below; the `#print axioms` lines at the end are read by
`scripts/gate.sh`'s `no_sorry_ok` check, which fails if `sorryAx` appears in
their output.
-/
import RustWatcher.Spec.Types
import RustWatcher.Spec.Invariant
import RustWatcher.Spec.Machine

namespace RustWatcher

/-- Whatever `findAncestor` finds is a hash-matching entry whose own suffix
is still `chainLinked` (if the whole chain was) and all of whose members
really are members of the searched chain. This is what lets `step`'s
fork-rollback branch splice a new tip onto `findAncestor`'s result and keep
`machineInvariant`. -/
theorem findAncestor_spec (target : BlockHash) (chain : List BlockProgress) :
    ∀ d suf, findAncestor target chain = some (d, suf) →
      ∃ hd tl, suf = hd :: tl ∧ hd.hash = target ∧
        (chainLinked chain → chainLinked suf) ∧ (∀ bp, bp ∈ suf → bp ∈ chain) := by
  induction chain with
  | nil =>
    intro d suf h
    simp [findAncestor] at h
  | cons b bs ih =>
    intro d suf h
    unfold findAncestor at h
    split at h
    · next hb =>
      simp only [Option.some.injEq, Prod.mk.injEq] at h
      obtain ⟨hd1, hd2⟩ := h
      subst hd1
      subst hd2
      exact ⟨b, bs, rfl, hb, id, fun bp hbp => hbp⟩
    · next _hb =>
      cases hfa : findAncestor target bs with
      | none => rw [hfa] at h; simp at h
      | some q =>
        obtain ⟨d', suf'⟩ := q
        simp only [hfa, Option.map_some, Option.some.injEq, Prod.mk.injEq] at h
        obtain ⟨_hd1, hd2⟩ := h
        obtain ⟨hd, tl, hsufeq, hhash, hlink, hmem⟩ := ih d' suf' hfa
        refine ⟨hd, tl, ?_, hhash, ?_, ?_⟩
        · rw [← hd2]; exact hsufeq
        · intro hc
          rw [← hd2]
          exact hlink (chainLinked_tail b bs hc)
        · intro bp hbp
          rw [← hd2] at hbp
          exact List.mem_cons_of_mem b (hmem bp hbp)

/-- `Machine.step` never breaks `machineInvariant`: every one of its five
`WatcherAction` outcomes leaves the resulting chain satisfying it, given it
held on the way in. This is the chart-wide preservation proof Stratum 2/4
demand across *every* constructor of `step`, not just the happy path. -/
theorem step_preserves_invariant (chain : List BlockProgress) (req : WatcherRequest)
    (h : machinePrecondition chain) : machinePostcondition (step chain req).chain := by
  unfold machinePrecondition machinePostcondition at *
  unfold step
  cases req with
  | advanceEvent =>
    cases chain with
    | nil => exact h
    | cons head rest =>
      dsimp only
      split
      · next => exact h
      · next hcomplete =>
        have hinv_head : progressSane head := h.2 head List.mem_cons_self
        have hle : head.lastProcessedEventIndex ≤ head.numEvents := hinv_head.1
        have hneq : head.lastProcessedEventIndex ≠ head.numEvents :=
          fun heq => hcomplete (hinv_head.2.mpr heq)
        have hlt : head.lastProcessedEventIndex < head.numEvents := by omega
        have hheadlinks :
            headLinks { head with
              lastProcessedEventIndex := head.lastProcessedEventIndex + 1
              isComplete := decide (head.lastProcessedEventIndex + 1 = head.numEvents) } rest := by
          cases rest with
          | nil => trivial
          | cons b bs => exact ⟨h.1.1, h.1.2.1⟩
        refine ⟨chainLinked_cons _ rest (chainLinked_tail head rest h.1) hheadlinks, ?_⟩
        intro x hx
        cases List.mem_cons.mp hx with
        | inl heq =>
          subst heq
          refine ⟨?_, ?_⟩
          · show head.lastProcessedEventIndex + 1 ≤ head.numEvents
            omega
          · show decide (head.lastProcessedEventIndex + 1 = head.numEvents) = true ↔
                head.lastProcessedEventIndex + 1 = head.numEvents
            simp
        | inr hmem => exact h.2 x (List.mem_cons_of_mem head hmem)
  | incomingHeader hdr n =>
    cases chain with
    | nil =>
      dsimp only
      refine ⟨trivial, ?_⟩
      intro x hx
      have hxeq : x = freshEntry hdr n := by simpa using hx
      subst hxeq
      refine ⟨Nat.zero_le _, ?_⟩
      show decide (0 = n) = true ↔ 0 = n
      simp
    | cons head rest =>
      dsimp only
      split
      · next => exact h
      · next _hne =>
        split
        · next hcond =>
          have hheadlinks : headLinks (freshEntry hdr n) (head :: rest) := by
            constructor
            · show hdr.number > head.number
              have := hcond.2
              omega
            · exact hcond.1
          refine machineInvariant_cons (freshEntry hdr n) (head :: rest) h ?_ hheadlinks
          refine ⟨Nat.zero_le _, ?_⟩
          show decide (0 = n) = true ↔ 0 = n
          simp
        · next _hcond =>
          cases hfa : findAncestor hdr.parentHash rest with
          | none => exact h
          | some q =>
            obtain ⟨depth, suf⟩ := q
            cases suf with
            | nil =>
              obtain ⟨hd, tl, hsufeq, _, _, _⟩ :=
                findAncestor_spec hdr.parentHash rest depth [] hfa
              exact absurd hsufeq (by simp)
            | cons ancestor tailRest =>
              dsimp only
              split
              · next hnum =>
                obtain ⟨hd, tl, hsufeq, hhash, hlink, hmem⟩ :=
                  findAncestor_spec hdr.parentHash rest depth (ancestor :: tailRest) hfa
                obtain ⟨heq1, _heq2⟩ := List.cons.injEq .. |>.mp hsufeq
                subst heq1
                have hrestlinked : chainLinked rest := chainLinked_tail head rest h.1
                have hsuflinked : chainLinked (ancestor :: tailRest) := hlink hrestlinked
                have hsufinv : ∀ bp ∈ ancestor :: tailRest, progressSane bp := by
                  intro bp hbp
                  exact h.2 bp (List.mem_cons_of_mem head (hmem bp hbp))
                have hheadlinks : headLinks (freshEntry hdr n) (ancestor :: tailRest) := by
                  refine ⟨?_, ?_⟩
                  · show hdr.number > ancestor.number
                    omega
                  · show hdr.parentHash = ancestor.hash
                    rw [hhash]
                refine machineInvariant_cons (freshEntry hdr n) (ancestor :: tailRest)
                  ⟨hsuflinked, hsufinv⟩ ?_ hheadlinks
                refine ⟨Nat.zero_le _, ?_⟩
                show decide (0 = n) = true ↔ 0 = n
                simp
              · next => exact h

/-- Canonical extension is reachable: an empty cursor validating a genesis
header reports `extend`. -/
theorem extend_reachable :
    ∃ (chain : List BlockProgress) (req : WatcherRequest), (step chain req).action = .extend := by
  refine ⟨[], .incomingHeader ⟨⟨1⟩, BlockHash.zero, 0, 0⟩ 0, ?_⟩
  decide

/-- Intra-block crash-resume is reachable: a cursor mid-way through a
two-event block that validates `advanceEvent` reports `resumeEvent`. -/
theorem midBlock_resume_reachable :
    ∃ (chain : List BlockProgress) (req : WatcherRequest), (step chain req).action = .resumeEvent := by
  refine ⟨[{ hash := ⟨1⟩, parentHash := BlockHash.zero, number := 0, numEvents := 2
             lastProcessedEventIndex := 0, isComplete := false, isPruned := false }], .advanceEvent, ?_⟩
  decide

/-- Multi-block fork reorg rollback is reachable: an incoming header whose
parent is two blocks back on the recorded chain reports
`rollbackAndExtend 2`. -/
theorem fork_rollback_reachable :
    ∃ (chain : List BlockProgress) (req : WatcherRequest) (d : Nat),
      (step chain req).action = .rollbackAndExtend d := by
  refine ⟨
    [ { hash := ⟨3⟩, parentHash := ⟨2⟩, number := 2, numEvents := 0
        lastProcessedEventIndex := 0, isComplete := true, isPruned := false }
    , { hash := ⟨2⟩, parentHash := ⟨1⟩, number := 1, numEvents := 0
        lastProcessedEventIndex := 0, isComplete := true, isPruned := false }
    , { hash := ⟨1⟩, parentHash := BlockHash.zero, number := 0, numEvents := 0
        lastProcessedEventIndex := 0, isComplete := true, isPruned := false } ],
    .incomingHeader ⟨⟨4⟩, ⟨1⟩, 1, 0⟩ 0, 2, ?_⟩
  decide

#print axioms step_preserves_invariant
#print axioms extend_reachable
#print axioms midBlock_resume_reachable
#print axioms fork_rollback_reachable

end RustWatcher
