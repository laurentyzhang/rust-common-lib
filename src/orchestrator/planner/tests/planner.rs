use super::*;
use crate::common::codec;
use crate::crdt;
use crate::crdt::state::NumericError;
use crate::execution::set;
use crate::orchestrator::meta;
use crate::orchestrator::resolver::ConflictDetector;
use crate::orchestrator::scheduler;
use crate::orchestrator::scheduler::Job;
use crate::{
    crdt::state::{Status, Tracked, op::Operations, status::Tag, value::ValueSnapshots},
    execution::{EvmStateCommitter, StateDb, output::ExecutionOutput, scalar},
    namespace::Namespace,
    orchestrator::{
        meta::{CalleeId, Meta, MetaFieldId as Property},
        resolver::{
            AccessConflict, Checker, CommitDecision, CommitVerdict, Reason, accepted_ids,
            rejected_ids,
        },
        scheduler::ID,
    },
    store::key::Key,
};
use alloy_evm::revm::Database;
use alloy_evm::revm::database_interface::EmptyDB;
use alloy_evm::revm::{
    DatabaseCommit,
    state::{Account, EvmState, EvmStorageSlot},
};
use alloy_primitives::{Address, U256};
use std::collections::BTreeSet;

fn pairs<K>(verdicts: &[CommitVerdict<K>]) -> BTreeSet<(ID, ID)> {
    verdicts
        .iter()
        .flat_map(|verdict| {
            verdict
                .conflicts
                .iter()
                .filter(|(peer, _)| *peer != verdict.id)
                .map(|(peer, _)| peer)
                .map(move |peer| (verdict.id.min(*peer), verdict.id.max(*peer)))
        })
        .collect()
}

/// Stores `peers` in `account` through a meta field's slot codec.
fn store_peers(
    account: &mut Account,
    field: Property,
    host: Address,
    selector: [u8; 4],
    peers: Vec<u64>,
) {
    field
        .codec(host, selector)
        .encode(&peers, |slot, value| {
            account
                .storage
                .insert(slot, EvmStorageSlot::new(value, Default::default()));
            Ok::<_, codec::Error>(())
        })
        .unwrap();
}

fn callee(contract: Address, selector: u32) -> u64 {
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&contract[..4]);
    bytes[4..].copy_from_slice(&selector.to_be_bytes());
    u64::from_le_bytes(bytes)
}

#[test]
fn meta_loads_all_stored_fields_for_a_function() {
    let host = Address::repeat_byte(0x11);
    let selector = 10u32.to_be_bytes();
    let mut account = Account::default();
    store_peers(
        &mut account,
        Property::ConflictIndex,
        host,
        selector,
        vec![1, 2, 3, 4, 5],
    );
    account.storage.insert(
        Property::TriggerPrepaidGas.slot(host, selector, 0),
        EvmStorageSlot::new(meta::Codec::encode_u64(123), Default::default()),
    );
    account.storage.insert(
        Property::Sequential.slot(host, selector, 0),
        EvmStorageSlot::new(U256::from(1), Default::default()),
    );
    let mut db = StateDb::new(EvmState::from_iter([(host, account)]));

    let meta = Meta::load(&mut db, host, selector).unwrap();

    assert_eq!(meta.id, CalleeId::new(host, 10u32.to_be_bytes()));
    assert_eq!(meta.conflict_peers, BTreeSet::from([1, 2, 3, 4, 5]));
    assert_eq!(meta.trigger_prepaid_gas, 123);
    assert!(meta.sequential);
    assert!(!meta.sequential_only);
}

fn job(id: u64, contract: Address, selector: u32) -> Job<()> {
    Job {
        tx: (),
        id: ID::new(0, id),
        sender: Address::with_last_byte(id as u8).into_array(),
        nonce: 0,
        is_l1_deposit: false,
        contract: Some(contract),
        triggers: Vec::new(),
        surcharge: Default::default(),
        meta: Meta {
            id: CalleeId::new(contract, selector.to_be_bytes()),
            ..Meta::default()
        },
    }
}

fn record(id: u64, key: u64, remove: bool) -> ExecutionOutput<Key, Tracked<Status, Status>> {
    let mut operations = Operations::default();
    let current = if remove {
        operations.removes = 1.into();
        Tag::Deleted
    } else {
        operations.reads = 1.into();
        Tag::Stripped
    };
    ExecutionOutput {
        id: ID {
            sequence: id,
            ..ID::new(0, id)
        },
        key: Key::Block(key),
        gas_used: 0,
        accumulated_gas: 0,
        data: Tracked {
            value: ValueSnapshots {
                original: Status::Tag(Tag::Stripped),
                current: Status::Tag(current),
            },
            operations,
        },
    }
}

