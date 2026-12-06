use crate::crdt;
use crate::crdt::state::NumericError;
use crate::store::key::Key;
use crate::{
    crdt::{
        Crdt, Scalar,
        state::{
            CrdtDelta, CrdtValue, DeltaOp, Status, Tracked, status::Tag, value::ValueSnapshots,
        },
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

pub(super) fn transition(
    global: u64,
    key: u64,
    data: Tracked<CrdtValue<'static>, CrdtValue<'static>>,
) -> ExecutionOutput<Key, Tracked<Status, Status>> {
    let snapshots = crate::crdt::state::status::reduce_to_statuses(&data.value);
    ExecutionOutput {
        id: job_id(global),
        key: Key::Block(key),
        gas_used: 0,
        accumulated_gas: 0,
        data: data.clone_with_states(snapshots),
    }
}

fn record(
    global: u64,
    sequence: u64,
    job: u64,
    key: u64,
    gas_used: u64,
) -> ExecutionOutput<Key, Tracked<Status, Status>> {
    let mut data = Tracked::new_owned_existing(CrdtValue::from(Scalar::<U256>::default()));
    assert!(data.get().is_some());
    data.add_delta(CrdtDelta::U256(DeltaOp::Add(U256::from(1))))
        .unwrap();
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
        data: data.clone_with_states(ValueSnapshots {
            original: Status::Tag(Tag::Stripped),
            current: Status::Tag(Tag::Stripped),
        }),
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
        let mut checker = ConflictDetector::new();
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
    let mut checker = ConflictDetector::new();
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
    let mut records = Vec::new();
    for (index, (delta, gas)) in [(1, 1), (6, 1), (7, 20), (8, 10)].into_iter().enumerate() {
        let id = index as u64 + 1;
        let scalar = Scalar::<U256>::new(U256::ZERO, U256::from(10)).unwrap();
        let mut data = Tracked::new_owned_existing(CrdtValue::from(scalar));
        data.add_delta(CrdtDelta::U256(DeltaOp::Add(U256::from(delta))))
            .unwrap();
        records.push(ExecutionOutput {
            id: ID {
                sequence: index as u64,
                ..ID::new(0, id)
            },
            key: Key::Block(7),
            gas_used: gas,
            accumulated_gas: 0,
            data: data.clone_with_states(ValueSnapshots {
                original: Status::Tag(Tag::Stripped),
                current: Status::Value(data.current().clone().into_owned()),
            }),
        });
    }
    let mut checker = ConflictDetector::new();
    for record in records {
        checker.import(vec![record]);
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
                    let scalar = if signed {
                        CrdtValue::from(Scalar::<I256> {
                            value: I256::unchecked_from(base),
                            delta,
                            min: I256::ZERO,
                            max: I256::unchecked_from(upper),
                        })
                    } else {
                        CrdtValue::from(Scalar::<U256> {
                            value: U256::from(base as u64),
                            delta,
                            min: U256::ZERO,
                            max: U256::from(upper as u64),
                        })
                    };
                    let mut record = transition(global, 7, Tracked::new_owned_existing(scalar));
                    record.id.sequence = sequence;
                    record.id.job = job;
                    record.gas_used = 100 - global;
                    records.push(record);
                }

                if reverse {
                    records.reverse();
                }
                let mut checker = ConflictDetector::new();
                for record in records {
                    checker.import(vec![record]);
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
    let mut checker = ConflictDetector::new();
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
    let mut checker = ConflictDetector::new();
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

fn combined_records() -> Vec<Record> {
    let unsigned = CrdtValue::from(Scalar::<U256>::default());
    let signed = CrdtValue::from(
        Scalar::<I256>::new(I256::unchecked_from(-5), I256::unchecked_from(5)).unwrap(),
    );
    let mut deleter = Tracked::new_owned_existing(unsigned.clone());
    deleter.remove().unwrap();
    let mut reader = Tracked::new_owned_existing(unsigned);
    assert!(reader.get().is_some());
    let mut first_delta = Tracked::new_owned_existing(signed.clone());
    first_delta
        .add_delta(CrdtDelta::I256(DeltaOp::Add(U256::from(3))))
        .unwrap();
    let mut second_delta = Tracked::new_owned_existing(signed);
    second_delta
        .add_delta(CrdtDelta::I256(DeltaOp::Add(U256::from(4))))
        .unwrap();
    vec![
        transition(30, 10, reader),
        transition(20, 20, second_delta),
        transition(11, 10, deleter),
        transition(5, 20, first_delta),
    ]
}

#[test]
fn combines_access_and_numeric_rejections_sorted_by_transaction_id() {
    for reverse_import in [false, true] {
        let mut records = combined_records();
        if reverse_import {
            records.reverse();
        }
        let mut detector = ConflictDetector::new();
        for record in records {
            detector.import(vec![record]);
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
                    Key::Block(20),
                    crdt::Error::I256(NumericError::UpperBound(_))
                        | crdt::Error::U256(NumericError::UpperBound(_))
                        | crdt::Error::U64(NumericError::UpperBound(_))
                )
            )]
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
    let mut records = combined_records();
    for record in &mut records {
        record.id.block = 42;
        record.id.generation = 7;
    }
    let ids: std::collections::BTreeMap<_, _> = records
        .iter()
        .map(|record| (record.id.global, record.id))
        .collect();
    let mut detector = ConflictDetector::new();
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
    let value = CrdtValue::from(
        Scalar::<I256>::new(I256::unchecked_from(-5), I256::unchecked_from(5)).unwrap(),
    );
    let mut first = Tracked::new_owned_existing(value.clone());
    first
        .add_delta(CrdtDelta::I256(DeltaOp::Add(U256::from(3))))
        .unwrap();
    let mut second = Tracked::new_owned_existing(value);
    assert!(second.get().is_some());
    second
        .add_delta(CrdtDelta::I256(DeltaOp::Add(U256::from(4))))
        .unwrap();
    let mut detector = ConflictDetector::new();
    detector.import(vec![transition(2, 7, second)]);
    detector.import(vec![transition(1, 7, first)]);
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
        Reason::AccessConflict(Key::Block(7), AccessConflict::ReadConflict(_))
    )));
    assert!(conflicts.iter().any(|(_, reason)| matches!(
        reason,
        Reason::NumericError(
            Key::Block(7),
            crdt::Error::I256(NumericError::UpperBound(_))
                | crdt::Error::U256(NumericError::UpperBound(_))
                | crdt::Error::U64(NumericError::UpperBound(_))
        )
    )));
}

