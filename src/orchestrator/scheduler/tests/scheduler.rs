use super::sender::{Sender, SenderNonceOffset};
use super::*;
use crate::orchestrator::meta::{CalleeId, Meta};
use crate::orchestrator::planner::Surcharge;
use crate::orchestrator::scheduler;
use std::collections::{BTreeMap, BTreeSet};

fn id(callee: u64) -> CalleeId {
    let bytes = callee.to_le_bytes();
    let mut account = [0; 20];
    account[..4].copy_from_slice(&bytes[..4]);
    CalleeId::new(account.into(), bytes[4..].try_into().unwrap())
}

/// Builds a scheduler test job with the given callee.
fn transaction(id: u64, sender: u8, nonce: u64, callee: u64) -> Job<()> {
    let mut address = [0; 20];
    address[19] = sender;
    Job {
        tx: (),
        id: ID::new(0, id),
        sender: address,
        nonce,
        is_l1_deposit: false,
        contract: None,
        triggers: Vec::new(),
        surcharge: Default::default(),
        meta: Meta {
            id: self::id(callee),
            ..Meta::default()
        },
    }
}

/// The IDs of a generation's jobs.
fn ids(generation: &Generation<()>) -> Vec<u64> {
    let mut ids = generation
        .sequences
        .iter()
        .flat_map(|sequence| {
            sequence
                .jobs
                .iter()
                .map(|transaction| transaction.id.global)
        })
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids
}

#[test]
fn unrelated_callees_share_a_parallel_generation() {
    let mut scheduler = scheduler::Greedy::new();
    scheduler.set_profile(1, CalleeProfile::default());
    scheduler.set_profile(2, CalleeProfile::default());

    let plan = scheduler.schedule([
        transaction(1, 1, 0, 1),
        transaction(2, 2, 0, 2),
        transaction(3, 3, 0, 1),
    ]);

    assert_eq!(plan.len(), 1);
    assert_eq!(ids(&plan[0]), vec![1, 2, 3]);
}

#[test]
fn known_conflicting_callees_are_serialized_during_finalization() {
    let mut scheduler = scheduler::Greedy::new();
    scheduler.set_profile(
        1,
        CalleeProfile {
            conflict_peers: BTreeSet::from([2]),
            ..CalleeProfile::default()
        },
    );
    scheduler.set_profile(
        2,
        CalleeProfile {
            conflict_peers: BTreeSet::from([1]),
            ..CalleeProfile::default()
        },
    );

    let plan = scheduler.schedule([transaction(1, 1, 0, 1), transaction(2, 2, 0, 2)]);

    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].sequences.len(), 1);
    assert_eq!(ids(&plan[0]), vec![1, 2]);
    assert_eq!(
        plan[0].sequences[0].jobs[0].id,
        ID {
            block: 0,
            global: 1,
            generation: 0,
            sequence: 0,
            job: 0,
        }
    );
    assert_eq!(
        plan[0].sequences[0].jobs[1].id,
        ID {
            block: 0,
            global: 2,
            generation: 0,
            sequence: 0,
            job: 1,
        }
    );
}

#[test]
fn sequential_only_callee_runs_alone() {
    let mut scheduler = scheduler::Greedy::new();
    scheduler.set_profile(
        1,
        CalleeProfile {
            sequential_only: true,
            ..CalleeProfile::default()
        },
    );
    scheduler.set_profile(2, CalleeProfile::default());

    let plan = scheduler.schedule([transaction(1, 1, 0, 1), transaction(2, 2, 0, 2)]);

    // Nothing runs beside it: its generation and the next merge into one sequence.
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].sequences.len(), 1);
    assert_eq!(ids(&plan[0]), vec![1, 2]);
}

#[test]
fn a_repeated_joinable_callees_last_call_joins_after_the_sequences() {
    let mut scheduler = scheduler::Greedy::new();
    scheduler.set_profile(
        1,
        CalleeProfile {
            joinable: true,
            ..CalleeProfile::default()
        },
    );

    let plan = scheduler.schedule([transaction(1, 1, 0, 1), transaction(2, 2, 0, 1)]);

    // Call 2 joins call 1 in the next generation.
    assert_eq!(plan.len(), 2);
    assert_eq!(ids(&plan[0]), vec![1]);
    assert!(!plan[0].sequences[0].jobs[0].meta.in_join_phase);
    assert_eq!(plan[1].deferred, BTreeSet::from([2]));
    let join = &plan[1].sequences[0].jobs[0];
    assert_eq!(join.id.global, 2);
    assert!(join.meta.in_join_phase);
    assert_eq!((join.id.generation, join.id.sequence), (1, 0));
}