#[test]
fn deposits_run_first_in_original_order() {
    let contract = Address::repeat_byte(0x11);
    let mut first = job(1, contract, 1);
    let mut second = job(3, contract, 3);
    first.is_l1_deposit = true;
    second.is_l1_deposit = true;
    let mut planner = Greedy::new(StateDb::default(), Default::default());
    let plan = planner
        .plan([second, job(2, contract, 2), first, job(0, contract, 0)])
        .unwrap();

    assert!(plan.generations.len() > 1);
    let deposits = &plan.generations[0].sequences;
    assert_eq!(deposits.len(), 1);
    assert_eq!(
        deposits[0]
            .jobs
            .iter()
            .map(|job| job.id.global)
            .collect::<Vec<_>>(),
        vec![1, 3]
    );
    for (generation, group) in plan.generations.iter().enumerate() {
        for (sequence, jobs) in group.sequences.iter().enumerate() {
            for (position, job) in jobs.jobs.iter().enumerate() {
                assert_eq!(job.id.generation, generation as u64);
                assert_eq!(job.id.sequence, sequence as u64);
                assert_eq!(job.id.job, position as u64);
                assert_eq!(job.is_l1_deposit, generation == 0);
            }
        }
    }
}

#[test]
fn deposit_only_and_empty_plans() {
    let mut planner = Greedy::new(StateDb::default(), Default::default());
    assert!(
        planner
            .plan(Vec::<Job<()>>::new())
            .unwrap()
            .generations
            .is_empty()
    );
    let mut deposit = job(5, Address::repeat_byte(0x11), 0);
    deposit.is_l1_deposit = true;
    let plan = planner.plan([deposit]).unwrap();
    assert_eq!(plan.generations.len(), 1);
    assert_eq!(plan.generations[0].sequences[0].jobs[0].id.generation, 0);
}

#[test]
fn contract_metadata_survives_generations_and_keeps_functions_separate() {
    let a = Address::repeat_byte(0x11);
    let b = Address::repeat_byte(0x22);
    let config = scheduler::Config {
        merge_threshold: 0,
        ..Default::default()
    };
    let mut account = Account::default().with_touched_mark();
    account.info.nonce = 9;
    account.storage.insert(
        U256::from(7),
        EvmStorageSlot::new(U256::from(99), Default::default()),
    );
    let mut db = StateDb::new(EvmState::from_iter([(a, account)]));
    for round in 0..2 {
        let mut planner = Greedy::new(&mut db, config);
        let plan = planner.plan([job(1, a, 10), job(2, b, 20)]).unwrap();
        assert_eq!(
            plan.generations
                .iter()
                .map(|generation| generation.sequences.len())
                .collect::<Vec<_>>(),
            if round == 0 { vec![2] } else { vec![1] }
        );
        planner
            .checker
            .import(vec![record(1, 7, true), record(2, 7, false)]);
        let conflicts = planner.checker.check();
        let result = planner
            .build_conflict_meta_updates(&conflicts, &EvmState::default())
            .unwrap();
        assert_eq!(
            pairs(&conflicts)
                .iter()
                .map(|(left, right)| (left.global, right.global))
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([(1, 2)])
        );
        assert_eq!(
            accepted_ids(&conflicts)
                .into_iter()
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([record(1, 7, true).id])
        );
        assert_eq!(
            Meta::load(&mut planner.db, a, 10u32.to_be_bytes())
                .unwrap()
                .conflict_peers,
            if round == 0 {
                BTreeSet::new()
            } else {
                BTreeSet::from([callee(b, 20)])
            }
        );
        assert_eq!(
            Meta::load(&mut planner.db, b, 20u32.to_be_bytes())
                .unwrap()
                .conflict_peers,
            if round == 0 {
                BTreeSet::new()
            } else {
                BTreeSet::from([callee(a, 10)])
            }
        );
        assert_eq!(result.len(), if round == 0 { 2 } else { 0 });
        let conflicts = planner.checker.check();
        let empty = planner
            .build_conflict_meta_updates(&conflicts, &EvmState::default())
            .unwrap();
        assert!(conflicts.is_empty());
        assert!(empty.is_empty());
        drop(planner);

        let mut committer = EvmStateCommitter::with_target(db.into_inner(), EmptyDB::default());
        committer.buffer(ID::new(0, u64::MAX), result);

        db = StateDb::new(committer.commit().unwrap().into_inner());
        let mut planner = Greedy::new(&mut db, config);
        assert_eq!(
            Meta::load(&mut planner.db, a, 10u32.to_be_bytes())
                .unwrap()
                .conflict_peers,
            BTreeSet::from([callee(b, 20)])
        );
        assert_eq!(
            Meta::load(&mut planner.db, b, 20u32.to_be_bytes())
                .unwrap()
                .conflict_peers,
            BTreeSet::from([callee(a, 10)])
        );
        // The list length is in bytes: one 8-byte peer.
        assert_eq!(
            planner
                .db
                .storage(a, Property::ConflictIndex.slot(a, 10u32.to_be_bytes(), 0))
                .unwrap(),
            U256::from(8)
        );
    }

    let mut planner = Greedy::new(&mut db, config);
    assert_eq!(
        planner
            .plan([job(1, a, 11), job(2, b, 21)])
            .unwrap()
            .generations
            .len(),
        1
    );
    let c = Address::repeat_byte(0x33);
    planner.plan([job(1, a, 10), job(3, c, 30)]).unwrap();
    planner
        .checker
        .import(vec![record(1, 7, true), record(3, 7, false)]);
    let conflicts = planner.checker.check();
    let result = planner
        .build_conflict_meta_updates(&conflicts, &EvmState::default())
        .unwrap();
    assert_eq!(
        Meta::load(&mut planner.db, a, 10u32.to_be_bytes())
            .unwrap()
            .conflict_peers,
        BTreeSet::from([callee(b, 20)])
    );
    assert!(
        Meta::load(&mut planner.db, c, 30u32.to_be_bytes())
            .unwrap()
            .conflict_peers
            .is_empty()
    );
    let count = &result[&a].storage[&Property::ConflictIndex.slot(a, 10u32.to_be_bytes(), 0)];
    assert_eq!(count.original_value(), U256::from(8));
    assert_eq!(count.present_value(), U256::from(16));
    drop(planner);

    let mut committer = EvmStateCommitter::with_target(db.into_inner(), EmptyDB::default());
    committer.buffer(ID::new(0, u64::MAX), result);

    let mut planner = Greedy::new(
        StateDb::new(committer.commit().unwrap().into_inner()),
        config,
    );
    assert_eq!(
        Meta::load(&mut planner.db, a, 10u32.to_be_bytes())
            .unwrap()
            .conflict_peers,
        BTreeSet::from([callee(b, 20), callee(c, 30)])
    );
    assert_eq!(
        Meta::load(&mut planner.db, c, 30u32.to_be_bytes())
            .unwrap()
            .conflict_peers,
        BTreeSet::from([callee(a, 10)])
    );
    assert_eq!(planner.db.basic(a).unwrap().unwrap().nonce, 9);
    assert_eq!(
        planner.db.storage(a, U256::from(7)).unwrap(),
        U256::from(99)
    );
}