#[test]
fn single_sequence_is_accepted_without_checks_and_consumes_the_batch() {
    for (value, first_delta, second_delta) in [
        (
            CrdtValue::from(Scalar::<I256>::default()),
            CrdtDelta::I256(DeltaOp::Add(U256::MAX >> 1)),
            CrdtDelta::I256(DeltaOp::Add(U256::from(1))),
        ),
        (
            CrdtValue::from(Scalar::<U256>::default()),
            CrdtDelta::U256(DeltaOp::Add(U256::MAX)),
            CrdtDelta::U256(DeltaOp::Add(U256::from(1))),
        ),
    ] {
        let mut first = Tracked::new_owned_existing(value.clone());
        first.add_delta(first_delta).unwrap();
        let mut second = Tracked::new_owned_existing(value);
        second.add_delta(second_delta).unwrap();
        let mut first = transition(9, 7, first);
        first.id.sequence = 0;
        let mut second = transition(3, 7, second);
        second.id.sequence = 0;
        second.id.job = 1;
        let ids = vec![second.id, first.id];
        let mut detector = ConflictDetector::new();
        detector.import(vec![first, second]);
        let verdicts = detector.check();
        assert_eq!(accepted_ids(&verdicts), ids);
        assert!(verdicts.iter().all(|verdict| verdict.conflicts.is_empty()));
        assert!(detector.check().is_empty());

        detector.import(combined_records());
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
    let mut detector = ConflictDetector::new();
    assert!(detector.check().is_empty());
    for _ in 0..2 {
        detector.import(combined_records());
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
    for (value, delta) in [
        (
            CrdtValue::from(Scalar::<I256>::default()),
            CrdtDelta::I256(DeltaOp::Add(U256::from(1))),
        ),
        (
            CrdtValue::from(Scalar::<U256>::default()),
            CrdtDelta::U256(DeltaOp::Add(U256::from(1))),
        ),
        (
            CrdtValue::from(Scalar::<U256>::default()),
            CrdtDelta::U256(DeltaOp::Add(U256::from(1))),
        ),
    ] {
        let mut reader = Tracked::new_owned_existing(value.clone());
        assert!(reader.get().is_some());
        let mut writer = Tracked::new_owned_existing(value);
        writer.add_delta(delta).unwrap();
        let mut detector = ConflictDetector::new();
        detector.import(vec![transition(2, 7, writer)]);
        detector.import(vec![transition(1, 7, reader)]);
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
                Reason::AccessConflict(Key::Block(7), AccessConflict::ReadConflict(_))
            )]
        ));
    }
}

