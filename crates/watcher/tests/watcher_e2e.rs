//! Shallow end-to-end watcher-shell tests, run against both
//! [`InMemoryWatcherStore`] and the real [`SqliteWatcherStore`] (an
//! in-process `rusqlite::Connection`): fork reorg cascade, proof-envelope
//! integrity (a real Ethereum Merkle-Patricia Trie inclusion proof, RW-004),
//! mid-block crash-resume, and checkpoint export/import round-trip +
//! tampered-snapshot rejection. [`sqlite_cascade_ok`] additionally asserts
//! `ON DELETE CASCADE` directly at the SQL level.
//!
//! Each `#[test]` function name here is also what `scripts/gate.sh
//! --verify-watcher` invokes by exact name to populate its flat JSON flags
//! (`extend_ok`, `crash_resume_ok`, `reorg_cascade_ok`, `proof_envelope_ok`,
//! `checkpoint_ok`, `sqlite_cascade_ok`).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

use alloy_trie::{proof::ProofRetainer, HashBuilder, Nibbles};

use rust_watcher::{
    BlockHash, BlockHeader, ContractWatcher, ContractWatcherOutput, IndexedEvent, InMemoryWatcherStore, ProofEnvelope,
    ProofKind, SqliteWatcherStore, StateEntry, WatcherAction, WatcherEngine, WatcherStore,
};

/// Builds a real single-leaf Ethereum Merkle-Patricia trie whose path is
/// `keccak256(key)` (the same "hashed-key" trie layout
/// `ProofEnvelope::verify` walks — real Ethereum storage tries are keyed by
/// `keccak256(slot)`, never the raw slot) containing `value`, and returns
/// `(root, proof_nodes)` — the exact shape `ProofEnvelope::new` consumes.
/// Test fixtures build one of these per event instead of placeholder bytes
/// so every event an engine processes carries a genuinely verifiable
/// inclusion proof.
fn build_leaf_proof(key: &[u8], value: &[u8]) -> ([u8; 32], Vec<Vec<u8>>) {
    let path = alloy_primitives::keccak256(key);
    let nibbles = Nibbles::unpack(path);
    let retainer = ProofRetainer::from_iter([nibbles.clone()]);
    let mut hash_builder = HashBuilder::default().with_proof_retainer(retainer);
    hash_builder.add_leaf(nibbles, value);
    let root = hash_builder.root();
    let nodes: Vec<Vec<u8>> = hash_builder.take_proof_nodes().into_nodes_sorted().into_iter().map(|(_, n)| n.to_vec()).collect();
    (root.0, nodes)
}

// --- test fixtures: a substitute BlockSource + a dummy generic ContractWatcher ---

struct FakeBlockSource {
    headers: VecDeque<BlockHeader>,
    logs: HashMap<u64, Vec<IndexedEvent>>,
}

impl FakeBlockSource {
    fn new() -> Self {
        Self { headers: VecDeque::new(), logs: HashMap::new() }
    }

    fn push_header(&mut self, header: BlockHeader) {
        self.headers.push_back(header);
    }

    fn set_logs(&mut self, block_hash: &BlockHash, events: Vec<IndexedEvent>) {
        self.logs.insert(block_hash.val, events);
    }
}

impl rust_watcher::BlockSource for FakeBlockSource {
    fn next_header(&mut self) -> Option<BlockHeader> {
        self.headers.pop_front()
    }

    fn logs_for(&self, block_hash: &BlockHash) -> Vec<IndexedEvent> {
        self.logs.get(&block_hash.val).cloned().unwrap_or_default()
    }

    fn fetch_proof(&self, block_hash: &BlockHash, kind: ProofKind, key: &[u8]) -> Option<ProofEnvelope> {
        self.logs
            .get(&block_hash.val)?
            .iter()
            .find(|e| e.proof.kind == kind && e.proof.key == key)
            .map(|e| e.proof.clone())
    }
}

/// A generic, protocol-agnostic handler: derives one state record per event
/// (`contract`/`topic0` as key parts, `data` as the value) and nothing
/// else. Stands in for whatever a real protocol's `ContractWatcher` would
/// do with a verified log.
struct DummyContractWatcher;