#[test]
fn same_contract_metadata_keeps_each_function_pair_separate() {
    let a = Address::repeat_byte(0x11);
    let config = scheduler::Config {
        merge_threshold: 0,
        ..Default::default()
    };
    let mut planner = Greedy::new(StateDb::default(), config);
    planner.plan([job(1, a, 10), job(2, a, 11)]).unwrap();
    planner
        .checker
        .import(vec![record(1, 7, true), record(2, 7, false)]);
    let conflicts = planner.checker.check();
    let result = planner
        .build_conflict_meta_updates(&conflicts, &EvmState::default())
        .unwrap();
    assert!(
        Meta::load(&mut planner.db, a, 10u32.to_be_bytes())
            .unwrap()
            .conflict_peers
            .is_empty()
    );

    let mut committer = EvmStateCommitter::with_target(planner.db.into_inner(), EmptyDB::default());
    committer.buffer(ID::new(0, u64::MAX), result);

    let mut planner = Greedy::new(
        StateDb::new(committer.commit().unwrap().into_inner()),
        config,
    );
    assert_eq!(
        Meta::load(&mut planner.db, a, 10u32.to_be_bytes())
            .unwrap()
            .conflict_peers,
        BTreeSet::from([callee(a, 11)])
    );
    assert_eq!(
        Meta::load(&mut planner.db, a, 11u32.to_be_bytes())
            .unwrap()
            .conflict_peers,
        BTreeSet::from([callee(a, 10)])
    );
    assert_eq!(
        planner
            .plan([job(1, a, 12), job(2, a, 13)])
            .unwrap()
            .generations
            .iter()
            .map(|generation| generation.sequences.len())
            .collect::<Vec<_>>(),
        vec![2]
    );
    assert_eq!(
        planner
            .plan([job(1, a, 10), job(2, a, 11)])
            .unwrap()
            .generations
            .iter()
            .map(|generation| generation.sequences.len())
            .collect::<Vec<_>>(),
        vec![1]
    );
}

