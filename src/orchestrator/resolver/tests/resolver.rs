use crate::crdt;
use crate::crdt::codecs::abi::{self, Codec as _};
use crate::crdt::state::NumericError;
use crate::execution::{scalar, set};
use crate::namespace::Namespace;
use crate::store::key::Key;
use crate::{
    crdt::{
        Crdt, Scalar,
        state::{DeltaOp, Status, Tracked, op::Operations, status::Tag, value::ValueSnapshots},
    },
    execution::output::ExecutionOutput,
    orchestrator::{
        resolver::{
            AccessConflict, Checker, CommitDecision, CommitVerdict, ConflictDetector, Reason,
            accepted_ids, rejected_ids,
        },
        scheduler::ID,
    },
};
use alloy_primitives::{Address, I256, U256};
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

/// The Value key of the user scalar `instance` in `namespace`.
fn scalar_key(namespace: Namespace, instance: u8) -> Key {
    Key::Storage(
        Address::ZERO,
        scalar::KeyCodec::encode(
            namespace,
            scalar::Flag::User,
            scalar::Property::Value as u8,
            Address::repeat_byte(instance),
        ),
    )
}

/// The Max key of the scalar whose Value key is `key`.
fn max_key(key: &Key) -> Key {
    let Key::Storage(owner, slot) = *key else {
        unreachable!("a scalar key is a storage key")
    };
    Key::Storage(owner, scalar::Scalar::new(slot).max)
}

/// The records job `global` leaves on the scalar at `key`, as a job result exports them: the five
/// slots end holding `scalar`'s bounds, value and delta, and start holding its bounds and value
/// without the delta, or zero when `created`. `read` also reads the scalar.
fn scalar_job<T: abi::Codec>(
    global: u64,
    key: &Key,
    scalar: &Scalar<T>,
    created: bool,
    read: bool,
) -> Vec<Record>
where
    T::Magnitude: abi::Codec,
{
    let Key::Storage(owner, slot) = *key else {
        unreachable!("a scalar key is a storage key")
    };
    let slots = scalar::Scalar::new(slot);
    let (pos, neg) = match scalar.delta {
        Some(DeltaOp::Add(magnitude)) => (magnitude.to_word(), U256::ZERO),
        Some(DeltaOp::Sub(magnitude)) => (U256::ZERO, magnitude.to_word()),
        None => (U256::ZERO, U256::ZERO),
    };
    let after = [
        scalar.min.to_word(),
        scalar.max.to_word(),
        scalar.value.to_word(),
        pos,
        neg,
    ];
    let before = if created {
        [U256::ZERO; 5]
    } else {
        [after[0], after[1], after[2], U256::ZERO, U256::ZERO]
    };
    let changed = before != after;
    let status = |word: U256| {
        if word.is_zero() {
            Status::Tag(Tag::Missing)
        } else {
            Status::Value(word)
        }
    };
    [
        slots.min,
        slots.max,
        slots.value,
        slots.pos_delta,
        slots.neg_delta,
    ]
    .into_iter()
    .zip(before.into_iter().zip(after))
    .map(|(slot, (before, after))| {
        let mut operations = Operations::default();
        if slot == slots.value {
            if changed {
                operations.deltas = 1.into();
            }
            if read {
                operations.reads = 1.into();
            }
        } else if before != after {
            operations.deltas = 1.into();
        }
        ExecutionOutput {
            id: job_id(global),
            key: Key::Storage(owner, slot),
            gas_used: 0,
            accumulated_gas: 0,
            data: Tracked {
                value: ValueSnapshots {
                    original: status(before),
                    current: status(after),
                },
                operations,
            },
        }
    })
    .collect()
}

/// Gives every record of a job the same ID coordinates and gas.
fn with_id(mut records: Vec<Record>, sequence: u64, job: u64, gas_used: u64) -> Vec<Record> {
    for record in &mut records {
        record.id.sequence = sequence;
        record.id.job = job;
        record.gas_used = gas_used;
    }
    records
}

fn record(
    global: u64,
    sequence: u64,
    job: u64,
    key: u64,
    gas_used: u64,
) -> ExecutionOutput<Key, Tracked<Status, Status>> {
    let mut operations = Operations::default();
    operations.reads = 1.into();
    operations.deltas = 1.into();
    ExecutionOutput {
        id: ID {
            block: 0,
            global,
            sequence,
            job,
            generation: 0,
        },
        key: Key::Block(key),
        gas_used,
        accumulated_gas: 0,
        data: Tracked {
            value: ValueSnapshots {
                original: Status::Tag(Tag::Stripped),
                current: Status::Tag(Tag::Stripped),
            },
            operations,
        },
    }
}

#[test]
fn reconstructs_sequences_and_counts_each_transaction_once() {
    for reverse in [false, true] {
        let mut records = vec![
            record(1, 0, 0, 1, 20),
            record(2, 0, 1, 100, 20),
            record(2, 0, 1, 200, 20),
            record(2, 0, 1, 201, 20),
            record(3, 0, 2, 3, 20),
            record(4, 1, 0, 100, 30),
            record(5, 1, 1, 5, 30),
            record(6, 1, 2, 6, 30),
        ];
        if reverse {
            records.reverse();
        }
        let mut checker = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
        for record in records {
            checker.import(vec![record]);
        }
        let report = checker.check();
        assert_eq!(
            accepted_ids(&report)
                .into_iter()
                .map(|id| id.global)
                .collect::<Vec<_>>(),
            vec![1, 4, 5, 6]
        );
        assert_eq!(report.len(), 6);
        assert_eq!(
            pairs(&report)
                .iter()
                .map(|(left, right)| (left.global, right.global))
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([(2, 4)])
        );
        assert!(checker.check().is_empty());
    }
}

#[test]
fn reports_every_conflicting_pair() {
    let mut checker = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
    checker.import(vec![
        record(1, 0, 0, 7, 1),
        record(2, 1, 0, 7, 10),
        record(3, 2, 0, 7, 2),
    ]);
    let report = checker.check();
    assert_eq!(
        pairs(&report)
            .iter()
            .map(|(left, right)| (left.global, right.global))
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([(1, 2), (1, 3), (2, 3)])
    );
    assert_eq!(
        accepted_ids(&report)
            .into_iter()
            .map(|id| id.global)
            .collect::<Vec<_>>(),
        vec![2]
    );
    assert_eq!(
        report[1]
            .conflicts
            .iter()
            .map(|(peer, _)| peer)
            .map(|id| id.global)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([1, 3])
    );
    assert!(!report[1].conflicts.is_empty());
}