#[test]
fn disabling_join_keeps_repeated_joinable_calls_in_current_generation() {
    let mut scheduler = scheduler::Greedy::with_config(scheduler::Config {
        join_enabled: false,
        ..scheduler::Config::default()
    });
    scheduler.set_profile(
        1,
        CalleeProfile {
            joinable: true,
            ..CalleeProfile::default()
        },
    );

    let plan = scheduler.schedule([transaction(1, 1, 0, 1), transaction(2, 2, 0, 1)]);

    assert_eq!(plan.len(), 1);
    assert_eq!(ids(&plan[0]), vec![1, 2]);
    assert!(
        plan[0]
            .sequences
            .iter()
            .flat_map(|sequence| &sequence.jobs)
            .all(|transaction| transaction.meta.in_join_phase)
    );
}

#[test]
fn sender_nonce_offsets_survive_sequence_id_sorting() {
    let mut scheduler = scheduler::Greedy::new();
    scheduler.set_profile(1, CalleeProfile::default());

    let plan = scheduler.schedule([transaction(10, 1, 1, 1), transaction(20, 1, 0, 1)]);

    assert_eq!(ids(&plan[0]), vec![10, 20]);
    let sequence_nonce_offsets = plan[0]
        .sequences
        .iter()
        .map(|sequence| {
            let transaction = &sequence.jobs[0];
            assert_eq!(sequence.nonce_offsets.len(), 1);
            assert_eq!(sequence.nonce_offsets[0].sender, transaction.sender);
            (transaction.id.global, sequence.nonce_offsets[0].offset)
        })
        .collect::<Vec<_>>();
    assert_eq!(sequence_nonce_offsets, vec![(10, 1), (20, 0)]);
}

fn uncompacted_scheduler() -> scheduler::Greedy {
    scheduler::Greedy::with_config(scheduler::Config {
        merge_threshold: 0,
        ..scheduler::Config::default()
    })
}

/// Where a job runs: its generation, sequence and position.
fn location(plan: &[Generation<()>], id: u64) -> (usize, usize, usize) {
    for (generation_index, generation) in plan.iter().enumerate() {
        for (sequence_index, sequence) in generation.sequences.iter().enumerate() {
            for (transaction_index, transaction) in sequence.jobs.iter().enumerate() {
                if transaction.id.global == id {
                    return (generation_index, sequence_index, transaction_index);
                }
            }
        }
    }
    panic!("transaction {id} is missing from the plan");
}

fn assert_serial_order(plan: &[Generation<()>], before: u64, after: u64) {
    let before = location(plan, before);
    let after = location(plan, after);
    assert!(
        before.0 < after.0 || (before.0 == after.0 && before.1 == after.1 && before.2 < after.2),
        "transactions must execute in order: {before:?} before {after:?}; plan: {plan:?}"
    );
}

fn triangle_profiles(scheduler: &mut scheduler::Greedy) {
    scheduler.set_profile(
        1,
        CalleeProfile {
            conflict_peers: BTreeSet::from([2, 3]),
            ..CalleeProfile::default()
        },
    );
    scheduler.set_profile(
        2,
        CalleeProfile {
            conflict_peers: BTreeSet::from([3]),
            joinable: true,
            ..CalleeProfile::default()
        },
    );
}

#[test]
fn asymmetric_conflicts_are_respected_after_sender_heads_are_consumed() {
    let mut scheduler = uncompacted_scheduler();
    scheduler.set_profile(
        1,
        CalleeProfile {
            conflict_peers: BTreeSet::from([2]),
            ..CalleeProfile::default()
        },
    );

    let plan = scheduler.schedule([
        transaction(1, 1, 0, 3),
        transaction(2, 1, 1, 1),
        transaction(3, 2, 0, 4),
        transaction(4, 2, 1, 2),
    ]);

    assert_eq!(plan.len(), 2);
    assert_eq!(ids(&plan[0]), vec![1, 2, 3]);
    assert_eq!(ids(&plan[1]), vec![4]);
}

#[test]
fn fully_parallelizable_overrides_its_own_isolation_and_conflicts() {
    let mut scheduler = uncompacted_scheduler();
    scheduler.set_profile(
        1,
        CalleeProfile {
            conflict_peers: BTreeSet::from([2]),
            sequential_only: true,
            ..CalleeProfile::default()
        },
    );
    let mut parallel = transaction(1, 1, 0, 1);
    parallel.meta.fully_parallelizable = true;

    let plan = scheduler.schedule([parallel, transaction(2, 2, 0, 2)]);

    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].sequences.len(), 2);
}

#[test]
fn isolated_transaction_stays_alone_regardless_of_parallel_peer_seed_order() {
    for (isolated_id, parallel_id) in [(1, 2), (2, 1)] {
        let mut scheduler = scheduler::Greedy::new();
        scheduler.set_profile(
            1,
            CalleeProfile {
                sequential_only: true,
                ..CalleeProfile::default()
            },
        );
        let mut parallel = transaction(parallel_id, 2, 0, 2);
        parallel.meta.fully_parallelizable = true;

        let plan = scheduler.schedule([transaction(isolated_id, 1, 0, 1), parallel]);

        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].sequences.len(), 1);
    }
}