#[test]
fn resolve_returns_metadata_with_a_read_only_database() {
    let a = Address::repeat_byte(0x11);
    let b = Address::repeat_byte(0x22);
    let db: Box<dyn Database<Error = std::convert::Infallible>> = Box::new(StateDb::default());
    let mut planner = Greedy::new(db, scheduler::Config::default());
    planner.plan([job(1, a, 10), job(2, b, 20)]).unwrap();
    planner
        .checker
        .import(vec![record(1, 7, true), record(2, 7, false)]);
    let conflicts = planner.checker.check();
    let result = planner
        .build_conflict_meta_updates(&conflicts, &EvmState::default())
        .unwrap();
    assert_eq!(
        accepted_ids(&conflicts)
            .into_iter()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([record(1, 7, true).id])
    );
    assert_eq!(rejected_ids(&conflicts).len(), 1);
    assert_eq!(result.len(), 2);
    for (contract, selector, peer) in [(a, 10u32, callee(b, 20)), (b, 20, callee(a, 10))] {
        let selector = selector.to_be_bytes();
        assert_eq!(planner.db.basic(contract).unwrap(), None);
        assert!(
            Meta::load(&mut planner.db, contract, selector)
                .unwrap()
                .conflict_peers
                .is_empty()
        );
        let account = &result[&contract];
        assert!(account.is_touched());
        let count = &account.storage[&Property::ConflictIndex.slot(contract, selector, 0)];
        assert_eq!(count.original_value(), U256::ZERO);
        assert_eq!(count.present_value(), U256::from(8));
        let entry = &account.storage[&Property::ConflictIndex.slot(contract, selector, 1)];
        assert_eq!(entry.original_value(), U256::ZERO);
        let mut bytes = [0; 32];
        bytes[..8].copy_from_slice(&peer.to_be_bytes());
        assert_eq!(entry.present_value(), U256::from_be_bytes(bytes));
    }
}

#[test]
fn conflict_metadata_is_committed_alongside_accepted_job_state() {
    let a = Address::repeat_byte(0x11);
    let b = Address::repeat_byte(0x22);
    let mut planner = Greedy::new(StateDb::default(), scheduler::Config::default());
    planner
        .plan([job(1, a, 10), job(2, b, 20), job(3, a, 11)])
        .unwrap();
    planner.checker.import(vec![
        record(1, 7, true),
        record(2, 7, false),
        record(3, 9, false),
    ]);
    let conflicts = planner.checker.check();
    let accepted_id = conflicts
        .iter()
        .find(|verdict| verdict.id.global == 3)
        .unwrap()
        .id;
    assert_eq!(
        accepted_ids(&conflicts)
            .iter()
            .map(|id| id.global)
            .collect::<Vec<_>>(),
        vec![1, 3]
    );
    let trigger_prepaid_gas = Property::TriggerPrepaidGas.slot(a, 11u32.to_be_bytes(), 0);
    let mut accepted = Account::default().with_touched_mark();
    accepted.info.nonce = 9;
    accepted.info.balance = U256::from(42);
    accepted.storage.insert(
        trigger_prepaid_gas,
        EvmStorageSlot::new_changed(U256::ZERO, U256::from(2), Default::default()),
    );
    let mut committer = EvmStateCommitter::new_parallel(EmptyDB::default());
    committer.buffer(accepted_id, EvmState::from_iter([(a, accepted)]));
    let mut db = StateDb::new(committer.commit().unwrap().into_inner());
    let metadata = planner
        .build_conflict_meta_updates(&conflicts, db.inner())
        .unwrap();
    db.commit(metadata);
    assert_eq!(db.basic(a).unwrap().unwrap().nonce, 9);
    assert_eq!(db.basic(a).unwrap().unwrap().balance, U256::from(42));
    assert_eq!(db.storage(a, trigger_prepaid_gas).unwrap(), U256::from(2));
    assert_eq!(db.storage(a, U256::from(7)).unwrap(), U256::ZERO);
    for (host, selector) in [(a, 10u32.to_be_bytes()), (b, 20u32.to_be_bytes())] {
        assert_eq!(
            db.storage(host, Property::ConflictIndex.slot(host, selector, 0))
                .unwrap(),
            U256::from(8)
        );
    }
    assert_eq!(
        rejected_ids(&conflicts)
            .iter()
            .map(|id| id.global)
            .collect::<Vec<_>>(),
        vec![2]
    );
}