#[test]
fn checks_numeric_bounds_across_multiple_imports() {
    let key = scalar_key(Namespace::U256, 7);
    let mut jobs = Vec::new();
    for (index, (delta, gas)) in [(1, 1), (6, 1), (7, 20), (8, 10)].into_iter().enumerate() {
        let id = index as u64 + 1;
        let mut scalar = Scalar::<U256>::new(U256::ZERO, U256::from(10)).unwrap();
        scalar.add_delta(&DeltaOp::Add(U256::from(delta))).unwrap();
        jobs.push(with_id(
            scalar_job(id, &key, &scalar, false, false),
            index as u64,
            0,
            gas,
        ));
    }
    let mut checker = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
    for job in jobs {
        checker.import(job);
    }
    let result = checker.check();
    assert_eq!(
        accepted_ids(&result)
            .into_iter()
            .map(|id| id.global)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(
        rejected_ids(&result)
            .into_iter()
            .map(|id| id.global)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([3, 4])
    );
}

/// Checks net sequence deltas and retains accepted prefixes when a bound is exceeded.
#[test]
fn numeric_checks_use_job_differences_and_independent_directions() {
    // Snapshots contain global ID, sequence, job, base value, and accumulated delta.
    let cases = [
        (
            "cumulative additions in job order",
            7,
            &[(30, 0, 0, 1, 2), (10, 0, 2, 1, 5), (20, 1, 0, 1, 1)][..],
            &[][..],
        ),
        (
            "cumulative subtractions",
            10,
            &[(1, 0, 0, 7, -2), (2, 0, 1, 7, -5), (3, 1, 0, 7, -2)][..],
            &[][..],
        ),
        (
            "returning to the starting value releases the contribution",
            10,
            &[(1, 0, 0, 5, 4), (2, 0, 1, 5, 0), (3, 1, 0, 5, -2)][..],
            &[][..],
        ),
        (
            "negative changes cannot cover an upper-bound failure",
            10,
            &[(1, 0, 0, 5, -5), (2, 1, 0, 5, 5), (3, 2, 0, 5, 5)][..],
            &[3][..],
        ),
        (
            "positive changes cannot cover a lower-bound failure",
            10,
            &[(1, 0, 0, 5, 5), (2, 1, 0, 5, -5), (3, 2, 0, 5, -5)][..],
            &[3][..],
        ),
        (
            "positive to negative accumulated delta",
            10,
            &[(1, 0, 0, 5, 2), (2, 0, 1, 5, -2), (3, 1, 0, 5, -2)][..],
            &[][..],
        ),
        (
            "negative to positive accumulated delta",
            10,
            &[(1, 0, 0, 5, -2), (2, 0, 1, 5, 2), (3, 1, 0, 5, 2)][..],
            &[][..],
        ),
        (
            "cutoff retains the accepted prefix's contribution",
            10,
            &[
                (1, 0, 0, 5, 2),
                (2, 0, 1, 5, 1),
                (3, 1, 0, 5, 3),
                (4, 1, 1, 5, 5),
                (5, 1, 2, 5, 0),
                (6, 2, 0, 5, 2),
            ][..],
            &[4, 5, 6][..],
        ),
        (
            "balance snapshots advance their base value",
            15,
            &[(1, 0, 0, 10, 2), (2, 0, 1, 12, 3), (3, 1, 0, 10, 1)][..],
            &[3][..],
        ),
        (
            "mixed changes fit independently",
            10,
            &[
                (1, 0, 0, 5, 2),
                (2, 0, 1, 5, 1),
                (3, 1, 0, 5, 1),
                (4, 1, 1, 5, -1),
            ][..],
            &[][..],
        ),
    ];

    for signed in [false, true] {
        for (name, upper, jobs, expected_rejected) in cases {
            let jobs: &[(u64, u64, u64, i64, i64)] = jobs;
            for reverse in [false, true] {
                let mut records = Vec::new();
                for &(global, sequence, job, base, accumulated) in jobs {
                    let delta = match accumulated.cmp(&0) {
                        std::cmp::Ordering::Greater => {
                            Some(DeltaOp::Add(U256::from(accumulated as u64)))
                        }
                        std::cmp::Ordering::Less => {
                            Some(DeltaOp::Sub(U256::from(accumulated.unsigned_abs())))
                        }
                        std::cmp::Ordering::Equal => None,
                    };
                    let job_records = if signed {
                        let scalar = Scalar::<I256> {
                            value: I256::unchecked_from(base),
                            delta,
                            min: I256::ZERO,
                            max: I256::unchecked_from(upper),
                        };
                        scalar_job(
                            global,
                            &scalar_key(Namespace::I256, 7),
                            &scalar,
                            false,
                            false,
                        )
                    } else {
                        let scalar = Scalar::<U256> {
                            value: U256::from(base as u64),
                            delta,
                            min: U256::ZERO,
                            max: U256::from(upper as u64),
                        };
                        scalar_job(
                            global,
                            &scalar_key(Namespace::U256, 7),
                            &scalar,
                            false,
                            false,
                        )
                    };
                    records.push(with_id(job_records, sequence, job, 100 - global));
                }

                if reverse {
                    records.reverse();
                }
                let mut checker = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
                for job in records {
                    checker.import(job);
                }
                let result = checker.check();
                assert_eq!(result.len(), jobs.len(), "{name}, signed {signed}");
                assert_eq!(
                    rejected_ids(&result)
                        .iter()
                        .map(|id| id.global)
                        .collect::<Vec<_>>(),
                    expected_rejected,
                    "{name}, signed {signed}, reverse {reverse}"
                );
                assert!(checker.check().is_empty());
            }
        }
    }
}

#[test]
fn clears_previous_generation_metadata() {
    let mut checker = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
    for generation in 0..2 {
        let mut records = vec![record(1, 0, 0, 1, 10), record(2, 1, 0, 2, 20)];
        for record in &mut records {
            record.id.generation = generation;
        }
        checker.import(records);
        let result = checker.check();
        assert_eq!(
            accepted_ids(&result)
                .into_iter()
                .map(|id| id.global)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(
            result
                .iter()
                .all(|verdict| verdict.id.generation == generation)
        );
    }
    assert!(checker.check().is_empty());
}

#[test]
fn orders_jobs_by_coordinates_and_preserves_all_key_records() {
    let mut checker = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
    checker.import(vec![record(10, 0, 2, 10, 30), record(30, 0, 0, 30, 10)]);
    checker.import(vec![
        record(20, 0, 1, 20, 20),
        record(20, 0, 1, 99, 20),
        record(40, 1, 0, 99, 15),
    ]);
    let report = checker.check();
    assert_eq!(report.len(), 4);
    assert!(
        pairs(&report)
            .iter()
            .any(|(left, right)| (left.global, right.global) == (20, 40))
    );
    assert_eq!(
        accepted_ids(&report)
            .into_iter()
            .map(|id| id.global)
            .collect::<Vec<_>>(),
        vec![10, 20, 30]
    );
}

#[test]
fn detection_order_ignores_accumulated_gas() {
    let mut first = record(3, 0, 0, 1, 10);
    first.accumulated_gas = 999;
    let mut later_generation = record(4, 0, 0, 0, 1);
    later_generation.id.generation = 1;
    let mut records = BTreeSet::from([
        later_generation,
        record(1, 0, 0, 2, 1),
        record(2, 1, 0, 1, 20),
        record(5, 2, 0, 1, 10),
        first,
    ]);
    assert_eq!(
        records
            .iter()
            .map(|record| record.id.global)
            .collect::<Vec<_>>(),
        vec![4, 3, 5, 2, 1]
    );
    assert!(!records.insert(record(3, 0, 0, 1, 10)));
}

type Record = ExecutionOutput<Key, Tracked<Status, Status>>;

/// The signed scalar the combined records add to.
fn combined_key() -> Key {
    scalar_key(Namespace::I256, 20)
}

/// Each job's records: a read and a removal of key 10, and two additions to a signed scalar
/// bounded by `[-5, 5]` whose sum breaks its upper bound.
fn combined_records() -> Vec<Vec<Record>> {
    let access = |global: u64, current: Tag, reads: u32, removes: u32| {
        let mut operations = Operations::default();
        operations.reads = reads.into();
        operations.removes = removes.into();
        ExecutionOutput {
            id: job_id(global),
            key: Key::Block(10),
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
    };
    let signed = Scalar::<I256>::new(I256::unchecked_from(-5), I256::unchecked_from(5)).unwrap();
    vec![
        vec![access(30, Tag::Stripped, 1, 0)],
        adding(&combined_key(), &signed, delta(4), 20, false, false),
        vec![access(11, Tag::Deleted, 0, 1)],
        adding(&combined_key(), &signed, delta(3), 5, false, false),
    ]
}

#[test]
fn a_removal_conflicts_with_a_write_whichever_comes_first() {
    let access = |global: u64, current: Tag, writes: u32, removes: u32| {
        let mut operations = Operations::default();
        operations.writes = writes.into();
        operations.removes = removes.into();
        ExecutionOutput {
            id: job_id(global),
            key: Key::Block(10),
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
    };
    for (writer, remover) in [(11, 30), (30, 11)] {
        let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
        detector.import(vec![access(writer, Tag::Stripped, 1, 0)]);
        detector.import(vec![access(remover, Tag::Deleted, 0, 1)]);
        let result = detector.check();
        assert_eq!(rejected_ids(&result).len(), 1, "writer {writer}");
    }
}

#[test]
fn writes_conflict_only_when_their_data_differs() {
    // A write of `data` to key 10; over a missing key it creates it.
    let write = |global: u64, original: Tag, data: u64| {
        let mut operations = Operations::default();
        operations.writes = 1.into();
        ExecutionOutput {
            id: job_id(global),
            key: Key::Block(10),
            gas_used: 0,
            accumulated_gas: 0,
            data: Tracked {
                value: ValueSnapshots {
                    original: Status::Tag(original),
                    current: Status::Value(U256::from(data)),
                },
                operations,
            },
        }
    };
    for original in [Tag::Stripped, Tag::Missing] {
        for (data, rejected) in [(5, 0), (6, 1)] {
            for (first, second) in [(11, 30), (30, 11)] {
                let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
                detector.import(vec![write(first, original, 5)]);
                detector.import(vec![write(second, original, data)]);
                let result = detector.check();
                let case = format!("{original:?}, data {data}, first {first}");
                assert_eq!(rejected_ids(&result).len(), rejected, "{case}");
            }
        }
    }
}

/// Set 7's slot `layout` of `id` in owner 1's storage.
fn set_key(layout: set::Layout, id: [u8; 16]) -> Key {
    Key::Storage(
        Address::with_last_byte(1),
        set::KeyCodec::encode([0, 7, 7, 7, 7, 7, 7], layout, id),
    )
}

/// Job `global`'s record on `key`, with the operations `operations` sets.
fn set_access(global: u64, key: Key, operations: impl FnOnce(&mut Operations)) -> Record {
    let mut counts = Operations::default();
    operations(&mut counts);
    ExecutionOutput {
        id: job_id(global),
        key,
        gas_used: 0,
        accumulated_gas: 0,
        data: Tracked {
            value: ValueSnapshots {
                original: Status::Tag(Tag::Stripped),
                current: Status::Tag(Tag::Stripped),
            },
            operations: counts,
        },
    }
}

/// Job `global`'s prune of set 7: its removal of the set's `Committed` key.
fn prune(global: u64) -> Record {
    let committed = set_key(
        set::Layout::Persistent(set::layout::Persistent::Committed),
        [0; 16],
    );
    set_access(global, committed, |operations| {
        operations.removes = 1.into()
    })
}

#[test]
fn a_conflict_free_sets_accesses_never_conflict() {
    // A read and a write of the same span, in a Set whose conflicts are possible and in a free one.
    let span = set::Layout::Persistent(set::layout::Persistent::Span);
    for (conflicts, rejected) in [(set::Conflicts::Possible, 1), (set::Conflicts::Free, 0)] {
        let key = Key::Storage(
            Address::with_last_byte(1),
            set::KeyCodec::encode([conflicts as u8, 7, 7, 7, 7, 7, 7], span, [0; 16]),
        );
        let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
        detector.import(vec![set_access(11, key.clone(), |operations| {
            operations.reads = 1.into()
        })]);
        detector.import(vec![set_access(30, key, |operations| {
            operations.writes = 1.into()
        })]);
        assert_eq!(
            rejected_ids(&detector.check()).len(),
            rejected,
            "{conflicts:?}"
        );
    }
}

#[test]
fn a_prune_conflicts_with_reads_writes_and_checks_of_committed_values() {
    use set::layout::{Cached, Persistent};
    let covered = [
        set::Layout::Cached(Cached::Position),
        set::Layout::Cached(Cached::Index),
        set::Layout::Persistent(Persistent::Node),
    ];
    let accesses: [fn(&mut Operations); 3] = [
        |operations| operations.reads = 1.into(),
        |operations| operations.writes = 1.into(),
        |operations| operations.existence_checks = 1.into(),
    ];
    for layout in covered {
        for (access, operation) in accesses.iter().enumerate() {
            for (pruner, other) in [(11, 30), (30, 11)] {
                let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
                detector.import(vec![prune(pruner)]);
                detector.import(vec![set_access(other, set_key(layout, [1; 16]), operation)]);
                let result = detector.check();
                let case = format!("{layout:?}, access {access}, pruner {pruner}");
                assert_eq!(rejected_ids(&result).len(), 1, "{case}");
            }
        }
    }
}

#[test]
fn a_prune_leaves_other_prunes_removals_secondary_and_pending_keys_and_other_sets_alone() {
    use set::layout::{Cached, Pending, Persistent};
    let position = set_key(set::Layout::Cached(Cached::Position), [1; 16]);
    let read = |layout| {
        set_access(30, set_key(layout, [0; 16]), |operations| {
            operations.reads = 1.into()
        })
    };
    let others = [
        prune(30),
        set_access(30, position, |operations| operations.removes = 1.into()),
        read(set::Layout::Persistent(Persistent::Head)),
        read(set::Layout::Persistent(Persistent::Tail)),
        read(set::Layout::Cached(Cached::Indexed)),
        read(set::Layout::Cached(Cached::Holes)),
        read(set::Layout::Cached(Cached::FirstRemoved)),
        set_access(
            30,
            set_key(set::Layout::Pending(Pending::Added), [1; 16]),
            |operations| operations.reads = 1.into(),
        ),
        set_access(
            30,
            Key::Storage(
                Address::with_last_byte(1),
                set::KeyCodec::encode(
                    [0, 8, 8, 8, 8, 8, 8],
                    set::Layout::Cached(Cached::Position),
                    [1; 16],
                ),
            ),
            |operations| operations.reads = 1.into(),
        ),
    ];
    for other in others {
        let case = format!("{:?}", other.key);
        let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
        detector.import(vec![prune(11), other]);
        assert!(rejected_ids(&detector.check()).is_empty(), "{case}");
    }
}

#[test]
fn a_pruners_own_record_on_a_covered_key_takes_its_removal() {
    let position = set_key(set::Layout::Cached(set::layout::Cached::Position), [1; 16]);
    let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
    detector.import(vec![prune(11), set_access(11, position.clone(), |_| {})]);
    detector.import(vec![set_access(30, position.clone(), |operations| {
        operations.reads = 1.into()
    })]);
    let result = detector.check();
    assert_eq!(rejected_ids(&result).len(), 1);
    // The expansion state is spent: the next batch's reader meets no prune of the pruner's.
    detector.import(vec![set_access(11, Key::Block(5), |operations| {
        operations.reads = 1.into()
    })]);
    detector.import(vec![set_access(30, position, |operations| {
        operations.reads = 1.into()
    })]);
    assert!(rejected_ids(&detector.check()).is_empty());
}

#[test]
fn combines_access_and_numeric_rejections_sorted_by_transaction_id() {
    for reverse_import in [false, true] {
        let mut records = combined_records();
        if reverse_import {
            records.reverse();
        }
        let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
        for job in records {
            detector.import(job);
        }
        let result = detector.check();
        assert_eq!(
            rejected_ids(&result)
                .iter()
                .map(|id| id.global)
                .collect::<Vec<_>>(),
            vec![20, 30]
        );
        assert_eq!(result[2].decision, CommitDecision::Rejected);
        let CommitVerdict { conflicts, .. } = &result[2];
        assert_eq!(
            conflicts
                .iter()
                .map(|(peer, _)| peer)
                .map(|id| id.global)
                .collect::<Vec<_>>(),
            vec![5]
        );
        assert!(matches!(
            conflicts.as_slice(),
            [(
                _,
                Reason::NumericError(
                    key,
                    crdt::Error::I256(NumericError::UpperBound(_))
                )
            )] if *key == combined_key()
        ));
        assert_eq!(result[3].decision, CommitDecision::Rejected);
        let CommitVerdict { conflicts, .. } = &result[3];
        assert_eq!(
            conflicts
                .iter()
                .map(|(peer, _)| peer)
                .map(|id| id.global)
                .collect::<Vec<_>>(),
            vec![11]
        );
        assert!(matches!(
            conflicts.as_slice(),
            [(
                _,
                Reason::AccessConflict(Key::Block(10), AccessConflict::RemoveConflict(_))
            )]
        ));
    }
}

#[test]
fn verdict_helpers_preserve_full_job_ids() {
    let mut records: Vec<_> = combined_records().into_iter().flatten().collect();
    for record in &mut records {
        record.id.block = 42;
        record.id.generation = 7;
    }
    let ids: std::collections::BTreeMap<_, _> = records
        .iter()
        .map(|record| (record.id.global, record.id))
        .collect();
    let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
    detector.import(records);
    let result = detector.check();
    assert_eq!(accepted_ids(&result), vec![ids[&5], ids[&11]]);
    assert_eq!(rejected_ids(&result), vec![ids[&20], ids[&30]]);
    assert!(
        result
            .iter()
            .all(|verdict| verdict.id.block == 42 && verdict.id.generation == 7)
    );
    let empty = Vec::<CommitVerdict<Key>>::new();
    assert!(accepted_ids(&empty).is_empty());
    assert!(rejected_ids(&empty).is_empty());
}

#[test]
fn preserves_access_and_numeric_reasons_for_the_same_job() {
    let key = scalar_key(Namespace::I256, 7);
    let value = Scalar::<I256>::new(I256::unchecked_from(-5), I256::unchecked_from(5)).unwrap();
    let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
    detector.import(adding(&key, &value, delta(4), 2, false, true));
    detector.import(adding(&key, &value, delta(3), 1, false, false));
    let result = detector.check();
    assert_eq!(
        accepted_ids(&result)
            .iter()
            .map(|id| id.global)
            .collect::<Vec<_>>(),
        vec![1]
    );
    assert_eq!(result[1].decision, CommitDecision::Rejected);
    let CommitVerdict { conflicts, .. } = &result[1];
    assert_eq!(
        conflicts
            .iter()
            .map(|(peer, _)| peer)
            .map(|id| id.global)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([1])
    );
    assert_eq!(conflicts.len(), 2);
    assert!(conflicts.iter().any(|(_, reason)| matches!(
        reason,
        Reason::AccessConflict(conflicting, AccessConflict::ReadConflict(_)) if *conflicting == key
    )));
    assert!(conflicts.iter().any(|(_, reason)| matches!(
        reason,
        Reason::NumericError(conflicting, crdt::Error::I256(NumericError::UpperBound(_)))
            if *conflicting == key
    )));
}

#[test]
fn single_sequence_is_accepted_without_checks_and_consumes_the_batch() {
    let signed = scalar_key(Namespace::I256, 7);
    let unsigned = scalar_key(Namespace::U256, 7);
    for (first, second) in [
        (
            adding(
                &signed,
                &Scalar::<I256>::default(),
                DeltaOp::Add(U256::MAX >> 1),
                9,
                false,
                false,
            ),
            adding(
                &signed,
                &Scalar::<I256>::default(),
                delta(1),
                3,
                false,
                false,
            ),
        ),
        (
            adding(
                &unsigned,
                &Scalar::<U256>::default(),
                DeltaOp::Add(U256::MAX),
                9,
                false,
                false,
            ),
            adding(
                &unsigned,
                &Scalar::<U256>::default(),
                delta(1),
                3,
                false,
                false,
            ),
        ),
    ] {
        let first = with_id(first, 0, 0, 0);
        let second = with_id(second, 0, 1, 0);
        let ids = vec![second[0].id, first[0].id];
        let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
        detector.import(first.into_iter().chain(second).collect());
        let verdicts = detector.check();
        assert_eq!(accepted_ids(&verdicts), ids);
        assert!(verdicts.iter().all(|verdict| verdict.conflicts.is_empty()));
        assert!(detector.check().is_empty());

        detector.import(combined_records().into_iter().flatten().collect());
        let verdicts = detector.check();
        assert_eq!(
            rejected_ids(&verdicts)
                .iter()
                .map(|id| id.global)
                .collect::<Vec<_>>(),
            vec![20, 30]
        );
        assert!(detector.check().is_empty());
    }
}

#[test]
fn consumes_both_stages_and_accepts_a_fresh_batch() {
    let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
    assert!(detector.check().is_empty());
    for _ in 0..2 {
        detector.import(combined_records().into_iter().flatten().collect());
        let result = detector.check();
        assert_eq!(
            rejected_ids(&result)
                .iter()
                .map(|id| id.global)
                .collect::<Vec<_>>(),
            vec![20, 30]
        );
        assert!(detector.check().is_empty());
    }
}
#[test]
fn numeric_reads_remain_visible_to_access_detection() {
    /// A read of a scalar of `namespace` (job 1) and an addition to it (job 2).
    fn reader_and_writer<T: abi::Codec>(
        namespace: Namespace,
        delta: DeltaOp<T::Magnitude>,
    ) -> (Key, Vec<Record>, Vec<Record>)
    where
        T::Magnitude: abi::Codec,
    {
        let key = scalar_key(namespace, 7);
        let value = Scalar::<T>::default();
        let reader = scalar_job(1, &key, &value, false, true);
        let writer = adding(&key, &value, delta, 2, false, false);
        (key, reader, writer)
    }

    for (key, reader, writer) in [
        reader_and_writer::<I256>(Namespace::I256, delta(1)),
        reader_and_writer::<U256>(Namespace::U256, delta(1)),
        reader_and_writer::<u64>(Namespace::U64, DeltaOp::Add(1)),
    ] {
        let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
        detector.import(writer);
        detector.import(reader);
        let result = detector.check();
        assert_eq!(
            rejected_ids(&result)
                .iter()
                .map(|id| id.global)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(result[1].decision, CommitDecision::Rejected);
        let CommitVerdict { conflicts, .. } = &result[1];
        assert_eq!(
            conflicts
                .iter()
                .map(|(peer, _)| peer)
                .map(|id| id.global)
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert!(matches!(
            conflicts.as_slice(),
            [(
                _,
                Reason::AccessConflict(conflicting, AccessConflict::ReadConflict(_))
            )] if *conflicting == key
        ));
    }
}

#[test]
fn numeric_overflow_and_underflow_reach_the_checker_for_every_numeric_type() {
    /// Two additions to a scalar of `namespace` holding `value`: jobs 1 and 2.
    fn pair<T: abi::Codec>(
        namespace: Namespace,
        value: T,
        first: DeltaOp<T::Magnitude>,
        second: DeltaOp<T::Magnitude>,
    ) -> (Key, Vec<Record>, Vec<Record>)
    where
        T::Magnitude: abi::Codec,
    {
        let key = scalar_key(namespace, 7);
        let value = Scalar::<T> {
            value,
            ..Default::default()
        };
        let first = adding(&key, &value, first, 1, false, false);
        let second = adding(&key, &value, second, 2, false, false);
        (key, first, second)
    }

    for ((key, first, second), underflow) in [
        (
            pair::<I256>(
                Namespace::I256,
                I256::ZERO,
                delta(1),
                DeltaOp::Add(U256::MAX >> 1),
            ),
            false,
        ),
        (
            pair::<I256>(
                Namespace::I256,
                I256::ZERO,
                DeltaOp::Sub((U256::from(1) << 255) - U256::from(1)),
                delta(-2),
            ),
            true,
        ),
        (
            pair::<U256>(
                Namespace::U256,
                U256::ZERO,
                delta(1),
                DeltaOp::Add(U256::MAX),
            ),
            false,
        ),
        (
            pair::<U256>(Namespace::U256, U256::from(10), delta(-6), delta(-5)),
            true,
        ),
        (
            pair::<u64>(Namespace::U64, 0, DeltaOp::Add(1), DeltaOp::Add(u64::MAX)),
            false,
        ),
        (
            pair::<u64>(Namespace::U64, 10, DeltaOp::Sub(6), DeltaOp::Sub(5)),
            true,
        ),
    ] {
        let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
        detector.import(second);
        detector.import(first);
        let result = detector.check();
        assert_eq!(
            rejected_ids(&result)
                .iter()
                .map(|id| id.global)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(result[1].decision, CommitDecision::Rejected);
        let CommitVerdict { conflicts, .. } = &result[1];
        if underflow {
            assert!(matches!(
                &conflicts[0].1,
                Reason::NumericError(
                    conflicting,
                    crdt::Error::I256(NumericError::Underflow(_))
                        | crdt::Error::U256(NumericError::Underflow(_))
                        | crdt::Error::U64(NumericError::Underflow(_))
                ) if *conflicting == key
            ));
        } else {
            assert!(matches!(
                &conflicts[0].1,
                Reason::NumericError(
                    conflicting,
                    crdt::Error::I256(NumericError::Overflow(_))
                        | crdt::Error::U256(NumericError::Overflow(_))
                        | crdt::Error::U64(NumericError::Overflow(_))
                ) if *conflicting == key
            ));
        }
    }
}

#[test]
fn accepts_conflict_free_jobs_across_imports() {
    let mut checker = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
    checker.import(vec![record(1, 0, 0, 10, 5)]);
    checker.import(vec![
        record(2, 0, 1, 20, 7),
        record(2, 0, 1, 21, 7),
        record(3, 1, 0, 30, 9),
    ]);
    let result = checker.check();
    assert_eq!(
        accepted_ids(&result)
            .into_iter()
            .map(|id| id.global)
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert!(
        result
            .iter()
            .all(|verdict| verdict.decision == CommitDecision::Accepted)
    );
    assert!(
        rejected_ids(&result)
            .into_iter()
            .map(|id| id.global)
            .collect::<Vec<_>>()
            .is_empty()
    );
    assert!(checker.check().is_empty());
}

#[test]
fn keeps_expensive_suffixes_and_separates_generations() {
    for reverse in [false, true] {
        let mut later_generation = record(70, 0, 2, 70, 1);
        later_generation.id.generation = 1;
        let mut records = vec![
            record(50, 0, 0, 50, 5),
            record(5, 0, 1, 7, 30),
            record(1, 0, 2, 1, 1),
            record(90, 0, 3, 8, 40),
            record(100, 1, 0, 7, 20),
            record(101, 2, 0, 8, 10),
            later_generation,
        ];
        if reverse {
            records.reverse();
        }
        let mut checker = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
        checker.import(records);
        let result = checker.check();
        assert_eq!(
            accepted_ids(&result)
                .into_iter()
                .map(|id| id.global)
                .collect::<Vec<_>>(),
            vec![1, 5, 50, 70, 90]
        );
        assert_eq!(
            rejected_ids(&result)
                .into_iter()
                .map(|id| id.global)
                .collect::<Vec<_>>(),
            vec![100, 101]
        );
    }
}

#[test]
fn rolling_back_one_job_preserves_its_nonconflicting_peers() {
    for reverse in [false, true] {
        let mut records = vec![
            record(1, 0, 0, 7, 5),
            record(1, 0, 0, 8, 5),
            record(2, 1, 0, 7, 10),
            record(3, 2, 0, 8, 20),
        ];
        if reverse {
            records.reverse();
        }
        let mut checker = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
        for record in records {
            checker.import(vec![record]);
        }
        let result = checker.check();
        assert_eq!(
            accepted_ids(&result)
                .into_iter()
                .map(|id| id.global)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert_eq!(
            pairs(&result)
                .iter()
                .map(|(a, b)| (a.global, b.global))
                .collect::<Vec<_>>(),
            vec![(1, 2), (1, 3)]
        );
        assert_eq!(
            rejected_ids(&result)
                .into_iter()
                .map(|id| id.global)
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(result[0].decision, CommitDecision::Rejected);
        let CommitVerdict { conflicts, .. } = &result[0];
        assert_eq!(
            conflicts
                .iter()
                .map(|(peer, _)| peer)
                .map(|id| id.global)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([2, 3])
        );
        assert_eq!(
            conflicts
                .iter()
                .filter_map(|(_, reason)| match reason {
                    Reason::AccessConflict(key, _) | Reason::NumericError(key, _) =>
                        Some(key.clone()),
                    _ => None,
                })
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([Key::Block(7), Key::Block(8)])
        );
        assert!(
            result[1..]
                .iter()
                .all(|verdict| verdict.decision == CommitDecision::Accepted)
        );
        assert!(checker.check().is_empty());
    }
}

#[test]
fn rejected_jobs_preserve_their_direct_conflicts() {
    let mut records = vec![
        record(1, 0, 0, 1, 10),
        record(2, 0, 1, 7, 5),
        record(3, 0, 2, 8, 1),
        record(4, 1, 0, 7, 100),
        record(5, 2, 0, 8, 100),
    ];
    for record in &mut records {
        record.id.block = 42;
        record.id.generation = 7;
    }
    let rejected = records[1].id;
    let dependent = records[2].id;
    let peer = records[3].id;
    let dependent_peer = records[4].id;
    let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
    detector.import(records);
    let result = detector.check();
    assert_eq!(rejected_ids(&result), vec![rejected, dependent]);
    assert_eq!(result[1].decision, CommitDecision::Rejected);
    assert!(
        result[1]
            .conflicts
            .iter()
            .any(|(related, reason)| *related == peer
                && matches!(reason, Reason::AccessConflict(Key::Block(7), _)))
    );
    assert_eq!(result[2].decision, CommitDecision::Rejected);
    assert!(
        result[2]
            .conflicts
            .iter()
            .all(|(_, reason)| !matches!(reason, Reason::Dependency(_)))
    );
    assert!(
        result[2]
            .conflicts
            .iter()
            .any(|(related, reason)| *related == dependent_peer
                && matches!(reason, Reason::AccessConflict(Key::Block(8), _)))
    );
    assert_eq!(
        pairs(&result),
        BTreeSet::from([(rejected, peer), (dependent, dependent_peer)])
    );
}

/// Imports `records` into a fresh detector and returns its verdicts.
fn verdicts_of(records: Vec<Record>) -> Vec<CommitVerdict<Key>> {
    let mut detector = ConflictDetector::new(vec![Box::new(set::Expansion::new())]);
    detector.import(records);
    detector.check()
}

/// Whether any verdict carries a creation conflict on `key`.
fn has_creation_conflict(verdicts: &[CommitVerdict<Key>], key: &Key) -> bool {
    verdicts.iter().any(|verdict| {
        verdict.conflicts.iter().any(|(_, reason)| {
            matches!(reason, Reason::AccessConflict(conflicting, AccessConflict::CreationConflict(_)) if conflicting == key)
        })
    })
}

/// Two sequences create the same scalar and only add deltas to it: the bases agree, so both land
/// whatever the deltas.
#[test]
fn concurrent_deltas_to_a_new_scalar_do_not_conflict() {
    let unsigned = scalar_key(Namespace::U256, 7);
    let signed = scalar_key(Namespace::I256, 7);
    for (first, second) in [
        (
            adding(
                &unsigned,
                &Scalar::<U256>::default(),
                delta(3),
                1,
                true,
                false,
            ),
            adding(
                &unsigned,
                &Scalar::<U256>::default(),
                delta(5),
                2,
                true,
                false,
            ),
        ),
        (
            adding(
                &signed,
                &Scalar::<I256>::default(),
                delta(3),
                1,
                true,
                false,
            ),
            adding(
                &signed,
                &Scalar::<I256>::default(),
                delta(-5),
                2,
                true,
                false,
            ),
        ),
    ] {
        assert!(first.iter().any(|record| record.data.is_newly_created()));
        assert!(second.iter().any(|record| record.data.is_newly_created()));

        let verdicts = verdicts_of(first.into_iter().chain(second).collect());

        assert!(rejected_ids(&verdicts).is_empty());
        assert!(verdicts.iter().all(|verdict| verdict.conflicts.is_empty()));
    }
}

/// Two sequences create the same scalar with different bounds: the bases disagree, so one is
/// rejected even though both only add deltas.
#[test]
fn new_scalars_with_different_bounds_conflict() {
    let key = scalar_key(Namespace::U256, 7);
    let created = |max: u64, id: u64| {
        let scalar = Scalar::<U256>::new(U256::ZERO, U256::from(max)).unwrap();
        adding(&key, &scalar, delta(3), id, true, false)
    };

    let verdicts = verdicts_of(
        [created(100, 1), created(200, 2)]
            .into_iter()
            .flatten()
            .collect(),
    );

    assert_eq!(rejected_ids(&verdicts).len(), 1);
    assert!(has_creation_conflict(&verdicts, &max_key(&key)));
}

/// Two sequences create the same scalar with different values and add the same delta: the bases
/// disagree, so one is rejected.
#[test]
fn new_scalars_with_different_values_conflict() {
    let key = scalar_key(Namespace::U256, 7);
    let created = |value: u64, id: u64| {
        let scalar =
            Scalar::<U256>::with_delta(U256::from(value), DeltaOp::Add(U256::ZERO)).unwrap();
        adding(&key, &scalar, delta(1), id, true, false)
    };

    let verdicts = verdicts_of(
        [created(3, 1), created(5, 2)]
            .into_iter()
            .flatten()
            .collect(),
    );

    assert_eq!(rejected_ids(&verdicts).len(), 1);
    assert!(has_creation_conflict(&verdicts, &key));
}

/// Two sequences create the same delta key with different values: a delta key's values don't
/// matter, so both land.
#[test]
fn new_delta_key_values_do_not_conflict() {
    let balance = Key::balance(Address::repeat_byte(1));
    // A new account's balance, as a job result exports it.
    let created = |value: u64, id: u64| {
        let mut operations = Operations::default();
        operations.deltas = 1.into();
        ExecutionOutput {
            id: job_id(id),
            key: balance.clone(),
            gas_used: 0,
            accumulated_gas: 0,
            data: Tracked {
                value: ValueSnapshots {
                    original: Status::Tag(Tag::Missing),
                    current: Status::Value(U256::from(value)),
                },
                operations,
            },
        }
    };

    let verdicts = verdicts_of(vec![created(3, 1), created(5, 2)]);

    assert!(rejected_ids(&verdicts).is_empty());
    assert!(!has_creation_conflict(&verdicts, &balance));
}

/// A read of a scalar another sequence creates still conflicts, even when the bases agree.
#[test]
fn reading_a_concurrently_created_scalar_conflicts() {
    let key = scalar_key(Namespace::U256, 7);
    let value = Scalar::<U256>::default();
    let reader = adding(&key, &value, delta(3), 1, true, true);
    let adder = adding(&key, &value, delta(5), 2, true, false);

    let verdicts = verdicts_of([reader, adder].into_iter().flatten().collect());

    assert_eq!(rejected_ids(&verdicts).len(), 1);
}

/// A read of an existing slot conflicts with another sequence's overwrite of it, whichever comes
/// first.
#[test]
fn reading_a_slot_another_sequence_overwrites_conflicts() {
    let access = |id: u64, reads: u32, writes: u32| {
        let mut operations = crate::crdt::state::op::Operations::default();
        operations.reads = reads.into();
        operations.writes = writes.into();
        ExecutionOutput {
            id: ID {
                sequence: id,
                ..ID::new(0, id)
            },
            key: Key::Block(7),
            gas_used: 0,
            accumulated_gas: 0,
            data: Tracked {
                value: ValueSnapshots {
                    original: Status::Tag(Tag::Stripped),
                    current: Status::Tag(Tag::Stripped),
                },
                operations,
            },
        }
    };

    for (reader, writer) in [(1, 2), (2, 1)] {
        let verdicts = verdicts_of(vec![access(reader, 1, 0), access(writer, 0, 1)]);

        assert_eq!(rejected_ids(&verdicts).len(), 1);
    }
}

/// The records of sequence `id` adding `delta` to the scalar `value` at `key`; `created` makes the
/// scalar new in this batch, otherwise it already exists. `read` also reads it.
fn adding<T: abi::Codec>(
    key: &Key,
    value: &Scalar<T>,
    delta: DeltaOp<T::Magnitude>,
    id: u64,
    created: bool,
    read: bool,
) -> Vec<Record>
where
    T::Magnitude: abi::Codec,
{
    let mut value = value.clone();
    value.add_delta(&delta).unwrap();
    scalar_job(id, key, &value, created, read)
}

/// The rejected globals, whether any access conflict was reported, and each verdict's numeric
/// error; a verdict lists its error once per contributing peer, so it is taken once.
fn outcome(verdicts: &[CommitVerdict<Key>]) -> (Vec<u64>, bool, Vec<&crdt::Error>) {
    let rejected = rejected_ids(verdicts).iter().map(|id| id.global).collect();
    let access = verdicts.iter().any(|verdict| {
        verdict
            .conflicts
            .iter()
            .any(|(_, reason)| matches!(reason, Reason::AccessConflict(_, _)))
    });
    let numeric = verdicts
        .iter()
        .filter_map(|verdict| {
            verdict
                .conflicts
                .iter()
                .find_map(|(_, reason)| match reason {
                    Reason::NumericError(_, error) => Some(error),
                    _ => None,
                })
        })
        .collect();
    (rejected, access, numeric)
}

/// A delta of `amount` to a `U256` or `I256` scalar; a negative `amount` subtracts.
fn delta(amount: i64) -> DeltaOp<U256> {
    let magnitude = U256::from(amount.unsigned_abs());
    if amount < 0 {
        DeltaOp::Sub(magnitude)
    } else {
        DeltaOp::Add(magnitude)
    }
}

/// The records of one sequence each adding its amount to a scalar at key 7: a `U256` one bounded
/// by `[0, 10]`, or with `signed` an `I256` one bounded by `[-5, 5]`.
fn additions(signed: bool, amounts: &[i64], created: bool) -> Vec<Record> {
    let records = amounts.iter().enumerate().map(|(index, amount)| {
        let id = index as u64 + 1;
        if signed {
            let value =
                Scalar::<I256>::new(I256::unchecked_from(-5), I256::unchecked_from(5)).unwrap();
            adding(
                &scalar_key(Namespace::I256, 7),
                &value,
                delta(*amount),
                id,
                created,
                false,
            )
        } else {
            let value = Scalar::<U256>::new(U256::ZERO, U256::from(10)).unwrap();
            adding(
                &scalar_key(Namespace::U256, 7),
                &value,
                delta(*amount),
                id,
                created,
                false,
            )
        }
    });
    records.flatten().collect()
}

/// Accesses that commute but whose sum reaches or breaks the bounds, for a new and an existing
/// scalar: only the bounds decide, and the first sequence to break them is the one rejected.
#[test]
fn commuting_deltas_are_rejected_only_by_the_bounds() {
    let upper = |error: &crdt::Error| {
        matches!(
            error,
            crdt::Error::U256(NumericError::UpperBound(_))
                | crdt::Error::I256(NumericError::UpperBound(_))
        )
    };
    let lower =
        |error: &crdt::Error| matches!(error, crdt::Error::I256(NumericError::LowerBound(_)));
    // (name, signed, amounts by sequence, rejected sequences, upper errors, lower errors)
    let cases: [(&str, bool, &[i64], Vec<u64>, usize, usize); 7] = [
        (
            "sum exactly at the upper bound",
            false,
            &[5, 5],
            vec![],
            0,
            0,
        ),
        ("sum above the upper bound", false, &[6, 6], vec![2], 1, 0),
        (
            "third delta breaks the upper bound",
            false,
            &[4, 4, 4],
            vec![3],
            1,
            0,
        ),
        (
            "sum exactly at the lower bound",
            true,
            &[-2, -3],
            vec![],
            0,
            0,
        ),
        ("sum below the lower bound", true, &[-3, -3], vec![2], 0, 1),
        (
            "opposite deltas each within a bound",
            true,
            &[5, -5],
            vec![],
            0,
            0,
        ),
        (
            "both bounds broken",
            true,
            &[3, 3, -3, -3],
            vec![2, 4],
            1,
            1,
        ),
    ];

    for created in [true, false] {
        for (name, signed, amounts, rejected, uppers, lowers) in &cases {
            let verdicts = verdicts_of(additions(*signed, amounts, created));
            let (actual, access, numeric) = outcome(&verdicts);

            assert_eq!(&actual, rejected, "{name}, created {created}");
            assert!(!access, "{name}, created {created}: the deltas commute");
            assert_eq!(
                numeric.iter().filter(|error| upper(error)).count(),
                *uppers,
                "{name}, created {created}"
            );
            assert_eq!(
                numeric.iter().filter(|error| lower(error)).count(),
                *lowers,
                "{name}, created {created}"
            );
        }
    }
}

/// An uninitialized scalar (value 0 outside its bounds, as `init` leaves it) takes deltas that land
/// within the bounds; the side they don't move isn't checked against the base, and the side they
/// move still rejects the sum past its bound.
#[test]
fn deltas_to_an_uninitialized_scalar_are_checked_only_on_the_side_they_move() {
    // Below its minimum: additions initialize it.
    let unsigned = Scalar::<U256> {
        min: U256::from(50),
        max: U256::from(80),
        ..Default::default()
    };
    // Above its maximum: subtractions initialize it.
    let signed = Scalar::<I256> {
        min: I256::unchecked_from(-10),
        max: I256::unchecked_from(-5),
        ..Default::default()
    };
    // Each sequence adds its amount to the scalar at key 7.
    let records = |amounts: &[i64], created: bool| -> Vec<Record> {
        let records = amounts.iter().enumerate().map(|(index, amount)| {
            let id = index as u64 + 1;
            if *amount < 0 {
                adding(
                    &scalar_key(Namespace::I256, 7),
                    &signed,
                    delta(*amount),
                    id,
                    created,
                    false,
                )
            } else {
                adding(
                    &scalar_key(Namespace::U256, 7),
                    &unsigned,
                    delta(*amount),
                    id,
                    created,
                    false,
                )
            }
        });
        records.flatten().collect()
    };
    // (name, amounts by sequence, rejected sequences)
    let cases: [(&str, &[i64], Vec<u64>); 4] = [
        ("one addition", &[70], vec![]),
        ("additions past the maximum", &[70, 70], vec![2]),
        ("one subtraction", &[-7], vec![]),
        ("subtractions past the minimum", &[-7, -7], vec![2]),
    ];

    for created in [true, false] {
        for (name, amounts, rejected) in &cases {
            let (actual, access, _) = outcome(&verdicts_of(records(amounts, created)));

            assert_eq!(&actual, rejected, "{name}, created {created}");
            assert!(!access, "{name}, created {created}: the deltas commute");
        }
    }
}

/// An access conflict within the bounds: the read rejects one side and no numeric error is
/// reported, for a new and an existing scalar.
#[test]
fn a_read_conflict_within_the_bounds_rejects_one_side() {
    let key = scalar_key(Namespace::U256, 7);
    let value = Scalar::<U256>::new(U256::ZERO, U256::from(10)).unwrap();
    for created in [true, false] {
        let verdicts = verdicts_of(
            [
                adding(&key, &value, delta(2), 1, created, true),
                adding(&key, &value, delta(3), 2, created, false),
            ]
            .into_iter()
            .flatten()
            .collect(),
        );
        let (rejected, access, numeric) = outcome(&verdicts);

        assert_eq!(rejected.len(), 1, "created {created}");
        assert!(access, "created {created}");
        assert!(numeric.is_empty(), "created {created}");
    }
}

/// An access conflict and a broken bound between the same two sequences: rejecting the later one
/// settles both, for a new and an existing scalar, whichever side reads.
#[test]
fn a_read_conflict_and_a_broken_bound_reject_one_side() {
    let key = scalar_key(Namespace::U256, 7);
    let value = Scalar::<U256>::new(U256::ZERO, U256::from(10)).unwrap();
    for created in [true, false] {
        for reader in [1, 2] {
            let verdicts = verdicts_of(
                [
                    adding(&key, &value, delta(6), 1, created, reader == 1),
                    adding(&key, &value, delta(6), 2, created, reader == 2),
                ]
                .into_iter()
                .flatten()
                .collect(),
            );
            let (rejected, access, numeric) = outcome(&verdicts);

            assert_eq!(rejected, vec![2], "created {created}, reader {reader}");
            assert!(access, "created {created}, reader {reader}");
            assert_eq!(numeric.len(), 1, "created {created}, reader {reader}");
        }
    }
}

/// New scalars with different bounds whose sum also breaks the first one's bound: the creation
/// conflict and the numeric error both land on the later sequence, which alone is rejected.
#[test]
fn a_creation_conflict_and_a_broken_bound_reject_one_side() {
    let key = scalar_key(Namespace::U256, 7);
    let created = |max: u64, id: u64| {
        let value = Scalar::<U256>::new(U256::ZERO, U256::from(max)).unwrap();
        adding(&key, &value, delta(6), id, true, false)
    };

    let verdicts = verdicts_of(
        [created(10, 1), created(20, 2)]
            .into_iter()
            .flatten()
            .collect(),
    );
    let (rejected, access, numeric) = outcome(&verdicts);

    assert_eq!(rejected, vec![2]);
    assert!(access && has_creation_conflict(&verdicts, &max_key(&key)));
    assert_eq!(numeric.len(), 1);
}

/// The ID of the job with global index `global`, in a sequence of its own.
fn job_id(global: u64) -> ID {
    ID {
        sequence: global,
        ..ID::new(0, global)
    }
}