#[test]
fn replacing_a_profile_removes_its_stale_incoming_conflict_edges() {
    let mut scheduler = uncompacted_scheduler();
    scheduler.set_profile(
        1,
        CalleeProfile {
            conflict_peers: BTreeSet::from([2]),
            ..CalleeProfile::default()
        },
    );
    let transactions = [transaction(1, 1, 0, 1), transaction(2, 2, 0, 2)];
    let plan = scheduler.schedule(transactions.clone());
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].sequences.len(), 1);

    scheduler.set_profile(1, CalleeProfile::default());
    let plan = scheduler.schedule(transactions);

    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].sequences.len(), 2);
}

#[test]
fn compaction_preserves_sender_order_across_a_join_phase_predecessor() {
    let mut scheduler = scheduler::Greedy::new();
    triangle_profiles(&mut scheduler);

    let plan = scheduler.schedule([
        transaction(1, 1, 0, 1),
        transaction(2, 2, 0, 2),
        transaction(3, 2, 1, 3),
    ]);

    assert_serial_order(&plan, 1, 2);
    assert_serial_order(&plan, 2, 3);
}

#[test]
fn compaction_does_not_leave_a_sender_predecessor_in_the_source_generation() {
    for (predecessor_id, successor_id) in [(3, 4), (4, 3)] {
        let profiles = BTreeMap::from([
            (1, BTreeSet::from([3, 4])),
            (2, BTreeSet::from([3])),
            (3, BTreeSet::from([1, 2])),
            (4, BTreeSet::from([1])),
        ])
        .into_iter()
        .map(|(callee, conflict_peers)| {
            (
                callee,
                CalleeProfile {
                    conflict_peers,
                    ..CalleeProfile::default()
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
        let mut scheduler = scheduler::Greedy::new();
        for (&callee, profile) in &profiles {
            scheduler.set_profile(callee, profile.clone());
        }
        let transactions = [
            transaction(1, 1, 0, 1),
            transaction(2, 2, 0, 2),
            transaction(predecessor_id, 3, 0, 3),
            transaction(successor_id, 3, 1, 4),
        ];

        let plan = scheduler.schedule(transactions.clone());

        // The predecessor conflicts with both destination sequences and must
        // stay in the source; its successor must not merge ahead of it.
        // Sharing a generation in separate sequences remains valid.
        assert!(
            location(&plan, predecessor_id).0 <= location(&plan, successor_id).0,
            "compaction moved a sender's successor before its predecessor: {plan:?}"
        );
        assert_plan_invariants(&transactions, &profiles, &plan);
    }
}

#[test]
fn compaction_does_not_jump_over_an_intervening_conflicting_callee() {
    let mut scheduler = scheduler::Greedy::new();
    triangle_profiles(&mut scheduler);

    let plan = scheduler.schedule([
        transaction(1, 1, 0, 1),
        transaction(2, 2, 0, 2),
        transaction(3, 3, 0, 3),
    ]);

    assert_serial_order(&plan, 1, 2);
    assert_serial_order(&plan, 2, 3);
}

#[test]
fn compaction_does_not_jump_over_an_isolated_transaction() {
    let mut scheduler = scheduler::Greedy::new();
    scheduler.set_profile(
        1,
        CalleeProfile {
            conflict_peers: BTreeSet::from([3]),
            ..CalleeProfile::default()
        },
    );
    scheduler.set_profile(
        2,
        CalleeProfile {
            sequential_only: true,
            ..CalleeProfile::default()
        },
    );

    let plan = scheduler.schedule([
        transaction(1, 1, 0, 1),
        transaction(2, 1, 1, 2),
        transaction(3, 2, 0, 3),
    ]);

    // The three single-sequence generations merge into one sequence, 3 still after 2.
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].sequences.len(), 1);
    assert_eq!(
        plan[0].sequences[0]
            .jobs
            .iter()
            .map(|job| job.id.global)
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
}

#[test]
fn calls_followed_by_their_senders_jobs_join_themselves() {
    let mut scheduler = scheduler::Greedy::new();
    scheduler.set_profile(
        1,
        CalleeProfile {
            joinable: true,
            ..CalleeProfile::default()
        },
    );

    let plan = scheduler.schedule([
        transaction(20, 1, 0, 1),
        transaction(10, 1, 1, 1),
        transaction(30, 1, 2, 2),
    ]);

    assert!(location(&plan, 20).0 <= location(&plan, 10).0);
    assert!(location(&plan, 10).0 <= location(&plan, 30).0);
    // Neither call to callee 1 can run after the generation without overtaking job 30 of the same
    // sender, so there is no join call: each joins itself in place.
    assert!(plan.iter().all(|generation| generation.deferred.is_empty()));
    let mut marked_join_phase = plan
        .iter()
        .flat_map(|generation| &generation.sequences)
        .flat_map(|sequence| &sequence.jobs)
        .filter(|transaction| transaction.meta.in_join_phase)
        .map(|transaction| transaction.id.global)
        .collect::<Vec<_>>();
    marked_join_phase.sort_unstable();
    assert_eq!(marked_join_phase, vec![10, 20]);
}

#[test]
fn a_merged_sequence_has_one_nonce_offset_for_each_sender() {
    let mut scheduler = scheduler::Greedy::new();
    scheduler.set_profile(
        1,
        CalleeProfile {
            conflict_peers: BTreeSet::from([2]),
            ..CalleeProfile::default()
        },
    );
    let first = transaction(1, 1, 0, 1);
    let second = transaction(2, 2, 0, 2);

    let plan = scheduler.schedule([first.clone(), second.clone()]);

    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].sequences.len(), 1);
    assert_eq!(
        plan[0].sequences[0].nonce_offsets,
        vec![
            SenderNonceOffset {
                sender: first.sender,
                offset: 0,
            },
            SenderNonceOffset {
                sender: second.sender,
                offset: 0,
            },
        ]
    );
}

#[test]
fn empty_input_produces_an_empty_plan() {
    assert_eq!(
        scheduler::Greedy::new().schedule([]),
        Vec::<Generation<()>>::new()
    );
}

#[test]
fn pass_through_scheduler_puts_each_job_in_its_own_parallel_sequence() {
    let plan = scheduler::PassThrough::new().schedule([
        transaction(1, 1, 0, 1),
        transaction(2, 2, 0, 2),
        transaction(3, 1, 1, 3),
    ]);

    assert_eq!(plan.len(), 1);
    assert_eq!(ids(&plan[0]), vec![1, 2, 3]);
    assert!(
        plan[0]
            .sequences
            .iter()
            .all(|sequence| sequence.jobs.len() == 1)
    );
    assert_eq!(plan[0].sequences[0].jobs[0].id.sequence, 0);
    assert_eq!(plan[0].sequences[1].jobs[0].id.sequence, 1);
    assert_eq!(plan[0].sequences[2].jobs[0].id.sequence, 2);
    let offsets = plan[0]
        .sequences
        .iter()
        .map(|sequence| {
            let job = &sequence.jobs[0];
            (job.id.global, sequence.nonce_offsets[0].offset)
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(offsets.get(&1), Some(&0));
    assert_eq!(offsets.get(&2), Some(&0));
    assert_eq!(offsets.get(&3), Some(&1));
}

#[test]
fn pass_through_scheduler_returns_no_generations_for_empty_input() {
    assert_eq!(
        scheduler::PassThrough::new().schedule([]),
        Vec::<Generation<()>>::new()
    );
}

#[test]
fn schedulers_preserve_transaction_payloads() {
    let jobs = [
        Job {
            tx: "first",
            id: ID::new(0, 1),
            sender: [1; 20],
            nonce: 0,
            is_l1_deposit: false,
            contract: None,
            triggers: Vec::new(),
            surcharge: Default::default(),
            meta: Meta::default(),
        },
        Job {
            tx: "second",
            id: ID::new(0, 2),
            sender: [2; 20],
            nonce: 0,
            is_l1_deposit: false,
            contract: None,
            triggers: Vec::new(),
            surcharge: Default::default(),
            meta: Meta::default(),
        },
    ];
    let plan = scheduler::Greedy::new().schedule(jobs);

    let payloads = plan
        .into_iter()
        .flat_map(|generation| generation.sequences)
        .flat_map(|sequence| sequence.jobs)
        .map(|job| job.tx)
        .collect::<BTreeSet<_>>();
    assert_eq!(payloads, BTreeSet::from(["first", "second"]));
}

#[test]
fn input_permutations_produce_the_same_plan() {
    let mut scheduler = scheduler::Greedy::new();
    triangle_profiles(&mut scheduler);
    let mut transactions = vec![
        transaction(6, 1, 0, 1),
        transaction(5, 1, 1, 2),
        transaction(4, 1, 2, 3),
        transaction(3, 2, 0, 1),
        transaction(2, 2, 1, 3),
        transaction(1, 3, 0, 2),
    ];
    let expected = scheduler.schedule(transactions.clone());

    for _ in 0..transactions.len() {
        transactions.rotate_left(1);
        assert_eq!(scheduler.schedule(transactions.clone()), expected);
        transactions.reverse();
        assert_eq!(scheduler.schedule(transactions.clone()), expected);
        transactions.reverse();
    }
}
fn assert_plan_invariants(
    input: &[Job<()>],
    profiles: &BTreeMap<u64, CalleeProfile>,
    plan: &[Generation<()>],
) {
    let inputs_by_id = input
        .iter()
        .map(|transaction| (transaction.id.global, transaction))
        .collect::<BTreeMap<_, _>>();
    let mut actual_ids = plan.iter().flat_map(ids).collect::<Vec<_>>();
    actual_ids.sort_unstable();
    assert_eq!(actual_ids, inputs_by_id.keys().copied().collect::<Vec<_>>());

    let mut previous_sender_nonces = BTreeMap::new();
    for generation in plan {
        assert!(!generation.sequences.is_empty());
        let mut sender_order = BTreeMap::<Sender, Vec<(u64, u64)>>::new();
        for sequence in &generation.sequences {
            assert!(!sequence.jobs.is_empty());
            for scheduled in &sequence.jobs {
                let original = inputs_by_id[&scheduled.id.global];
                assert_eq!(scheduled.sender, original.sender);
                assert_eq!(scheduled.nonce, original.nonce);
                assert_eq!(scheduled.meta.id, original.meta.id);
                sender_order
                    .entry(scheduled.sender)
                    .or_default()
                    .push((scheduled.nonce, scheduled.id.global));
                if !original.meta.fully_parallelizable
                    && original
                        .id()
                        .and_then(|callee| profiles.get(&callee.compact))
                        .is_some_and(|profile| profile.sequential_only)
                {
                    assert_eq!(generation.sequences.len(), 1);
                }
            }
        }
        for (sender, transactions) in &mut sender_order {
            transactions.sort_unstable();
            if let Some(previous) =
                previous_sender_nonces.insert(*sender, *transactions.last().unwrap())
            {
                assert!(
                    previous < transactions[0],
                    "sender nonce order reversed across generations: {plan:?}"
                );
            }
        }

        for (sequence_index, sequence) in generation.sequences.iter().enumerate() {
            let mut expected_offsets = BTreeMap::new();
            let mut previous_ranks = BTreeMap::new();
            for scheduled in &sequence.jobs {
                let rank = sender_order[&scheduled.sender]
                    .iter()
                    .position(|key| *key == (scheduled.nonce, scheduled.id.global))
                    .unwrap() as u64;
                expected_offsets.entry(scheduled.sender).or_insert(rank);
                if let Some(previous) = previous_ranks.insert(scheduled.sender, rank) {
                    assert_eq!(
                        rank,
                        previous + 1,
                        "a sequence must contain a contiguous nonce span for each sender: {plan:?}"
                    );
                }
            }
            let actual_offsets = sequence
                .nonce_offsets
                .iter()
                .map(|offset| (offset.sender, offset.offset))
                .collect::<BTreeMap<_, _>>();
            assert_eq!(sequence.nonce_offsets.len(), actual_offsets.len());
            assert_eq!(actual_offsets, expected_offsets);

            for other_sequence in &generation.sequences[sequence_index + 1..] {
                for left in &sequence.jobs {
                    for right in &other_sequence.jobs {
                        let left = inputs_by_id[&left.id.global];
                        let right = inputs_by_id[&right.id.global];
                        if left.meta.fully_parallelizable || right.meta.fully_parallelizable {
                            continue;
                        }
                        if let (Some(left_callee), Some(right_callee)) = (left.id(), right.id()) {
                            let conflict =
                                profiles.get(&left_callee.compact).is_some_and(|profile| {
                                    profile.conflict_peers.contains(&right_callee.compact)
                                }) || profiles.get(&right_callee.compact).is_some_and(|profile| {
                                    profile.conflict_peers.contains(&left_callee.compact)
                                });
                            assert!(!conflict, "conflicting callees run in parallel: {plan:?}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn small_profile_combinations_preserve_public_plan_invariants() {
    for conflict_mask in 0..8 {
        for isolated_callee in 0..=3 {
            for join_enabled in [false, true] {
                for fully_parallelizable in [false, true] {
                    for merge_threshold in [0, 16] {
                        let mut profiles = (1..=3)
                            .map(|callee| {
                                (
                                    callee,
                                    CalleeProfile {
                                        sequential_only: callee == isolated_callee,
                                        joinable: callee != 3,
                                        ..CalleeProfile::default()
                                    },
                                )
                            })
                            .collect::<BTreeMap<_, _>>();
                        for (bit, (left, right)) in [(1, 2), (1, 3), (2, 3)].into_iter().enumerate()
                        {
                            if conflict_mask & (1 << bit) != 0 {
                                profiles
                                    .get_mut(&left)
                                    .unwrap()
                                    .conflict_peers
                                    .insert(right);
                            }
                        }
                        let mut scheduler = scheduler::Greedy::with_config(scheduler::Config {
                            join_enabled,
                            merge_threshold,
                        });
                        for (callee, profile) in &profiles {
                            scheduler.set_profile(*callee, profile.clone());
                        }
                        let mut input = vec![
                            transaction(6, 1, 0, 1),
                            transaction(1, 1, 1, 2),
                            transaction(5, 2, 0, 2),
                            transaction(2, 2, 1, 3),
                            transaction(4, 3, 0, 3),
                            transaction(3, 3, 1, 1),
                        ];
                        input[1].meta.fully_parallelizable = fully_parallelizable;
                        let plan = scheduler.schedule(input.clone());
                        assert_plan_invariants(&input, &profiles, &plan);
                    }
                }
            }
        }
    }
}

mod model_tests {
    use crate::execution::workload::{Generation, ID, Job, JobSequence};
    use crate::orchestrator::meta::Meta;
    use crate::orchestrator::scheduler::sender::SenderNonceOffset;

    fn transaction(sender: u8, nonce: u64, id: u64) -> Job<()> {
        Job {
            tx: (),
            id: ID::new(0, id),
            sender: [sender; 20],
            nonce,
            is_l1_deposit: false,
            contract: None,
            triggers: Vec::new(),
            surcharge: Default::default(),
            meta: Meta {
                fully_parallelizable: true,
                ..Meta::default()
            },
        }
    }

    fn offset(sender: u8, offset: u64) -> SenderNonceOffset {
        SenderNonceOffset {
            sender: [sender; 20],
            offset,
        }
    }

    #[test]
    fn finalized_offsets_count_transactions_once_per_sender_and_sequence() {
        let generation = Generation::new(vec![
            JobSequence::new(vec![
                transaction(2, 11, 5),
                transaction(1, 10, 1),
                transaction(1, 20, 3),
                transaction(2, 22, 7),
            ]),
            JobSequence::new(vec![transaction(2, 0, 4), transaction(1, 30, 2)]),
            JobSequence::new(vec![transaction(3, 2, 8), transaction(1, 40, 6)]),
        ]);

        assert_eq!(
            generation.sequences[0].nonce_offsets,
            vec![offset(1, 0), offset(2, 1)]
        );
        assert_eq!(
            generation.sequences[1].nonce_offsets,
            vec![offset(1, 2), offset(2, 0)]
        );
        assert_eq!(
            generation.sequences[2].nonce_offsets,
            vec![offset(1, 3), offset(3, 0)]
        );
    }
}

mod policy_tests {
    use super::id;
    use crate::orchestrator::meta::Meta;
    use crate::orchestrator::scheduler::job_resolver::{ExecutionMode, JobResolver};
    use crate::orchestrator::scheduler::{CalleeProfile, ID, Job};
    use std::collections::{BTreeMap, BTreeSet};

    fn transaction(callee: u64, fully_parallelizable: bool) -> Job<()> {
        Job {
            tx: (),
            id: ID::new(0, callee),
            sender: [0; 20],
            nonce: 0,
            is_l1_deposit: false,
            contract: None,
            triggers: Vec::new(),
            surcharge: Default::default(),
            meta: Meta {
                fully_parallelizable,
                id: id(callee),
                ..Meta::default()
            },
        }
    }

    #[test]
    fn unilateral_edges_apply_to_both_callees_even_without_a_peer_profile() {
        let profiles = BTreeMap::from([(
            1,
            CalleeProfile {
                conflict_peers: BTreeSet::from([2]),
                ..Default::default()
            },
        )]);
        let index = JobResolver::new(&profiles);
        let left = index.resolve(transaction(1, false));
        let right = index.resolve(transaction(2, false));

        assert_eq!(left.conflict_peer_count(), 1);
        assert_eq!(right.conflict_peer_count(), 1);
        assert!(!left.can_share_batch_with(&right));
        assert!(!right.can_share_batch_with(&left));
    }

    #[test]
    fn parallel_override_preserves_join_and_respects_peer_isolation() {
        let profiles = BTreeMap::from([
            (
                1,
                CalleeProfile {
                    conflict_peers: BTreeSet::from([2]),
                    sequential_only: true,
                    joinable: true,
                    sequential: false,
                },
            ),
            (
                3,
                CalleeProfile {
                    sequential_only: true,
                    ..Default::default()
                },
            ),
        ]);
        let index = JobResolver::new(&profiles);
        let parallel = index.resolve(transaction(1, true));
        let constrained = index.resolve(transaction(2, false));
        let isolated = index.resolve(transaction(3, false));

        assert_eq!(parallel.mode, ExecutionMode::FullyParallel);
        assert!(parallel.joinable);
        assert!(parallel.can_share_batch_with(&constrained));
        assert!(constrained.can_share_batch_with(&parallel));
        assert!(!parallel.can_share_batch_with(&isolated));
        assert!(!isolated.can_share_batch_with(&parallel));
    }
}

mod queue_tests {
    // use super::id;
    use crate::orchestrator::meta::Meta;
    use crate::orchestrator::scheduler::job_resolver::JobResolver;
    use crate::orchestrator::scheduler::sender_batcher::SenderBatcher;
    use crate::orchestrator::scheduler::{CalleeProfile, ID, Job};
    use std::collections::{BTreeMap, BTreeSet};

    /// Builds a job for sender-queue tests.
    fn transaction(id: u64, sender: u8, nonce: u64, callee: u64) -> Job<()> {
        Job {
            tx: (),
            id: ID::new(0, id),
            sender: [sender; 20],
            nonce,
            is_l1_deposit: false,
            contract: None,
            triggers: Vec::new(),
            surcharge: Default::default(),
            meta: Meta {
                id: super::id(callee),
                ..Meta::default()
            },
        }
    }

    #[test]
    fn repeatedly_scans_heads_without_reordering_a_sender() {
        let profiles = BTreeMap::new();
        let conflicts = JobResolver::new(&profiles);
        let transactions = [
            transaction(10, 1, 2, 0),
            transaction(30, 1, 0, 0),
            transaction(20, 1, 1, 0),
            transaction(5, 2, 0, 0),
            transaction(50, 2, 1, 0),
        ];
        let mut queues = SenderBatcher::new(transactions.map(|tx| conflicts.resolve(tx)));

        let ids = queues
            .next_batch()
            .unwrap()
            .into_iter()
            .map(|tx| tx.job.id.global)
            .collect::<Vec<_>>();

        assert_eq!(ids, [5, 50, 30, 20, 10]);
        assert!(queues.next_batch().is_none());
    }

    #[test]
    fn a_conflicting_head_blocks_later_transactions_from_that_sender() {
        let profiles = BTreeMap::from([(
            1,
            CalleeProfile {
                conflict_peers: BTreeSet::from([2]),
                ..Default::default()
            },
        )]);
        let conflicts = JobResolver::new(&profiles);
        let transactions = [
            transaction(1, 1, 0, 1),
            transaction(2, 2, 0, 2),
            transaction(3, 2, 1, 3),
        ];
        let mut queues = SenderBatcher::new(transactions.map(|tx| conflicts.resolve(tx)));

        let first = queues.next_batch().unwrap();
        let second = queues.next_batch().unwrap();

        assert_eq!(first.len(), 1);
        assert_eq!(first[0].job.id.global, 1);
        assert_eq!(
            second
                .into_iter()
                .map(|tx| tx.job.id.global)
                .collect::<Vec<_>>(),
            [2, 3]
        );
        assert!(queues.next_batch().is_none());
    }
}

#[test]
fn scheduled_ids_preserve_block_identity() {
    let mut jobs = [transaction(8, 1, 0, 1), transaction(9, 2, 0, 2)];
    for job in &mut jobs {
        job.id.block = 42;
    }
    let plan = scheduler::Greedy::new().schedule(jobs);
    let scheduled: Vec<_> = plan
        .iter()
        .flat_map(|generation| &generation.sequences)
        .flat_map(|sequence| &sequence.jobs)
        .map(|job| job.id)
        .collect();
    assert_eq!(scheduled.len(), 2);
    assert!(scheduled.iter().all(|id| id.block == 42));
    assert_eq!(
        scheduled
            .iter()
            .map(|id| id.global)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([8, 9])
    );
    assert_ne!(ID::new(41, 8), ID::new(42, 8));
    assert_eq!(
        BTreeSet::from([ScheduleKey(ID::new(41, 8)), ScheduleKey(ID::new(42, 8))]).len(),
        2
    );
}

#[test]
fn a_joinable_callees_last_call_joins_its_other_calls_in_the_same_generation() {
    let mut scheduler = uncompacted_scheduler();
    scheduler.set_profile(
        1,
        CalleeProfile {
            joinable: true,
            ..CalleeProfile::default()
        },
    );
    scheduler.set_profile(
        2,
        CalleeProfile {
            joinable: true,
            ..CalleeProfile::default()
        },
    );

    let plan = scheduler.schedule([
        transaction(1, 1, 0, 1),
        transaction(2, 2, 0, 1),
        transaction(3, 3, 0, 1),
        transaction(4, 4, 0, 2),
    ]);

    // Calls 1 and 2 run in parallel, 3 joins them in the next generation, and 4, its callee's
    // only call, joins itself in place.
    assert_eq!(plan.len(), 2);
    assert_eq!(ids(&plan[1]), vec![3]);
    assert_eq!(plan[1].deferred, BTreeSet::from([3]));
    let joined = plan[0]
        .sequences
        .iter()
        .flat_map(|sequence| &sequence.jobs)
        .filter(|transaction| transaction.meta.in_join_phase)
        .map(|transaction| transaction.id.global)
        .collect::<BTreeSet<_>>();
    assert_eq!(joined, BTreeSet::from([4]));
}

#[test]
fn sequential_calls_and_their_senders_later_jobs_run_last_in_block_order() {
    let mut scheduler = scheduler::Greedy::new();
    scheduler.set_profile(
        1,
        CalleeProfile {
            sequential: true,
            ..CalleeProfile::default()
        },
    );
    scheduler.set_profile(2, CalleeProfile::default());

    let plan = scheduler.schedule([
        transaction(1, 1, 0, 2),
        transaction(2, 1, 1, 1),
        transaction(3, 2, 0, 1),
        transaction(4, 3, 0, 2),
        transaction(5, 1, 2, 2),
    ]);

    // Sender 1's first job runs in parallel; its sequential call and later job follow it last,
    // interleaved with sender 2's call in block order.
    assert_eq!(plan.len(), 2);
    assert_eq!(ids(&plan[0]), vec![1, 4]);
    let last = plan.last().unwrap();
    assert_eq!(last.sequences.len(), 1);
    assert_eq!(
        last.sequences[0]
            .jobs
            .iter()
            .map(|job| job.id.global)
            .collect::<Vec<_>>(),
        vec![2, 3, 5]
    );
    assert!(last.deferred.is_empty());
}

#[test]
fn each_job_gets_the_surcharge_of_its_peers_or_of_running_last() {
    let mut scheduler = scheduler::Greedy::new();
    scheduler.set_profile(
        1,
        CalleeProfile {
            sequential: true,
            ..CalleeProfile::default()
        },
    );
    scheduler.set_profile(
        2,
        CalleeProfile {
            conflict_peers: BTreeSet::from([3, 4, 5, 6]),
            ..CalleeProfile::default()
        },
    );

    let plan = scheduler.schedule([
        transaction(1, 1, 0, 2),
        transaction(2, 1, 1, 1),
        transaction(3, 1, 2, 3),
        transaction(4, 2, 0, 7),
    ]);

    // Job 1's callee has four peers; job 2 is a sequential call and job 3 is moved behind it;
    // job 4 is conflict free.
    let surcharges = plan
        .iter()
        .flat_map(|generation| &generation.sequences)
        .flat_map(|sequence| &sequence.jobs)
        .map(|job| (job.id.global, job.surcharge))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        surcharges,
        BTreeMap::from([
            (1, Surcharge::from_conflict_peers(4)),
            (2, Surcharge::sequential()),
            (3, Surcharge::moved()),
            (4, Surcharge::default()),
        ])
    );
}

#[test]
fn sequential_calls_run_after_joiners() {
    let mut scheduler = scheduler::Greedy::new();
    scheduler.set_profile(
        1,
        CalleeProfile {
            joinable: true,
            ..CalleeProfile::default()
        },
    );
    scheduler.set_profile(
        2,
        CalleeProfile {
            sequential: true,
            joinable: true,
            ..CalleeProfile::default()
        },
    );

    let plan = scheduler.schedule([
        transaction(1, 1, 0, 2),
        transaction(2, 2, 0, 1),
        transaction(3, 3, 0, 1),
    ]);

    // Call 3 joins call 2; a joiner runs as a sequence of its own, so the sequential call gets a
    // generation after it, joining itself.
    assert_eq!(plan.len(), 3);
    assert_eq!(ids(&plan[1]), vec![3]);
    assert_eq!(plan[1].deferred, BTreeSet::from([3]));
    let sequential = &plan[2].sequences[0].jobs[0];
    assert_eq!(sequential.id.global, 1);
    assert!(sequential.meta.in_join_phase);
    assert_eq!((sequential.id.generation, sequential.id.sequence), (2, 0));
}

#[test]
fn sequential_calls_join_a_last_generation_that_is_already_one_sequence() {
    let mut scheduler = scheduler::Greedy::new();
    scheduler.set_profile(
        1,
        CalleeProfile {
            sequential: true,
            ..CalleeProfile::default()
        },
    );
    scheduler.set_profile(2, CalleeProfile::default());

    let plan = scheduler.schedule([transaction(1, 1, 0, 2), transaction(2, 2, 0, 1)]);

    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].sequences.len(), 1);
    assert_eq!(
        plan[0].sequences[0]
            .jobs
            .iter()
            .map(|job| job.id.global)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
}

#[test]
fn no_sequential_calls_add_no_generation() {
    let mut scheduler = scheduler::Greedy::new();
    scheduler.set_profile(1, CalleeProfile::default());

    let plan = scheduler.schedule([transaction(1, 1, 0, 1), transaction(2, 2, 0, 1)]);

    assert_eq!(plan.len(), 1);
    assert_eq!(ids(&plan[0]), vec![1, 2]);
}
