/-
Stratum 4 — flat chart first (docs/process.md).

`step` is the total pure transition function of the `reorg-cursor`
(glossary.md): given the canonical chain it has recorded so far and a
request, it always returns a `StepResult` — it never panics, loops, or
refuses to answer (goal g0: "if a reorg-cursor validates a block-progress
then the reorg-cursor reports a result").
-/
import RustWatcher.Spec.Types

namespace RustWatcher

/-- The chain-tip view the cursor would report for a given canonical chain
(`[]` is `.empty`; otherwise `.synced`/`.midBlock` from the tip's own
bookkeeping). -/
def cursorOf : List BlockProgress → CursorState
  | [] => .empty
  | head :: _ =>
      if head.isComplete then .synced head else .midBlock head head.lastProcessedEventIndex

/-- Search `chain` for the first entry whose `hash` is `target`, reporting
how many newer entries precede it (`0` if it is the head of `chain`) and the
suffix starting at that entry. -/
def findAncestor (target : BlockHash) : List BlockProgress → Option (Nat × List BlockProgress)
  | [] => none
  | b :: bs =>
      if b.hash = target then
        some (0, b :: bs)
      else
        (findAncestor target bs).map (fun p => (p.1 + 1, p.2))

/-- Build the fresh canonical entry for a just-validated header: it always
starts at event `0`, complete only if it carries no events. -/
def freshEntry (hdr : BlockHeader) (numEvents : Nat) : BlockProgress where
  hash := hdr.hash
  parentHash := hdr.parentHash
  number := hdr.number
  numEvents := numEvents
  lastProcessedEventIndex := 0
  isComplete := decide (0 = numEvents)
  isPruned := false

/-- The `reorg-cursor`'s total step function. Every branch returns; there is
no partiality anywhere in this definition. -/
def step (chain : List BlockProgress) (req : WatcherRequest) : StepResult :=
  match req with
  | .advanceEvent =>
      match chain with
      | [] => { chain := chain, action := .rejectGap }
      | head :: rest =>
          if head.isComplete then
            { chain := chain, action := .rejectGap }
          else
            let advanced := head.lastProcessedEventIndex + 1
            let head' := { head with
              lastProcessedEventIndex := advanced
              isComplete := decide (advanced = head.numEvents) }
            { chain := head' :: rest, action := .resumeEvent }
  | .incomingHeader hdr n =>
      match chain with
      | [] => { chain := [freshEntry hdr n], action := .extend }
      | head :: rest =>
          if hdr.hash = head.hash then
            { chain := chain, action := .noopDuplicate }
          else if _h : hdr.parentHash = head.hash ∧ hdr.number = head.number + 1 then
            { chain := freshEntry hdr n :: chain, action := .extend }
          else
            match findAncestor hdr.parentHash rest with
            | some (depth, ancestor :: tailRest) =>
                if hdr.number = ancestor.number + 1 then
                  { chain := freshEntry hdr n :: ancestor :: tailRest
                    action := .rollbackAndExtend (depth + 1) }
                else
                  { chain := chain, action := .rejectGap }
            | _ => { chain := chain, action := .rejectGap }

end RustWatcher