#[test]
fn metadata_combines_generation_diagnostics_and_preserves_deleted_accounts() {
    let a = Address::repeat_byte(0x11);
    let b = Address::repeat_byte(0x22);
    let c = Address::repeat_byte(0x33);
    let mut planner = Greedy::new(StateDb::default(), scheduler::Config::default());
    planner
        .plan([job(1, a, 10), job(2, b, 20), job(3, a, 10), job(4, c, 30)])
        .unwrap();
    let verdicts = [
        CommitVerdict {
            id: ID::new(0, 1),
            decision: CommitDecision::Accepted,
            conflicts: vec![(
                ID::new(0, 2),
                Reason::AccessConflict(Key::Block(7), AccessConflict::ReadConflict("test".into())),
            )],
        },
        CommitVerdict {
            id: ID {
                generation: 1,
                ..ID::new(0, 3)
            },
            decision: CommitDecision::Accepted,
            conflicts: vec![(
                ID {
                    generation: 1,
                    ..ID::new(0, 4)
                },
                Reason::AccessConflict(Key::Block(7), AccessConflict::ReadConflict("test".into())),
            )],
        },
    ];
    let mut deleted = Account::default().with_touched_mark();
    deleted.mark_selfdestruct();
    let mut current = StateDb::new(EvmState::from_iter([(c, deleted)]));
    let metadata = planner
        .build_conflict_meta_updates(&verdicts, current.inner())
        .unwrap();
    assert!(!metadata.contains_key(&c));
    current.commit(metadata);
    assert!(current.inner()[&c].is_selfdestructed());
    assert_eq!(
        current
            .storage(a, Property::ConflictIndex.slot(a, 10u32.to_be_bytes(), 0))
            .unwrap(),
        U256::from(16)
    );
    assert_eq!(
        current
            .storage(b, Property::ConflictIndex.slot(b, 20u32.to_be_bytes(), 0))
            .unwrap(),
        U256::from(8)
    );
    let packed = current
        .storage(a, Property::ConflictIndex.slot(a, 10u32.to_be_bytes(), 1))
        .unwrap()
        .to_be_bytes::<32>();
    let peers = packed
        .chunks_exact(8)
        .take(2)
        .map(|value| u64::from_be_bytes(value.try_into().unwrap()))
        .collect::<BTreeSet<_>>();
    assert_eq!(peers, BTreeSet::from([callee(b, 20), callee(c, 30)]));
}

#[test]
fn shared_reads_do_not_create_contract_metadata() {
    let a = Address::repeat_byte(0x11);
    let b = Address::repeat_byte(0x22);
    let mut planner = Greedy::new(StateDb::default(), scheduler::Config::default());
    planner.plan([job(1, a, 10), job(2, b, 20)]).unwrap();
    planner
        .checker
        .import(vec![record(1, 7, false), record(2, 7, false)]);
    let conflicts = planner.checker.check();
    let result = planner
        .build_conflict_meta_updates(&conflicts, &EvmState::default())
        .unwrap();
    assert!(pairs(&conflicts).is_empty());
    assert!(result.is_empty());
    assert!(
        Meta::load(&mut planner.db, a, 10u32.to_be_bytes())
            .unwrap()
            .conflict_peers
            .is_empty()
    );
    assert!(
        Meta::load(&mut planner.db, b, 20u32.to_be_bytes())
            .unwrap()
            .conflict_peers
            .is_empty()
    );
}

