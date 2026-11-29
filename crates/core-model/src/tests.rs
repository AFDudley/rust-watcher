//! Rust-side tests for `step` (Stratum 6/7/8, docs/process.md): unit tests
//! for each `WatcherAction` the `reorg-cursor` can report, a computed
//! minimal transition tour asserting all five are reached, and a
//! deterministic (hand-rolled PRNG, no external `proptest` dependency —
//! "zero new crates.io deps") property test re-checking the same
//! `machineInvariant` `lean/RustWatcher/Spec/Invariant.lean` proves `step`
//! preserves, across many generated request sequences.

use alloc::vec;
use alloc::vec::Vec;

use super::{
    action_label, cursor_of, fresh_entry, step, BlockHash, BlockHeader, BlockProgress, CursorState,
    WatcherAction, WatcherRequest,
};

fn hash(v: u64) -> BlockHash {
    BlockHash { val: v }
}

fn genesis_header() -> BlockHeader {
    BlockHeader {
        hash: hash(1),
        parent_hash: hash(0),
        number: 0,
        timestamp: 0,
    }
}

fn progress_sane(bp: &BlockProgress) -> bool {
    bp.last_processed_event_index <= bp.num_events
        && (bp.is_complete == (bp.last_processed_event_index == bp.num_events))
}

fn chain_linked(chain: &[BlockProgress]) -> bool {
    chain
        .windows(2)
        .all(|w| w[0].number > w[1].number && w[0].parent_hash == w[1].hash)
}

/// Rust mirror of `RustWatcher.machineInvariant` (Invariant.lean), used only
/// by these tests to re-check what the Lean proof already establishes for
/// `Machine.step`.
fn machine_invariant(chain: &[BlockProgress]) -> bool {
    chain_linked(chain) && chain.iter().all(progress_sane)
}

#[test]
fn extend_from_empty_reports_extend_and_a_sane_single_entry_chain() {
    let result = step(&[], &WatcherRequest::IncomingHeader {
        header: genesis_header(),
        num_events: 3,
    });
    assert_eq!(result.action, WatcherAction::Extend);
    assert_eq!(result.chain.len(), 1);
    assert!(!result.chain[0].is_complete);
    assert!(machine_invariant(&result.chain));
    assert!(matches!(cursor_of(&result.chain), CursorState::MidBlock { .. }));
}

#[test]
fn mid_block_crash_resume_advances_exactly_once_per_call_with_no_duplicate_or_skipped_event() {
    let mut chain = vec![fresh_entry(&genesis_header(), 3)];
    assert_eq!(chain[0].last_processed_event_index, 0);

    for expected_index in 1..=3u64 {
        // Each call models a fresh process picking the persisted chain back
        // up after a crash: `step` only ever sees `chain`, never in-memory
        // state from the previous call.
        let result = step(&chain, &WatcherRequest::AdvanceEvent);
        assert_eq!(result.action, WatcherAction::ResumeEvent);
        assert_eq!(result.chain[0].last_processed_event_index, expected_index);
        assert_eq!(result.chain[0].is_complete, expected_index == 3);
        chain = result.chain;
    }
    assert!(chain[0].is_complete);

    // A fourth resume after completion is a gap, not a duplicate advance:
    // the event index must never move past `num_events`.
    let result = step(&chain, &WatcherRequest::AdvanceEvent);
    assert_eq!(result.action, WatcherAction::RejectGap);
    assert_eq!(result.chain[0].last_processed_event_index, 3);
}

#[test]
fn duplicate_header_is_idempotent_noop() {
    let chain = vec![fresh_entry(&genesis_header(), 0)];
    let result = step(&chain, &WatcherRequest::IncomingHeader {
        header: genesis_header(),
        num_events: 0,
    });
    assert_eq!(result.action, WatcherAction::NoopDuplicate);
    assert_eq!(result.chain, chain);
}

#[test]
fn multi_block_fork_reorg_rolls_back_to_common_ancestor_and_extends() {
    let genesis = fresh_entry(&genesis_header(), 0);
    let b = fresh_entry(
        &BlockHeader { hash: hash(2), parent_hash: hash(1), number: 1, timestamp: 0 },
        0,
    );
    let c = fresh_entry(
        &BlockHeader { hash: hash(3), parent_hash: hash(2), number: 2, timestamp: 0 },
        0,
    );
    let chain = vec![c, b, genesis.clone()];
    assert!(machine_invariant(&chain));

    // A competing block 1 that forks off genesis: both `b` and `c` are
    // orphaned (depth 2).
    let fork_header = BlockHeader { hash: hash(9), parent_hash: hash(1), number: 1, timestamp: 0 };
    let result = step(&chain, &WatcherRequest::IncomingHeader { header: fork_header, num_events: 0 });
    assert_eq!(result.action, WatcherAction::RollbackAndExtend { depth: 2 });
    assert_eq!(result.chain.len(), 2);
    assert_eq!(result.chain[0].hash, hash(9));
    assert_eq!(result.chain[1], genesis);
    assert!(machine_invariant(&result.chain));
}

#[test]
fn unrelated_header_is_rejected_as_a_gap() {
    let chain = vec![fresh_entry(&genesis_header(), 0)];
    let stray = BlockHeader { hash: hash(99), parent_hash: hash(50), number: 7, timestamp: 0 };
    let result = step(&chain, &WatcherRequest::IncomingHeader { header: stray, num_events: 0 });
    assert_eq!(result.action, WatcherAction::RejectGap);
    assert_eq!(result.chain, chain);
}

