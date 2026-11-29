//! Pure core of the `reorg-cursor` / `block-progress` watcher state machine
//! (glossary.md). `#![no_std]` + `alloc`, `#![forbid(unsafe_code)]`, zero
//! ambient clock/RNG/IO (docs/process.md Layer 2) — every function here is
//! `(State, Event) -> (State', Action)` and nothing else.
//!
//! The data types ([`BlockHash`], [`BlockHeader`], [`BlockProgress`],
//! [`CursorState`], [`WatcherRequest`], [`WatcherAction`], [`StepResult`])
//! are emitted from `lean/RustWatcher/Spec/Types.lean` by
//! `scripts/emit_rust.py` into [`generated`] — never hand-edit that module.
//! [`step`] is hand-authored Rust mirroring `lean/RustWatcher/Spec/Machine.lean`'s
//! `step`, proven total and invariant-preserving there; this crate's tests
//! are the evidence that this Rust copy matches that proof's model.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;

pub mod generated;

pub use generated::{
    BlockHash, BlockHeader, BlockProgress, CursorState, StepResult, WatcherAction, WatcherRequest,
};

/// The chain-tip view for a canonical chain (`generated::CursorState`,
/// mirrors `Machine.cursorOf`): `Empty` for `[]`, otherwise derived from the
/// tip's own progress bookkeeping.
#[must_use]
pub fn cursor_of(chain: &[BlockProgress]) -> CursorState {
    match chain.first() {
        None => CursorState::Empty,
        Some(head) if head.is_complete => CursorState::Synced { head: head.clone() },
        Some(head) => CursorState::MidBlock {
            head: head.clone(),
            next_event_index: head.last_processed_event_index,
        },
    }
}

/// Mirrors `Machine.findAncestor`: the first entry (searching newest-first)
/// whose `hash` is `target`, and how many newer entries precede it.
fn find_ancestor(target: &BlockHash, chain: &[BlockProgress]) -> Option<(u64, usize)> {
    chain.iter().position(|bp| bp.hash == *target).map(|idx| {
        #[allow(clippy::cast_possible_truncation)]
        let depth = idx as u64;
        (depth, idx)
    })
}

/// Mirrors `Machine.freshEntry`.
fn fresh_entry(hdr: &BlockHeader, num_events: u64) -> BlockProgress {
    BlockProgress {
        hash: hdr.hash.clone(),
        parent_hash: hdr.parent_hash.clone(),
        number: hdr.number,
        num_events,
        last_processed_event_index: 0,
        is_complete: num_events == 0,
        is_pruned: false,
    }
}

/// Classifies a [`WatcherAction`] by an exhaustive match with no wildcard
/// arm. This is the Stratum 5 totality tripwire
/// (`scripts/gate.sh`'s mutation gate): adding a sixth `WatcherAction`
/// variant to `generated.rs` without extending this match makes this
/// function fail to compile with "non-exhaustive patterns", which is
/// exactly what that gate injects and asserts.
#[must_use]
pub fn action_label(action: &WatcherAction) -> &'static str {
    match action {
        WatcherAction::Extend => "extend",
        WatcherAction::ResumeEvent => "resume_event",
        WatcherAction::RollbackAndExtend { .. } => "rollback_and_extend",
        WatcherAction::NoopDuplicate => "noop_duplicate",
        WatcherAction::RejectGap => "reject_gap",
    }
}

/// The `reorg-cursor`'s total step function (mirrors
/// `lean/RustWatcher/Spec/Machine.lean`'s `step`, proven there to preserve
/// `machineInvariant`): given the canonical chain recorded so far (newest
/// first) and a request, it always returns a [`StepResult`] — goal g0, "if a
/// reorg-cursor validates a block-progress then the reorg-cursor reports a
/// result".
#[must_use]
pub fn step(chain: &[BlockProgress], req: &WatcherRequest) -> StepResult {
    match req {
        WatcherRequest::AdvanceEvent => step_advance_event(chain),
        WatcherRequest::IncomingHeader { header, num_events } => {
            step_incoming_header(chain, header, *num_events)
        }
    }
}

fn step_advance_event(chain: &[BlockProgress]) -> StepResult {
    let Some((head, rest)) = chain.split_first() else {
        return StepResult {
            chain: chain.to_vec(),
            action: WatcherAction::RejectGap,
        };
    };
    if head.is_complete {
        return StepResult {
            chain: chain.to_vec(),
            action: WatcherAction::RejectGap,
        };
    }
    let advanced = head.last_processed_event_index + 1;
    let mut head = head.clone();
    head.last_processed_event_index = advanced;
    head.is_complete = advanced == head.num_events;
    let mut new_chain = Vec::with_capacity(chain.len());
    new_chain.push(head);
    new_chain.extend_from_slice(rest);
    StepResult {
        chain: new_chain,
        action: WatcherAction::ResumeEvent,
    }
}

fn step_incoming_header(chain: &[BlockProgress], hdr: &BlockHeader, n: u64) -> StepResult {
    let Some((head, rest)) = chain.split_first() else {
        return StepResult {
            chain: alloc::vec![fresh_entry(hdr, n)],
            action: WatcherAction::Extend,
        };
    };
    if hdr.hash == head.hash {
        return StepResult {
            chain: chain.to_vec(),
            action: WatcherAction::NoopDuplicate,
        };
    }
    if hdr.parent_hash == head.hash && hdr.number == head.number + 1 {
        let mut new_chain = Vec::with_capacity(chain.len() + 1);
        new_chain.push(fresh_entry(hdr, n));
        new_chain.extend_from_slice(chain);
        return StepResult {
            chain: new_chain,
            action: WatcherAction::Extend,
        };
    }
    match find_ancestor(&hdr.parent_hash, rest) {
        Some((depth_in_rest, idx_in_rest)) => {
            let ancestor = &rest[idx_in_rest];
            if hdr.number == ancestor.number + 1 {
                let suffix = &rest[idx_in_rest..];
                let mut new_chain = Vec::with_capacity(suffix.len() + 1);
                new_chain.push(fresh_entry(hdr, n));
                new_chain.extend_from_slice(suffix);
                StepResult {
                    chain: new_chain,
                    action: WatcherAction::RollbackAndExtend {
                        depth: depth_in_rest + 1,
                    },
                }
            } else {
                StepResult {
                    chain: chain.to_vec(),
                    action: WatcherAction::RejectGap,
                }
            }
        }
        None => StepResult {
            chain: chain.to_vec(),
            action: WatcherAction::RejectGap,
        },
    }
}

#[cfg(test)]
mod tests;
