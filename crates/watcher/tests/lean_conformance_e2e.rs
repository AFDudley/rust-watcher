//! RW-002 executable Lean-vs-Rust differential conformance oracle (pebble
//! rus-ca2). `lean_rust_conformance_ok` builds and runs
//! `lean/RustWatcher/Conformance.lean`'s `lake_exe conformance` (which
//! threads the real, compiled `RustWatcher.Spec.Machine.step` over its 100
//! deterministic traces and prints one canonical JSON line), independently
//! re-derives the exact same 100 traces in this file via the SAME
//! arithmetic `trace_for_index`/`run_trace` formula, runs them through the
//! real `rust_watcher_core_model::step`, and asserts every trace's every
//! step — chain state and action alike — is identical between the two.
//!
//! This is the only test in this crate that shells out to `lake`: it is
//! what makes the conformance check *executable* (RW-002) rather than a
//! claim resting on the two implementations having been hand-transcribed
//! from the same description. A real divergence anywhere fails this test
//! loudly, with the trace id and step index that disagreed.
//!
//! Also exercised by `scripts/gate.sh --verify-cli-conformance`, which runs
//! this exact test by name to populate its `lean_rust_conformance_ok` flag
//! (mirroring `run_watcher_test`/`run_adapter_test`'s pattern).

use std::path::PathBuf;
use std::process::Command;

use serde::Deserialize;

use rust_watcher::{action_label, step, BlockHash, BlockHeader, BlockProgress, StepResult, WatcherAction, WatcherRequest};

/// How many traces both sides generate — must equal
/// `RustWatcher.Conformance.traceCount`.
const TRACE_COUNT: u64 = 100;

