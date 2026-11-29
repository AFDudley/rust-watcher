/-
Stratum 6 (pebble rus-ca2, RW-002) — executable Lean-vs-Rust differential
conformance harness.

`main` runs the compiled `RustWatcher.step` over >= 100 deterministic
multi-step traces (`traceCount`), each built by `traceForIndex` from a pure
arithmetic formula over its own index `t` (no RNG, no clock, no file IO —
every trace is reproducible from `t` alone). The five trace kinds
(`t % 5`) are exactly the five scenarios the pebble names: canonical
extension, mid-block crash-resume, multi-block fork reorg, header
duplicates, and header/ancestor gaps.

`main` prints one line of canonical, hand-rolled JSON to stdout (no
`serde`/`Json` library dependency exists on the Lean side — every field
this module ever encodes is a `Nat`/`Bool`/fixed literal tag, so a tiny
`String`-concatenation emitter is exactly as much JSON support as this
module needs, not a general-purpose encoder).

`crates/watcher/tests/lean_conformance_e2e.rs`'s `lean_rust_conformance_ok`
test re-implements `traceForIndex`/`runTrace` byte-for-byte in Rust against
`rust_watcher_core_model::step`, parses this module's stdout, and asserts
every one of the `traceCount` traces' every step matches — chain state and
action alike. A divergence anywhere fails that test loudly; there is no
partial-credit path.
-/
import RustWatcher.Spec.Types
import RustWatcher.Spec.Machine

namespace RustWatcher.Conformance

open RustWatcher

/-- How many traces `main` generates and the Rust side must reproduce
exactly. `>= 100` per the pebble; kept as a named constant so both sides
only need to agree it is the same number, not transcribe a magic literal. -/
def traceCount : Nat := 100

/-- A header with `number`/`timestamp` set equal (this harness never reads
`timestamp` for anything — it exists on `BlockHeader` only because the real
protocol payload carries one) and hash/parent as raw `Nat`s widened to
`UInt64`. -/
def mkHeader (hash parent number : Nat) : BlockHeader :=
  { hash := ⟨UInt64.ofNat hash⟩, parentHash := ⟨UInt64.ofNat parent⟩, number := number, timestamp := number }

/-- `l` canonically-linked headers with zero events each, hashes
`base+1 .. base+l`, genesis parent `0`. The shared base case every other
trace kind below extends or forks from. -/
def extendRequests (l base : Nat) : List WatcherRequest :=
  (List.range l).map (fun i =>
    let hash := base + i + 1
    let parent := if i = 0 then 0 else base + i
    WatcherRequest.incomingHeader (mkHeader hash parent i) 0)