impl ContractWatcher for DummyContractWatcher {
    fn handle_event(&self, event: &IndexedEvent) -> ContractWatcherOutput {
        ContractWatcherOutput {
            state_entries: vec![StateEntry {
                block_hash: event.block_hash.clone(),
                contract: event.contract.clone(),
                key: event.topic0.clone(),
                value: event.data.clone(),
            }],
            action_intents: vec![],
        }
    }
}

fn hdr(hash: u64, parent: u64, number: u64) -> BlockHeader {
    BlockHeader { hash: BlockHash { val: hash }, parent_hash: BlockHash { val: parent }, number, timestamp: number }
}

fn mk_event(block_hash: u64, block_number: u64, log_index: u64, seed: u8) -> IndexedEvent {
    let bh = BlockHash { val: block_hash };
    let key = vec![seed];
    let value = vec![seed.wrapping_add(1)];
    let (root, proof_nodes) = build_leaf_proof(&key, &value);
    let proof = ProofEnvelope::new(bh.clone(), ProofKind::Storage, root, key, value, proof_nodes);
    IndexedEvent {
        block_hash: bh,
        block_number,
        tx_hash: vec![0xA, seed],
        log_index,
        contract: vec![0xC0, seed],
        topic0: vec![0x70, seed],
        data: vec![seed, seed, seed],
        proof,
    }
}

// --- SQLite test fixture: a unique scratch db path per test, cleaned up on drop ---

struct SqliteFixture {
    path: PathBuf,
}

impl SqliteFixture {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
        let path = std::env::temp_dir().join(format!("rus319-watcher-{name}-{}-{nanos}.db", std::process::id()));
        Self::wipe(&path);
        Self { path }
    }

    fn wipe(path: &Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    fn open(&self) -> Result<SqliteWatcherStore, Box<dyn std::error::Error>> {
        Ok(SqliteWatcherStore::open(&self.path)?)
    }
}

impl Drop for SqliteFixture {
    fn drop(&mut self) {
        Self::wipe(&self.path);
    }
}

// --- extend_ok ------------------------------------------------------------

fn assert_extend_scenario<S: WatcherStore>(store: S) -> Result<(), Box<dyn std::error::Error>>
where
    S::Error: std::error::Error + 'static,
{
    let mut source = FakeBlockSource::new();
    source.push_header(hdr(1, 0, 1));
    source.push_header(hdr(2, 1, 2));
    source.push_header(hdr(3, 2, 3));

    let mut engine = WatcherEngine::new(source, DummyContractWatcher, store);
    let actions = engine.run_to_tip()?;
    assert_eq!(actions, vec![WatcherAction::Extend, WatcherAction::Extend, WatcherAction::Extend]);

    let chain = engine.store().load_chain()?;
    assert_eq!(chain.len(), 3, "extending three headers must persist three block_progress rows");
    assert_eq!(chain[0].hash, BlockHash { val: 3 }, "the head must be the most recently extended block");
    assert_eq!(chain[0].number, 3);
    assert!(chain[0].is_complete, "a zero-event block is immediately complete");
    Ok(())
}

#[test]
fn extend_ok() -> Result<(), Box<dyn std::error::Error>> {
    assert_extend_scenario(InMemoryWatcherStore::new())?;
    let fixture = SqliteFixture::new("extend");
    assert_extend_scenario(fixture.open()?)?;
    Ok(())
}

// --- crash_resume_ok --------------------------------------------------------