#[test]
fn numeric_overflow_and_underflow_reach_the_checker_for_every_numeric_type() {
    let mut u64_base = Scalar::<U256>::default();
    u64_base.add_delta(&DeltaOp::Add(U256::from(10))).unwrap();
    u64_base.apply_delta();
    let mut u256_base = Scalar::<U256>::default();
    u256_base.add_delta(&DeltaOp::Add(U256::from(10))).unwrap();
    u256_base.apply_delta();

    for (value, first_delta, second_delta, underflow) in [
        (
            CrdtValue::from(Scalar::<I256>::default()),
            CrdtDelta::I256(DeltaOp::Add(U256::from(1))),
            CrdtDelta::I256(DeltaOp::Add(U256::MAX >> 1)),
            false,
        ),
        (
            CrdtValue::from(Scalar::<I256>::default()),
            CrdtDelta::I256(DeltaOp::Sub((U256::from(1) << 255) - U256::from(1))),
            CrdtDelta::I256(DeltaOp::Sub(U256::from(2))),
            true,
        ),
        (
            CrdtValue::from(Scalar::<U256>::default()),
            CrdtDelta::U256(DeltaOp::Add(U256::from(1))),
            CrdtDelta::U256(DeltaOp::Add(U256::MAX)),
            false,
        ),
        (
            CrdtValue::from(u64_base),
            CrdtDelta::U256(DeltaOp::Sub(U256::from(6))),
            CrdtDelta::U256(DeltaOp::Sub(U256::from(5))),
            true,
        ),
        (
            CrdtValue::from(Scalar::<U256>::default()),
            CrdtDelta::U256(DeltaOp::Add(U256::from(1))),
            CrdtDelta::U256(DeltaOp::Add(U256::MAX)),
            false,
        ),
        (
            CrdtValue::from(u256_base),
            CrdtDelta::U256(DeltaOp::Sub(U256::from(6))),
            CrdtDelta::U256(DeltaOp::Sub(U256::from(5))),
            true,
        ),
    ] {
        let mut first = Tracked::new_owned_existing(value.clone());
        first.add_delta(first_delta).unwrap();
        let mut second = Tracked::new_owned_existing(value);
        second.add_delta(second_delta).unwrap();
        let mut detector = ConflictDetector::new();
        detector.import(vec![transition(2, 7, second)]);
        detector.import(vec![transition(1, 7, first)]);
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
                conflicts[0].1,
                Reason::NumericError(
                    Key::Block(7),
                    crdt::Error::I256(NumericError::Underflow(_))
                        | crdt::Error::U256(NumericError::Underflow(_))
                        | crdt::Error::U64(NumericError::Underflow(_))
                )
            ));
        } else {
            assert!(matches!(
                conflicts[0].1,
                Reason::NumericError(
                    Key::Block(7),
                    crdt::Error::I256(NumericError::Overflow(_))
                        | crdt::Error::U256(NumericError::Overflow(_))
                        | crdt::Error::U64(NumericError::Overflow(_))
                )
            ));
        }
    }
}