// --- the shared comparison shape: both "what Lean printed" (via Deserialize)
// and "what this file independently computed" (via the `*_to_dto` functions
// below) end up as these same three structs, so comparing them is a plain
// derived `PartialEq`, not a hand-rolled field-by-field diff. ---

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct ActionDto {
    tag: String,
    depth: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct ChainEntryDto {
    hash: u64,
    parent_hash: u64,
    number: u64,
    num_events: u64,
    last_processed_event_index: u64,
    is_complete: bool,
    is_pruned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct StepDto {
    action: ActionDto,
    chain: Vec<ChainEntryDto>,
}

#[derive(Debug, Clone, Deserialize)]
struct TraceDto {
    id: u64,
    steps: Vec<StepDto>,
}

#[derive(Debug, Clone, Deserialize)]
struct LeanOutput {
    traces: Vec<TraceDto>,
}

fn action_to_dto(action: &WatcherAction) -> ActionDto {
    let depth = match action {
        WatcherAction::RollbackAndExtend { depth } => Some(*depth),
        _ => None,
    };
    ActionDto { tag: action_label(action).to_string(), depth }
}

fn chain_entry_to_dto(bp: &BlockProgress) -> ChainEntryDto {
    ChainEntryDto {
        hash: bp.hash.val,
        parent_hash: bp.parent_hash.val,
        number: bp.number,
        num_events: bp.num_events,
        last_processed_event_index: bp.last_processed_event_index,
        is_complete: bp.is_complete,
        is_pruned: bp.is_pruned,
    }
}

fn step_result_to_dto(r: &StepResult) -> StepDto {
    StepDto { action: action_to_dto(&r.action), chain: r.chain.iter().map(chain_entry_to_dto).collect() }
}

// --- trace generation: byte-for-byte the same arithmetic as
// `lean/RustWatcher/Conformance.lean`'s `traceForIndex`/`extendRequests`/
// `crashResumeRequests`/`forkRequests`/`duplicateRequests`/`gapRequests`.
// A change to either side without the other is exactly the divergence this
// test exists to catch. ---

fn mk_header(hash: u64, parent: u64, number: u64) -> BlockHeader {
    BlockHeader { hash: BlockHash { val: hash }, parent_hash: BlockHash { val: parent }, number, timestamp: number }
}

fn extend_requests(l: u64, base: u64) -> Vec<WatcherRequest> {
    (0..l)
        .map(|i| {
            let hash = base + i + 1;
            let parent = if i == 0 { 0 } else { base + i };
            WatcherRequest::IncomingHeader { header: mk_header(hash, parent, i), num_events: 0 }
        })
        .collect()
}

fn crash_resume_requests(e: u64, base: u64) -> Vec<WatcherRequest> {
    let mut reqs = vec![WatcherRequest::IncomingHeader { header: mk_header(base + 1, 0, 0), num_events: e }];
    reqs.extend((0..e).map(|_| WatcherRequest::AdvanceEvent));
    reqs
}

fn fork_requests(l: u64, d: u64, base: u64) -> Vec<WatcherRequest> {
    let ancestor_index = l - 1 - d;
    let fork_hash = base + l + 1;
    let fork_parent = base + ancestor_index + 1;
    let fork_number = ancestor_index + 1;
    let mut reqs = extend_requests(l, base);
    reqs.push(WatcherRequest::IncomingHeader { header: mk_header(fork_hash, fork_parent, fork_number), num_events: 0 });
    reqs
}

fn duplicate_requests(base: u64) -> Vec<WatcherRequest> {
    let mut reqs = extend_requests(2, base);
    reqs.push(WatcherRequest::IncomingHeader { header: mk_header(base + 2, base + 1, 1), num_events: 0 });
    reqs
}

fn gap_requests(l2: u64, base: u64) -> Vec<WatcherRequest> {
    let mut reqs = extend_requests(l2, base);
    reqs.push(WatcherRequest::IncomingHeader { header: mk_header(base + 10000, base + 9999, l2), num_events: 0 });
    reqs
}

fn trace_for_index(t: u64) -> Vec<WatcherRequest> {
    let kind = t % 5;
    let l = 3 + (t % 5);
    let base = (t + 1) * 1000;
    match kind {
        0 => extend_requests(l, base),
        1 => crash_resume_requests(2 + (t % 3), base),
        2 => fork_requests(l, 1 + (t % (l - 1)), base),
        3 => duplicate_requests(base),
        _ => gap_requests(1 + (t % 4), base),
    }
}

fn run_trace(reqs: &[WatcherRequest]) -> Vec<StepResult> {
    let mut chain: Vec<BlockProgress> = Vec::new();
    let mut out = Vec::with_capacity(reqs.len());
    for req in reqs {
        let result = step(&chain, req);
        chain = result.chain.clone();
        out.push(result);
    }
    out
}

fn repo_root() -> Result<PathBuf, Box<dyn std::error::Error>> {
    // crates/watcher -> crates -> <repo root>
    Ok(PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().ok_or("crates/watcher has a parent")?.parent().ok_or("crates has a parent")?.to_path_buf())
}

/// Builds (if needed) and runs `lean/RustWatcher/Conformance.lean`'s
/// `lake_exe conformance`, returning its parsed stdout. Runs the compiled
/// binary directly (not `lake exe conformance`) so a warm build's log
/// output never has a chance to land ahead of the JSON on stdout.
fn run_lean_conformance() -> Result<LeanOutput, Box<dyn std::error::Error>> {
    let lean_dir = repo_root()?.join("lean");

    let build = Command::new("lake").args(["build", "conformance"]).current_dir(&lean_dir).output()?;
    if !build.status.success() {
        return Err(format!(
            "lake build conformance failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        )
        .into());
    }

    let binary = lean_dir.join(".lake/build/bin/conformance");
    if !binary.is_file() {
        return Err(format!("expected lake to produce an executable at {}", binary.display()).into());
    }

    let run = Command::new(&binary).output()?;
    if !run.status.success() {
        return Err(format!(
            "conformance executable exited non-zero:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        )
        .into());
    }

    serde_json::from_slice(&run.stdout).map_err(|e| {
        format!("conformance executable's stdout was not the expected JSON shape: {e}\nstdout was: {}", String::from_utf8_lossy(&run.stdout)).into()
    })
}

#[test]
fn lean_rust_conformance_ok() -> Result<(), Box<dyn std::error::Error>> {
    let lean_output = run_lean_conformance()?;
    assert_eq!(lean_output.traces.len(), TRACE_COUNT as usize, "lean conformance executable printed the wrong number of traces");

    for t in 0..TRACE_COUNT {
        let lean_trace = &lean_output.traces[t as usize];
        assert_eq!(lean_trace.id, t, "lean trace at position {t} carries id {}, not {t}", lean_trace.id);

        let rust_steps: Vec<StepDto> = run_trace(&trace_for_index(t)).iter().map(step_result_to_dto).collect();

        assert_eq!(
            lean_trace.steps.len(),
            rust_steps.len(),
            "trace {t}: lean produced {} steps, rust produced {}",
            lean_trace.steps.len(),
            rust_steps.len()
        );

        for (i, (lean_step, rust_step)) in lean_trace.steps.iter().zip(rust_steps.iter()).enumerate() {
            assert_eq!(lean_step, rust_step, "trace {t} step {i}: lean and rust `step` diverged (lean={lean_step:?}, rust={rust_step:?})");
        }
    }
    Ok(())
}