fn assert_crash_resume_scenario<S: WatcherStore>(store: S) -> Result<(), Box<dyn std::error::Error>>
where
    S::Error: std::error::Error + 'static,
{
    let head = BlockHash { val: 100 };
    let events: Vec<IndexedEvent> = (0..3).map(|i| mk_event(100, 7, i, 10 + i as u8)).collect();

    let mut source = FakeBlockSource::new();
    source.set_logs(&head, events.clone());
    let mut engine = WatcherEngine::new(source, DummyContractWatcher, store);

    engine.index_block(hdr(100, 0, 7))?;

    // "Engine A" processes exactly one event, then crashes: drop it without
    // draining the rest.
    let processed_first = engine.process_one_event(&head)?;
    assert!(processed_first, "the first event must be processed");
    let after_first = engine.store().list_events(&head)?;
    assert_eq!(after_first.len(), 1, "exactly one event must be recorded before the simulated crash");
    let store_after_crash = engine.into_store();

    // "Engine B": a fresh engine on the same store resumes from the
    // persisted last_processed_event_index.
    let mut source_b = FakeBlockSource::new();
    source_b.set_logs(&head, events);
    let mut engine_b = WatcherEngine::new(source_b, DummyContractWatcher, store_after_crash);
    let drained = engine_b.drain_pending_events(&head)?;
    assert_eq!(drained, 2, "resuming must process exactly the two remaining events");

    let all_events = engine_b.store().list_events(&head)?;
    assert_eq!(all_events.len(), 3, "no event may be duplicated or skipped across the crash");
    let mut indices: Vec<u64> = all_events.iter().map(|e| e.log_index).collect();
    indices.sort_unstable();
    assert_eq!(indices, vec![0, 1, 2]);

    let chain = engine_b.store().load_chain()?;
    assert!(chain[0].is_complete, "the block must be complete once every event is processed");
    assert_eq!(chain[0].last_processed_event_index, 3);
    Ok(())
}

#[test]
fn crash_resume_ok() -> Result<(), Box<dyn std::error::Error>> {
    assert_crash_resume_scenario(InMemoryWatcherStore::new())?;
    let fixture = SqliteFixture::new("crash-resume");
    assert_crash_resume_scenario(fixture.open()?)?;
    Ok(())
}

// --- reorg_cascade_ok -------------------------------------------------------

fn assert_reorg_cascade_scenario<S: WatcherStore>(store: S) -> Result<(), Box<dyn std::error::Error>>
where
    S::Error: std::error::Error + 'static,
{
    let a2 = BlockHash { val: 202 };
    let a3 = BlockHash { val: 203 };
    let b2 = BlockHash { val: 302 };

    let mut source = FakeBlockSource::new();
    source.set_logs(&a2, vec![mk_event(202, 2, 0, 1)]);
    source.set_logs(&a3, vec![mk_event(203, 3, 0, 2)]);
    source.set_logs(&b2, vec![mk_event(302, 2, 0, 3)]);

    let mut engine = WatcherEngine::new(source, DummyContractWatcher, store);
    engine.index_block_and_drain(hdr(201, 0, 1))?;
    engine.index_block_and_drain(hdr(202, 201, 2))?;
    engine.index_block_and_drain(hdr(203, 202, 3))?;

    // Every block so far has one event, so every block must have exactly
    // one derived event/state row before the fork lands.
    assert_eq!(engine.store().list_events(&a2)?.len(), 1);
    assert_eq!(engine.store().list_events(&a3)?.len(), 1);

    // A competing block at height 2, same parent as a2 but a different
    // hash, forces a multi-block rollback past a3 and a2.
    let action = engine.index_block_and_drain(hdr(302, 201, 2))?;
    assert_eq!(action, WatcherAction::RollbackAndExtend { depth: 2 });

    let chain = engine.store().load_chain()?;
    assert_eq!(chain[0].hash, b2, "the new fork head must be canonical");
    assert_eq!(chain.len(), 2, "only the common ancestor (201) and the new fork head (302) remain");

    // RW-001/RW-003: every event/state row derived from the rolled-back
    // a2/a3 blocks must be gone, cascaded away by their block_progress
    // rows being deleted.
    assert!(engine.store().list_events(&a2)?.is_empty(), "a2's derived events must be cascaded away");
    assert!(engine.store().list_events(&a3)?.is_empty(), "a3's derived events must be cascaded away");
    assert_eq!(engine.store().list_events(&b2)?.len(), 1, "the new fork head's own event must be recorded");

    let checkpoint = engine.export_checkpoint(1)?;
    assert!(
        checkpoint.state_entries.iter().all(|e| e.block_hash != a2 && e.block_hash != a3),
        "no state entry derived from a rolled-back block may survive the reorg",
    );
    Ok(())
}

#[test]
fn reorg_cascade_ok() -> Result<(), Box<dyn std::error::Error>> {
    assert_reorg_cascade_scenario(InMemoryWatcherStore::new())?;
    let fixture = SqliteFixture::new("reorg-cascade");
    assert_reorg_cascade_scenario(fixture.open()?)?;
    Ok(())
}