#[test]
fn accepts_conflict_free_jobs_across_imports() {
    let mut checker = ConflictDetector::new();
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
        let mut checker = ConflictDetector::new();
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
        let mut checker = ConflictDetector::new();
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
    let mut detector = ConflictDetector::new();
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
    let mut detector = ConflictDetector::new();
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
    for (value, first_delta, second_delta) in [
        (
            CrdtValue::from(Scalar::<U256>::default()),
            CrdtDelta::U256(DeltaOp::Add(U256::from(3))),
            CrdtDelta::U256(DeltaOp::Add(U256::from(5))),
        ),
        (
            CrdtValue::from(Scalar::<I256>::default()),
            CrdtDelta::I256(DeltaOp::Add(U256::from(3))),
            CrdtDelta::I256(DeltaOp::Sub(U256::from(5))),
        ),
    ] {
        let mut first = Tracked::new_owned(value.clone());
        first.add_delta(first_delta).unwrap();
        let mut second = Tracked::new_owned(value);
        second.add_delta(second_delta).unwrap();
        let (first, second) = (transition(1, 7, first), transition(2, 7, second));
        assert!(first.data.is_newly_created() && second.data.is_newly_created());

        let verdicts = verdicts_of(vec![first, second]);

        assert!(rejected_ids(&verdicts).is_empty());
        assert!(verdicts.iter().all(|verdict| verdict.conflicts.is_empty()));
    }
}

/// Two sequences create the same scalar with different bounds: the bases disagree, so one is
/// rejected even though both only add deltas.
#[test]
fn new_scalars_with_different_bounds_conflict() {
    let created = |max: u64, id: u64| {
        let scalar = Scalar::<U256>::new(U256::ZERO, U256::from(max)).unwrap();
        let mut record = Tracked::new_owned(CrdtValue::from(scalar));
        record
            .add_delta(CrdtDelta::U256(DeltaOp::Add(U256::from(3))))
            .unwrap();
        transition(id, 7, record)
    };

    let verdicts = verdicts_of(vec![created(100, 1), created(200, 2)]);

    assert_eq!(rejected_ids(&verdicts).len(), 1);
    assert!(has_creation_conflict(&verdicts, &Key::Block(7)));
}

/// Two sequences create the same scalar with different values and add the same delta: the bases
/// disagree, so one is rejected.
#[test]
fn new_scalars_with_different_values_conflict() {
    let created = |value: u64, id: u64| {
        let scalar =
            Scalar::<U256>::with_delta(U256::from(value), DeltaOp::Add(U256::ZERO)).unwrap();
        let mut record = Tracked::new_owned(CrdtValue::from(scalar));
        record
            .add_delta(CrdtDelta::U256(DeltaOp::Add(U256::from(1))))
            .unwrap();
        transition(id, 7, record)
    };

    let verdicts = verdicts_of(vec![created(3, 1), created(5, 2)]);

    assert_eq!(rejected_ids(&verdicts).len(), 1);
    assert!(has_creation_conflict(&verdicts, &Key::Block(7)));
}

/// Two sequences create the same delta key with different values: a delta key's values don't
/// matter, so both land.
#[test]
fn new_delta_key_values_do_not_conflict() {
    let balance = Key::balance(Address::repeat_byte(1));
    let created = |value: u64, id: u64| {
        let scalar =
            Scalar::<U256>::with_delta(U256::from(value), DeltaOp::Add(U256::ZERO)).unwrap();
        let mut record = Tracked::new_owned(CrdtValue::from(scalar));
        record
            .add_delta(CrdtDelta::U256(DeltaOp::Add(U256::from(1))))
            .unwrap();
        let mut record = transition(id, 0, record);
        record.key = balance.clone();
        record
    };

    let verdicts = verdicts_of(vec![created(3, 1), created(5, 2)]);

    assert!(rejected_ids(&verdicts).is_empty());
    assert!(!has_creation_conflict(&verdicts, &balance));
}