#[test]
fn numeric_conflicts_report_contributing_transactions() {
    let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
    let slots = scalar::Scalar::new(scalar::KeyCodec::encode(
        Namespace::U256,
        scalar::Flag::User,
        scalar::Property::Value as u8,
        Address::repeat_byte(7),
    ));
    // Each job adds 2 to a scalar bounded by [0, 5]: its Value, Max and PosDelta slots.
    let records = (1..=3)
        .flat_map(|id| {
            [
                (
                    slots.value,
                    Status::Tag(Tag::Missing),
                    Status::Tag(Tag::Missing),
                    1,
                ),
                (
                    slots.max,
                    Status::Value(U256::from(5)),
                    Status::Value(U256::from(5)),
                    0,
                ),
                (
                    slots.pos_delta,
                    Status::Tag(Tag::Missing),
                    Status::Value(U256::from(2)),
                    1,
                ),
            ]
            .map(|(slot, original, current, deltas)| {
                let mut operations = Operations::default();
                operations.deltas = deltas.into();
                ExecutionOutput {
                    id: ID {
                        sequence: id,
                        ..ID::new(0, id)
                    },
                    key: Key::Storage(Address::ZERO, slot),
                    gas_used: 0,
                    accumulated_gas: 0,
                    data: Tracked {
                        value: ValueSnapshots { original, current },
                        operations,
                    },
                }
            })
        })
        .collect();
    detector.import(records);
    let conflicts = detector.check();
    assert_eq!(
        accepted_ids(&conflicts)
            .into_iter()
            .map(|id| id.global)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(
        pairs(&conflicts)
            .iter()
            .map(|(left, right)| (left.global, right.global))
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([(1, 3), (2, 3)])
    );
}

#[test]
fn contract_metadata_keys_encode_field_selector_index_and_host() {
    use crate::execution::{ApiAddress, CallHandler, U256Handler};
    let host = Address::repeat_byte(0x11);
    let function_selector = 0x12345678_u32.to_be_bytes();
    let count = Property::ConflictCount.slot(host, function_selector, 0);
    let entry = Property::ConflictIndex.slot(host, function_selector, 42);
    let (field, selector, index, host_prefix) = meta::Codec::decode(count).unwrap();
    assert_eq!(field, 1);
    assert_eq!(selector, 0x12345678_u32.to_be_bytes());
    assert_eq!(index, 0);
    assert_eq!(host_prefix, host[..16]);
    let (field, selector, index, host_prefix) = meta::Codec::decode(entry).unwrap();
    assert_eq!(field, 2);
    assert_eq!(selector, 0x12345678_u32.to_be_bytes());
    assert_eq!(index, 42);
    assert_eq!(host_prefix, host[..16]);
    assert_eq!(
        &count.to_be_bytes::<32>()[..7],
        &entry.to_be_bytes::<32>()[..7]
    );
    assert_eq!(Property::Reserved as u8, 0);
    assert_eq!(Property::TriggerPrepaidGas as u8, 5);
    assert_eq!(
        Property::ConflictIndex
            .codec(host, function_selector)
            .key(42),
        Ok(entry)
    );
    let trigger_prepaid_gas = Property::TriggerPrepaidGas.slot(host, function_selector, 42);
    assert_eq!(
        meta::Codec::decode(trigger_prepaid_gas).unwrap(),
        (5, selector, index, host_prefix)
    );
    assert!(!ApiAddress::is_api_storage_key(count));
    assert!(!U256Handler.is_valid_slot(count));
    assert!(!U256Handler.is_valid_slot(entry));
    assert!(ApiAddress::try_from(Namespace::Meta).is_err());
    assert_eq!(ApiAddress::try_from(Namespace::U256), Ok(ApiAddress::U256));
}

#[test]
fn packed_metadata_appends_across_partial_and_full_slots() {
    let a = Address::repeat_byte(0x11);
    let b = Address::repeat_byte(0x22);
    let mut planner = Greedy::new(StateDb::default(), scheduler::Config::default());
    let mut jobs = vec![job(1, a, 10)];
    jobs.extend((20..23).map(|selector| job(u64::from(selector), b, selector)));
    planner.plan(jobs).unwrap();
    let conflicts = vec![CommitVerdict {
        id: ID::new(0, 1),
        decision: CommitDecision::Accepted,
        conflicts: (20..23)
            .map(|id| {
                (
                    ID::new(0, id),
                    Reason::AccessConflict(
                        Key::Block(7),
                        AccessConflict::ReadConflict("test".into()),
                    ),
                )
            })
            .collect(),
    }];
    let result = planner
        .build_conflict_meta_updates(&conflicts, &EvmState::default())
        .unwrap();
    let mut committer = EvmStateCommitter::with_target(planner.db.into_inner(), EmptyDB::default());
    committer.buffer(ID::new(0, u64::MAX), result);

    let mut planner = Greedy::new(
        StateDb::new(committer.commit().unwrap().into_inner()),
        scheduler::Config::default(),
    );
    let mut jobs = vec![job(1, a, 10)];
    jobs.extend((20..26).map(|selector| job(u64::from(selector), b, selector)));
    planner.plan(jobs).unwrap();
    let conflicts = vec![CommitVerdict {
        id: ID::new(0, 1),
        decision: CommitDecision::Accepted,
        conflicts: (20..26)
            .map(|id| {
                (
                    ID::new(0, id),
                    Reason::AccessConflict(
                        Key::Block(7),
                        AccessConflict::ReadConflict("test".into()),
                    ),
                )
            })
            .collect(),
    }];
    let result = planner
        .build_conflict_meta_updates(&conflicts, &EvmState::default())
        .unwrap();
    let selector = 10u32.to_be_bytes();
    // Lengths are in bytes: 3 peers before, 6 after.
    let count = &result[&a].storage[&Property::ConflictIndex.slot(a, selector, 0)];
    assert_eq!(count.original_value(), U256::from(24));
    assert_eq!(count.present_value(), U256::from(48));
    let first = &result[&a].storage[&Property::ConflictIndex.slot(a, selector, 1)];
    let mut expected = [0; 32];
    for (index, selector) in (20..23).enumerate() {
        expected[index * 8..index * 8 + 8].copy_from_slice(&callee(b, selector).to_be_bytes());
    }
    assert_eq!(first.original_value(), U256::from_be_bytes(expected));
    expected[24..].copy_from_slice(&callee(b, 23).to_be_bytes());
    assert_eq!(first.present_value(), U256::from_be_bytes(expected));
    let second = &result[&a].storage[&Property::ConflictIndex.slot(a, selector, 2)];
    assert_eq!(second.original_value(), U256::ZERO);
    let mut expected = [0; 32];
    expected[..8].copy_from_slice(&callee(b, 24).to_be_bytes());
    expected[8..16].copy_from_slice(&callee(b, 25).to_be_bytes());
    assert_eq!(second.present_value(), U256::from_be_bytes(expected));

    let mut committer = EvmStateCommitter::with_target(planner.db.into_inner(), EmptyDB::default());
    committer.buffer(ID::new(0, u64::MAX), result);

    let mut planner = Greedy::new(
        StateDb::new(committer.commit().unwrap().into_inner()),
        scheduler::Config::default(),
    );
    assert_eq!(
        Meta::load(&mut planner.db, a, selector)
            .unwrap()
            .conflict_peers,
        (20..26).map(|selector| callee(b, selector)).collect()
    );
    for selector in 20u32..26 {
        assert_eq!(
            Meta::load(&mut planner.db, b, selector.to_be_bytes())
                .unwrap()
                .conflict_peers,
            BTreeSet::from([callee(a, 10)])
        );
    }
    assert!(
        Meta::load(&mut planner.db, a, 11u32.to_be_bytes())
            .unwrap()
            .conflict_peers
            .is_empty()
    );
}

#[test]
fn max_conflict_count_means_sequential_only() {
    let a = Address::repeat_byte(0x11);
    let b = Address::repeat_byte(0x22);
    let selector = 10u32.to_be_bytes();
    let slot = Property::ConflictCount.slot(a, selector, 0);
    let mut account = Account::default().with_touched_mark();
    account
        .storage
        .insert(slot, EvmStorageSlot::new(U256::MAX, Default::default()));
    let mut planner = Greedy::new(
        StateDb::new(EvmState::from_iter([(a, account)])),
        scheduler::Config {
            merge_threshold: 0,
            ..Default::default()
        },
    );
    let meta = Meta::load(&mut planner.db, a, selector).unwrap();
    assert!(meta.sequential_only);
    assert!(meta.conflict_peers.is_empty());
    assert_eq!(
        planner
            .plan([job(1, a, 10), job(2, b, 20)])
            .unwrap()
            .generations
            .iter()
            .map(|generation| generation.sequences.len())
            .collect::<Vec<_>>(),
        vec![1]
    );
    assert_eq!(
        planner
            .plan([job(1, a, 11), job(2, b, 20)])
            .unwrap()
            .generations
            .iter()
            .map(|generation| generation.sequences.len())
            .collect::<Vec<_>>(),
        vec![2]
    );
    planner.plan([job(1, a, 10), job(2, b, 20)]).unwrap();
    let conflicts = vec![CommitVerdict {
        id: ID::new(0, 1),
        decision: CommitDecision::Accepted,
        conflicts: vec![(
            ID::new(0, 2),
            Reason::AccessConflict(Key::Block(7), AccessConflict::ReadConflict("test".into())),
        )],
    }];
    let result = planner
        .build_conflict_meta_updates(&conflicts, &EvmState::default())
        .unwrap();
    assert!(!result.contains_key(&a));
    assert_eq!(planner.db.storage(a, slot).unwrap(), U256::MAX);
}

/// Dependency diagnostics must not be written as conflict-peer metadata.
#[test]
fn dependency_diagnostics_do_not_update_conflict_metadata() {
    let contract = Address::repeat_byte(0x11);
    let mut planner = Greedy::new(StateDb::default(), scheduler::Config::default());
    planner.plan([job(1, contract, 10)]).unwrap();
    let id = ID::new(0, 1);
    let verdicts = [CommitVerdict {
        id,
        decision: CommitDecision::Rejected,
        conflicts: vec![(id, Reason::Dependency(ID::new(0, 0)))],
    }];

    let updates = planner
        .build_conflict_meta_updates(&verdicts, &EvmState::default())
        .unwrap();

    assert!(updates.is_empty());
}

/// Numeric contributors are not direct conflict peers in persisted metadata.
#[test]
fn numeric_diagnostics_do_not_update_conflict_metadata() {
    let a = Address::repeat_byte(0x11);
    let b = Address::repeat_byte(0x22);
    let mut planner = Greedy::new(StateDb::default(), scheduler::Config::default());
    planner.plan([job(1, a, 10), job(2, b, 20)]).unwrap();
    let verdicts = [CommitVerdict {
        id: ID::new(0, 1),
        decision: CommitDecision::Rejected,
        conflicts: vec![(
            ID::new(0, 2),
            Reason::NumericError(
                Key::Block(7),
                crdt::Error::U256(NumericError::UpperBound("bound".into())),
            ),
        )],
    }];

    let updates = planner
        .build_conflict_meta_updates(&verdicts, &EvmState::default())
        .unwrap();

    assert!(updates.is_empty());
}

#[test]
fn complete_verdicts_preserve_the_checked_block_and_generation() {
    let a = Address::repeat_byte(0x11);
    let b = Address::repeat_byte(0x22);
    let mut planner = Greedy::new(StateDb::default(), scheduler::Config::default());
    let mut jobs = [job(1, a, 10), job(2, b, 20)];
    for job in &mut jobs {
        job.id.block = 42;
    }
    planner.plan(jobs).unwrap();
    let mut records = [record(1, 7, true), record(2, 7, false)];
    for record in &mut records {
        record.id.block = 42;
        record.id.generation = 3;
    }
    planner.checker.import(records.into());
    let verdicts = planner.checker.check();
    assert_eq!(verdicts.len(), 2);
    assert!(
        verdicts
            .iter()
            .all(|verdict| verdict.id.block == 42 && verdict.id.generation == 3)
    );
    assert!(
        verdicts
            .iter()
            .flat_map(|verdict| verdict.conflicts.iter().map(|(peer, _)| peer))
            .all(|id| id.block == 42 && id.generation == 3)
    );
    let metadata = planner
        .build_conflict_meta_updates(&verdicts, &EvmState::default())
        .unwrap();
    assert_eq!(metadata.len(), 2);
}

#[test]
fn the_multiprocessor_planner_joins_each_joinable_functions_last_call() {
    let (joined, alone, plain) = (
        Address::repeat_byte(0x11),
        Address::repeat_byte(0x22),
        Address::repeat_byte(0x33),
    );
    let mut state = EvmState::default();
    for contract in [joined, alone] {
        let mut account = Account::default();
        account.storage.insert(
            Property::TriggerPrepaidGas.slot(contract, 1u32.to_be_bytes(), 0),
            EvmStorageSlot::new(meta::Codec::encode_u64(500), Default::default()),
        );
        state.insert(contract, account);
    }
    let mut planner = PassThrough::new(StateDb::new(state));
    let block = planner
        .plan([
            job(0, joined, 1),
            job(1, plain, 1),
            job(2, joined, 1),
            job(3, alone, 1),
            job(4, joined, 1),
        ])
        .unwrap();

    // The joined function's last call joins its other calls in a second generation; the function
    // called once joins itself in place.
    assert_eq!(block.generations.len(), 2);
    let generation = &block.generations[0];
    let layout = generation
        .sequences
        .iter()
        .map(|sequence| {
            let job = &sequence.jobs[0];
            (
                job.id.global,
                job.meta.in_join_phase,
                job.meta.trigger_prepaid_gas,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        layout,
        vec![
            (0, false, 500),
            (1, false, 0),
            (2, false, 500),
            (3, true, 500)
        ]
    );
    let joiners = &block.generations[1];
    assert_eq!(joiners.deferred, BTreeSet::from([4]));
    let join = &joiners.sequences[0].jobs[0];
    assert_eq!(join.id.global, 4);
    assert!(join.meta.in_join_phase);
    assert_eq!((join.id.generation, join.id.sequence), (1, 0));
}

#[test]
fn a_sequential_functions_calls_run_in_the_last_generation() {
    let a = Address::repeat_byte(0x11);
    let b = Address::repeat_byte(0x22);
    let mut account = Account::default().with_touched_mark();
    account.storage.insert(
        Property::Sequential.slot(a, 10u32.to_be_bytes(), 0),
        EvmStorageSlot::new(U256::from(1), Default::default()),
    );
    let mut planner = Greedy::new(
        StateDb::new(EvmState::from_iter([(a, account)])),
        scheduler::Config::default(),
    );

    let plan = planner
        .plan([job(1, a, 10), job(2, b, 20), job(3, a, 11)])
        .unwrap();

    // Only `a`'s function 10 is sequential.
    assert_eq!(plan.generations.len(), 2);
    let ids = |generation: &scheduler::Generation<()>| {
        generation
            .sequences
            .iter()
            .flat_map(|sequence| &sequence.jobs)
            .map(|job| job.id.global)
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(ids(&plan.generations[0]), BTreeSet::from([2, 3]));
    assert_eq!(ids(&plan.generations[1]), BTreeSet::from([1]));
}