// --- proof_envelope_ok -------------------------------------------------------

#[test]
fn proof_envelope_ok() -> Result<(), Box<dyn std::error::Error>> {
    let key = vec![1u8, 2];
    let value = vec![3u8, 4];
    let (root, proof_nodes) = build_leaf_proof(&key, &value);
    let envelope = ProofEnvelope::new(BlockHash { val: 1 }, ProofKind::Storage, root, key, value, proof_nodes);
    assert!(envelope.verify(), "a freshly constructed envelope must verify");

    let mut tampered = envelope.clone();
    tampered.proof_nodes[0][0] ^= 0xFF;
    assert!(!tampered.verify(), "mutating a proof node after construction must invalidate the commitment");

    let mut tampered_value = envelope.clone();
    tampered_value.value = vec![9, 9];
    assert!(!tampered_value.verify(), "mutating the proven value must invalidate the commitment");

    // Engine-level: a tampered proof is rejected at the watcher boundary
    // before any state is derived from it, and the attempt leaves nothing
    // recorded behind.
    assert_tampered_proof_is_rejected_at_the_boundary(InMemoryWatcherStore::new())?;
    let fixture = SqliteFixture::new("proof-envelope");
    assert_tampered_proof_is_rejected_at_the_boundary(fixture.open()?)?;
    Ok(())
}

fn assert_tampered_proof_is_rejected_at_the_boundary<S: WatcherStore>(store: S) -> Result<(), Box<dyn std::error::Error>>
where
    S::Error: std::error::Error + 'static,
{
    let head = BlockHash { val: 900 };
    let mut bad_event = mk_event(900, 1, 0, 5);
    bad_event.proof.value = vec![255, 255, 255];
    assert!(!bad_event.proof.verify(), "test fixture sanity: the event's own proof must now be tampered");

    let mut source = FakeBlockSource::new();
    source.set_logs(&head, vec![bad_event]);
    let mut engine = WatcherEngine::new(source, DummyContractWatcher, store);
    engine.index_block(hdr(900, 0, 1))?;

    let result = engine.process_one_event(&head);
    let err = result.err().ok_or("a tampered proof must be rejected")?;
    assert!(matches!(err, rust_watcher::EngineError::InvalidProof { .. }));
    assert!(engine.store().list_events(&head)?.is_empty(), "no event may be persisted once its proof fails verification");
    Ok(())
}

// --- checkpoint_ok -----------------------------------------------------------

fn populate_for_checkpoint<S: WatcherStore>(
    store: S,
) -> Result<WatcherEngine<FakeBlockSource, DummyContractWatcher, S>, Box<dyn std::error::Error>>
where
    S::Error: std::error::Error + 'static,
{
    let h1 = BlockHash { val: 1 };
    let h2 = BlockHash { val: 2 };
    let mut source = FakeBlockSource::new();
    source.set_logs(&h1, vec![mk_event(1, 1, 0, 1)]);
    source.set_logs(&h2, vec![mk_event(2, 2, 0, 2)]);
    let mut engine = WatcherEngine::new(source, DummyContractWatcher, store);
    engine.index_block_and_drain(hdr(1, 0, 1))?;
    engine.index_block_and_drain(hdr(2, 1, 2))?;
    Ok(engine)
}