/// Stratum 7 — computed minimal transition tour: a fixed scripted sequence
/// of requests against which every `WatcherAction` variant `action_label`
/// classifies is observed at least once.
#[test]
fn transition_tour_covers_every_watcher_action() {
    let mut chain: Vec<BlockProgress> = Vec::new();
    let mut seen: Vec<&'static str> = Vec::new();
    let mut record = |chain: &mut Vec<BlockProgress>, req: WatcherRequest| {
        let result = step(chain, &req);
        let label = action_label(&result.action);
        if !seen.contains(&label) {
            seen.push(label);
        }
        *chain = result.chain;
    };

    let block2_header = BlockHeader { hash: hash(2), parent_hash: hash(1), number: 1, timestamp: 0 };

    record(&mut chain, WatcherRequest::IncomingHeader { header: genesis_header(), num_events: 2 }); // extend
    record(&mut chain, WatcherRequest::AdvanceEvent); // resume_event
    record(&mut chain, WatcherRequest::IncomingHeader { header: block2_header.clone(), num_events: 0 }); // extend (again)
    record(&mut chain, WatcherRequest::IncomingHeader { header: block2_header, num_events: 0 }); // noop_duplicate
    record(
        &mut chain,
        WatcherRequest::IncomingHeader {
            header: BlockHeader { hash: hash(77), parent_hash: hash(1234), number: 50, timestamp: 0 },
            num_events: 0,
        },
    ); // reject_gap
    record(
        &mut chain,
        WatcherRequest::IncomingHeader {
            header: BlockHeader { hash: hash(9), parent_hash: hash(1), number: 1, timestamp: 0 },
            num_events: 0,
        },
    ); // rollback_and_extend: forks off genesis, orphaning block2

    let mut expected = vec![
        "extend",
        "resume_event",
        "noop_duplicate",
        "reject_gap",
        "rollback_and_extend",
    ];
    expected.sort_unstable();
    seen.sort_unstable();
    assert_eq!(seen, expected);
}

/// `xorshift64*`: a tiny, fully deterministic, allocation-free PRNG. Used
/// only to generate request sequences for the property test below — never
/// a source of nondeterminism in `step` itself.
struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn next_below(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound
    }
}

/// Stratum 8.2 — generator-validity property: for many deterministic
/// pseudo-random request sequences, re-derive `machineInvariant` after
/// every single `step` call, the same property
/// `RustWatcher.step_preserves_invariant` proves in Lean for `Machine.step`.
/// The generator is biased to sometimes extend, sometimes duplicate,
/// sometimes fork, and sometimes advance mid-block, so it actually
/// exercises every branch rather than only ever rejecting as a gap.
#[test]
fn property_step_preserves_machine_invariant_over_random_sequences() {
    for seed in 1u64..=20 {
        let mut rng = XorShift64(seed ^ 0x9E37_79B9_7F4A_7C15);
        let mut chain: Vec<BlockProgress> = Vec::new();
        assert!(machine_invariant(&chain));

        for _ in 0..200 {
            let req = match rng.next_below(4) {
                0 => WatcherRequest::AdvanceEvent,
                1 => {
                    // A plausible canonical extension of the current tip.
                    let (parent_hash, number) = chain
                        .first()
                        .map_or((hash(0), 0), |h| (h.hash.clone(), h.number + 1));
                    WatcherRequest::IncomingHeader {
                        header: BlockHeader {
                            hash: hash(1000 + rng.next_below(1000)),
                            parent_hash,
                            number,
                            timestamp: 0,
                        },
                        num_events: rng.next_below(3),
                    }
                }
                2 => {
                    // An exact duplicate of the current tip, when one exists.
                    match chain.first() {
                        Some(head) => WatcherRequest::IncomingHeader {
                            header: BlockHeader {
                                hash: head.hash.clone(),
                                parent_hash: head.parent_hash.clone(),
                                number: head.number,
                                timestamp: 0,
                            },
                            num_events: head.num_events,
                        },
                        None => WatcherRequest::AdvanceEvent,
                    }
                }
                _ => {
                    // A header forking off some earlier recorded ancestor,
                    // or a pure gap when the chain is too short.
                    let idx = chain
                        .len()
                        .checked_sub(1)
                        .map(|max| usize::try_from(rng.next_below(max as u64 + 1)).unwrap_or(0));
                    match idx.and_then(|i| chain.get(i)) {
                        Some(ancestor) => WatcherRequest::IncomingHeader {
                            header: BlockHeader {
                                hash: hash(2000 + rng.next_below(1000)),
                                parent_hash: ancestor.hash.clone(),
                                number: ancestor.number + 1,
                                timestamp: 0,
                            },
                            num_events: 0,
                        },
                        None => WatcherRequest::IncomingHeader {
                            header: BlockHeader {
                                hash: hash(3000 + rng.next_below(1000)),
                                parent_hash: hash(9999),
                                number: 9999,
                                timestamp: 0,
                            },
                            num_events: 0,
                        },
                    }
                }
            };

            let result = step(&chain, &req);
            assert!(
                machine_invariant(&result.chain),
                "machineInvariant broke for seed {seed} on chain {chain:?} with req {req:?}"
            );
            chain = result.chain;
        }
    }
}