/// A read of a scalar another sequence creates still conflicts, even when the bases agree.
#[test]
fn reading_a_concurrently_created_scalar_conflicts() {
    let value = CrdtValue::from(Scalar::<U256>::default());
    let mut reader = Tracked::new_owned(value.clone());
    assert!(reader.get().is_some());
    reader
        .add_delta(CrdtDelta::U256(DeltaOp::Add(U256::from(3))))
        .unwrap();
    let mut adder = Tracked::new_owned(value);
    adder
        .add_delta(CrdtDelta::U256(DeltaOp::Add(U256::from(5))))
        .unwrap();

    let verdicts = verdicts_of(vec![transition(1, 7, reader), transition(2, 7, adder)]);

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

/// A record of sequence `id` adding `delta` to the scalar `value` at key 7; `created` makes the
/// scalar new in this batch, otherwise it already exists. `read` also reads it.
fn adding(
    value: &CrdtValue<'static>,
    delta: CrdtDelta,
    id: u64,
    created: bool,
    read: bool,
) -> Record {
    let mut record = if created {
        Tracked::new_owned(value.clone())
    } else {
        Tracked::new_owned_existing(value.clone())
    };
    if read {
        assert!(record.get().is_some());
    }
    record.add_delta(delta).unwrap();
    transition(id, 7, record)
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

/// `U256` deltas to a scalar bounded by `[0, 10]`.
fn unsigned_add(amount: u64) -> CrdtDelta {
    CrdtDelta::U256(DeltaOp::Add(U256::from(amount)))
}

/// `I256` deltas to a scalar bounded by `[-5, 5]`; a negative `amount` subtracts.
fn signed_add(amount: i64) -> CrdtDelta {
    let magnitude = U256::from(amount.unsigned_abs());
    CrdtDelta::I256(if amount < 0 {
        DeltaOp::Sub(magnitude)
    } else {
        DeltaOp::Add(magnitude)
    })
}

/// Accesses that commute but whose sum reaches or breaks the bounds, for a new and an existing
/// scalar: only the bounds decide, and the first sequence to break them is the one rejected.
#[test]
fn commuting_deltas_are_rejected_only_by_the_bounds() {
    let unsigned = CrdtValue::from(Scalar::<U256>::new(U256::ZERO, U256::from(10)).unwrap());
    let signed = CrdtValue::from(
        Scalar::<I256>::new(I256::unchecked_from(-5), I256::unchecked_from(5)).unwrap(),
    );
    let upper = |error: &crdt::Error| {
        matches!(
            error,
            crdt::Error::U256(NumericError::UpperBound(_))
                | crdt::Error::I256(NumericError::UpperBound(_))
        )
    };
    let lower =
        |error: &crdt::Error| matches!(error, crdt::Error::I256(NumericError::LowerBound(_)));
    // (name, value, deltas by sequence, rejected sequences, upper errors, lower errors)
    let cases: [(
        &str,
        &CrdtValue<'static>,
        Vec<CrdtDelta>,
        Vec<u64>,
        usize,
        usize,
    ); 7] = [
        (
            "sum exactly at the upper bound",
            &unsigned,
            vec![unsigned_add(5), unsigned_add(5)],
            vec![],
            0,
            0,
        ),
        (
            "sum above the upper bound",
            &unsigned,
            vec![unsigned_add(6), unsigned_add(6)],
            vec![2],
            1,
            0,
        ),
        (
            "third delta breaks the upper bound",
            &unsigned,
            vec![unsigned_add(4), unsigned_add(4), unsigned_add(4)],
            vec![3],
            1,
            0,
        ),
        (
            "sum exactly at the lower bound",
            &signed,
            vec![signed_add(-2), signed_add(-3)],
            vec![],
            0,
            0,
        ),
        (
            "sum below the lower bound",
            &signed,
            vec![signed_add(-3), signed_add(-3)],
            vec![2],
            0,
            1,
        ),
        (
            "opposite deltas each within a bound",
            &signed,
            vec![signed_add(5), signed_add(-5)],
            vec![],
            0,
            0,
        ),
        (
            "both bounds broken",
            &signed,
            vec![signed_add(3), signed_add(3), signed_add(-3), signed_add(-3)],
            vec![2, 4],
            1,
            1,
        ),
    ];

    for created in [true, false] {
        for (name, value, deltas, rejected, uppers, lowers) in &cases {
            let records = deltas
                .iter()
                .enumerate()
                .map(|(index, delta)| {
                    adding(value, delta.clone(), index as u64 + 1, created, false)
                })
                .collect();

            let verdicts = verdicts_of(records);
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
    let unsigned = CrdtValue::from(Scalar::<U256> {
        min: U256::from(50),
        max: U256::from(80),
        ..Default::default()
    });
    // Above its maximum: subtractions initialize it.
    let signed = CrdtValue::from(Scalar::<I256> {
        min: I256::unchecked_from(-10),
        max: I256::unchecked_from(-5),
        ..Default::default()
    });
    // (name, value, deltas by sequence, rejected sequences)
    let cases: [(&str, &CrdtValue<'static>, Vec<CrdtDelta>, Vec<u64>); 4] = [
        ("one addition", &unsigned, vec![unsigned_add(70)], vec![]),
        (
            "additions past the maximum",
            &unsigned,
            vec![unsigned_add(70), unsigned_add(70)],
            vec![2],
        ),
        ("one subtraction", &signed, vec![signed_add(-7)], vec![]),
        (
            "subtractions past the minimum",
            &signed,
            vec![signed_add(-7), signed_add(-7)],
            vec![2],
        ),
    ];

    for created in [true, false] {
        for (name, value, deltas, rejected) in &cases {
            let records = deltas
                .iter()
                .enumerate()
                .map(|(index, delta)| {
                    adding(value, delta.clone(), index as u64 + 1, created, false)
                })
                .collect();

            let (actual, access, _) = outcome(&verdicts_of(records));

            assert_eq!(&actual, rejected, "{name}, created {created}");
            assert!(!access, "{name}, created {created}: the deltas commute");
        }
    }
}

/// An access conflict within the bounds: the read rejects one side and no numeric error is
/// reported, for a new and an existing scalar.
#[test]
fn a_read_conflict_within_the_bounds_rejects_one_side() {
    let value = CrdtValue::from(Scalar::<U256>::new(U256::ZERO, U256::from(10)).unwrap());
    for created in [true, false] {
        let verdicts = verdicts_of(vec![
            adding(&value, unsigned_add(2), 1, created, true),
            adding(&value, unsigned_add(3), 2, created, false),
        ]);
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
    let value = CrdtValue::from(Scalar::<U256>::new(U256::ZERO, U256::from(10)).unwrap());
    for created in [true, false] {
        for reader in [1, 2] {
            let verdicts = verdicts_of(vec![
                adding(&value, unsigned_add(6), 1, created, reader == 1),
                adding(&value, unsigned_add(6), 2, created, reader == 2),
            ]);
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
    let created = |max: u64, id: u64| {
        let value = CrdtValue::from(Scalar::<U256>::new(U256::ZERO, U256::from(max)).unwrap());
        adding(&value, unsigned_add(6), id, true, false)
    };

    let verdicts = verdicts_of(vec![created(10, 1), created(20, 2)]);
    let (rejected, access, numeric) = outcome(&verdicts);

    assert_eq!(rejected, vec![2]);
    assert!(access && has_creation_conflict(&verdicts, &Key::Block(7)));
    assert_eq!(numeric.len(), 1);
}

/// The ID of the job with global index `global`, in a sequence of its own.
fn job_id(global: u64) -> ID {
    ID {
        sequence: global,
        ..ID::new(0, global)
    }
}