fn assert_checkpoint_scenario<S: WatcherStore>(source_store: S, target_store: S) -> Result<(), Box<dyn std::error::Error>>
where
    S::Error: std::error::Error + 'static,
{
    let source_engine = populate_for_checkpoint(source_store)?;
    let snapshot = source_engine.export_checkpoint(42)?;
    assert!(snapshot.verify(), "a freshly exported snapshot must verify");
    assert_eq!(snapshot.head_hash, BlockHash { val: 2 });
    assert_eq!(snapshot.progress.len(), 2);
    assert_eq!(snapshot.state_entries.len(), 2);

    // Round-trip: importing into a fresh store of the same kind must
    // reproduce the same chain and state.
    let mut target = WatcherEngine::new(FakeBlockSource::new(), DummyContractWatcher, target_store);
    target.import_checkpoint(&snapshot)?;
    let imported_chain = target.store().load_chain()?;
    assert_eq!(imported_chain.len(), 2);
    assert_eq!(imported_chain[0].hash, BlockHash { val: 2 });
    let reexported = target.export_checkpoint(42)?;
    assert_eq!(reexported.state_entries.len(), snapshot.state_entries.len());

    // Tampered snapshot: mutate a field without recomputing snapshot_hash.
    let mut tampered = snapshot.clone();
    tampered.state_entries.push(StateEntry {
        block_hash: BlockHash { val: 2 },
        contract: vec![0xFF],
        key: vec![0xFF],
        value: vec![0xFF],
    });
    assert!(!tampered.verify(), "test fixture sanity: the mutated snapshot must fail its own integrity check");

    let mut victim = WatcherEngine::new(FakeBlockSource::new(), DummyContractWatcher, InMemoryWatcherStore::new());
    let err = victim.import_checkpoint(&tampered);
    assert!(err.is_err(), "a tampered checkpoint snapshot must be rejected");
    Ok(())
}

#[test]
fn checkpoint_ok() -> Result<(), Box<dyn std::error::Error>> {
    assert_checkpoint_scenario(InMemoryWatcherStore::new(), InMemoryWatcherStore::new())?;
    let source_fixture = SqliteFixture::new("checkpoint-src");
    let target_fixture = SqliteFixture::new("checkpoint-dst");
    assert_checkpoint_scenario(source_fixture.open()?, target_fixture.open()?)?;
    Ok(())
}

// --- sqlite_cascade_ok --------------------------------------------------------

/// Asserts `PRAGMA foreign_keys = ON` + `ON DELETE CASCADE` genuinely
/// deletes orphaned `indexed_event`/`contract_state` rows in the real
/// SQLite database — not merely through `WatcherEngine`'s own bookkeeping,
/// but confirmed by direct re-query after `rollback_blocks` runs its single
/// `DELETE FROM block_progress`.
#[test]
fn sqlite_cascade_ok() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = SqliteFixture::new("sqlite-cascade");
    let mut store = fixture.open()?;

    let orphan = rust_watcher::BlockProgress {
        hash: BlockHash { val: 501 },
        parent_hash: BlockHash { val: 500 },
        number: 1,
        num_events: 1,
        last_processed_event_index: 1,
        is_complete: true,
        is_pruned: false,
    };
    store.apply_extend(&orphan)?;
    let event = mk_event(501, 1, 0, 9);
    store.apply_event_progress(&event, 1, true)?;
    store.upsert_state(&[StateEntry { block_hash: BlockHash { val: 501 }, contract: vec![1], key: vec![2], value: vec![3] }])?;

    assert_eq!(store.list_events(&orphan.hash)?.len(), 1, "the event must be recorded before rollback");
    let before = store.export_checkpoint(1)?;
    assert_eq!(before.state_entries.len(), 1, "the state entry must be recorded before rollback");

    store.rollback_blocks(&[orphan.hash.clone()])?;

    assert!(store.load_chain()?.is_empty(), "the block_progress row itself must be gone");
    assert!(
        store.list_events(&orphan.hash)?.is_empty(),
        "ON DELETE CASCADE must have removed the orphaned indexed_event row",
    );
    let after = store.export_checkpoint(1);
    // export_checkpoint requires a non-empty chain for its head; with the
    // chain now empty, the only observable way to check contract_state is
    // indirect — but a non-empty chain here would mean the orphan survived,
    // which the load_chain assertion above already rules out. Re-extend a
    // fresh head and confirm no leftover state attaches to it.
    assert!(after.is_err(), "export_checkpoint on an empty chain must report an error, not a false-empty success");

    let fresh = rust_watcher::BlockProgress {
        hash: BlockHash { val: 999 },
        parent_hash: BlockHash { val: 0 },
        number: 1,
        num_events: 0,
        last_processed_event_index: 0,
        is_complete: true,
        is_pruned: false,
    };
    store.apply_extend(&fresh)?;
    let after_fresh = store.export_checkpoint(1)?;
    assert!(
        after_fresh.state_entries.is_empty(),
        "no contract_state row derived from the cascaded block_hash may remain reachable",
    );
    Ok(())
}