/-- One genesis header carrying `e` events, followed by `e` `advanceEvent`
requests draining them one at a time — the mid-block crash-resume shape
(`Machine.step`'s `resumeEvent` action on every `advanceEvent` here). -/
def crashResumeRequests (e base : Nat) : List WatcherRequest :=
  WatcherRequest.incomingHeader (mkHeader (base + 1) 0 0) e ::
    (List.range e).map (fun _ => WatcherRequest.advanceEvent)

/-- `extendRequests l base` followed by one header whose parent is the
ancestor `d` entries back from the tip (`d` in `[1, l - 1]`, so the
ancestor is never the tip itself — that would be a duplicate, not a fork).
Exercises `Machine.step`'s `rollbackAndExtend` branch. -/
def forkRequests (l d base : Nat) : List WatcherRequest :=
  let ancestorIndex := l - 1 - d
  let forkHash := base + l + 1
  let forkParent := base + ancestorIndex + 1
  let forkNumber := ancestorIndex + 1
  extendRequests l base ++ [WatcherRequest.incomingHeader (mkHeader forkHash forkParent forkNumber) 0]

/-- A two-block chain followed by a byte-identical resubmission of the tip
header — `Machine.step`'s `noopDuplicate` branch. -/
def duplicateRequests (base : Nat) : List WatcherRequest :=
  extendRequests 2 base ++ [WatcherRequest.incomingHeader (mkHeader (base + 2) (base + 1) 1) 0]

/-- `l2` canonically-linked headers followed by one header whose claimed
parent never appears in the recorded chain (`base + 9999`, well outside the
`base+1 .. base+l2` range every other header in this trace uses) —
`Machine.step`'s `rejectGap` branch. -/
def gapRequests (l2 base : Nat) : List WatcherRequest :=
  extendRequests l2 base ++ [WatcherRequest.incomingHeader (mkHeader (base + 10000) (base + 9999) l2) 0]

/-- The deterministic per-trace parameters and request list for index `t`.
Every parameter is a pure function of `t`: no two calls with the same `t`
can disagree, in either language. -/
def traceForIndex (t : Nat) : List WatcherRequest :=
  let kind := t % 5
  let l := 3 + (t % 5)
  let base := (t + 1) * 1000
  match kind with
  | 0 => extendRequests l base
  | 1 => crashResumeRequests (2 + (t % 3)) base
  | 2 => forkRequests l (1 + (t % (l - 1))) base
  | 3 => duplicateRequests base
  | _ => gapRequests (1 + (t % 4)) base

/-- Threads `Machine.step` across `reqs` left-to-right, starting from an
empty chain, recording every intermediate `StepResult` in request order
(not just the final one) — the "multi-step trace" the pebble asks for. -/
def runTrace (reqs : List WatcherRequest) : List StepResult :=
  (reqs.foldl (fun acc req =>
      let chain := match acc with
        | [] => []
        | r :: _ => r.chain
      step chain req :: acc) []).reverse

def jsonBool (b : Bool) : String := if b then "true" else "false"

def jsonOptNat : Option Nat → String
  | none => "null"
  | some n => toString n

/-- Mirrors `rust_watcher_core_model::action_label` exactly (same five
tags) so the Rust side's comparison struct can share one tag vocabulary
between what it reads from this module's stdout and what it computes
itself. -/
def actionTag : WatcherAction → String
  | .extend => "extend"
  | .resumeEvent => "resume_event"
  | .rollbackAndExtend _ => "rollback_and_extend"
  | .noopDuplicate => "noop_duplicate"
  | .rejectGap => "reject_gap"

def actionDepth : WatcherAction → Option Nat
  | .rollbackAndExtend d => some d
  | _ => none

def jsonChainEntry (bp : BlockProgress) : String :=
  "{\"hash\":" ++ toString bp.hash.val.toNat ++
  ",\"parent_hash\":" ++ toString bp.parentHash.val.toNat ++
  ",\"number\":" ++ toString bp.number ++
  ",\"num_events\":" ++ toString bp.numEvents ++
  ",\"last_processed_event_index\":" ++ toString bp.lastProcessedEventIndex ++
  ",\"is_complete\":" ++ jsonBool bp.isComplete ++
  ",\"is_pruned\":" ++ jsonBool bp.isPruned ++ "}"

def jsonChain (chain : List BlockProgress) : String :=
  "[" ++ String.intercalate "," (chain.map jsonChainEntry) ++ "]"

def jsonStep (r : StepResult) : String :=
  "{\"action\":{\"tag\":\"" ++ actionTag r.action ++ "\",\"depth\":" ++ jsonOptNat (actionDepth r.action) ++ "}," ++
  "\"chain\":" ++ jsonChain r.chain ++ "}"

def jsonTrace (id : Nat) (steps : List StepResult) : String :=
  "{\"id\":" ++ toString id ++ ",\"steps\":[" ++ String.intercalate "," (steps.map jsonStep) ++ "]}"

def allTraces : List (Nat × List StepResult) :=
  (List.range traceCount).map (fun t => (t, runTrace (traceForIndex t)))

def jsonOutput : String :=
  "{\"traces\":[" ++ String.intercalate "," (allTraces.map (fun p => jsonTrace p.1 p.2)) ++ "]}"

end RustWatcher.Conformance

/-- Lake's generated executable entry point only recognizes a top-level
`main` declaration (not a namespaced one) in the root module, so this is
deliberately outside `namespace RustWatcher.Conformance` above. -/
def main : IO Unit := IO.println RustWatcher.Conformance.jsonOutput
