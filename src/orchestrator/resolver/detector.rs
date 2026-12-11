use super::{Checker, CommitDecision, CommitVerdict, Diagnostic, Expansion, Reason, selection};
use crate::crdt;
use crate::crdt::codecs::abi;
use crate::crdt::state::{Tracked, status::Status, value::ValueSnapshots};
use crate::execution::output::ExecutionOutput;
use crate::execution::scalar;
use crate::orchestrator::resolver::checkers;
use crate::orchestrator::scheduler::{ID, ScheduleKey};
use crate::store::key::Key;
use alloy_primitives::{I256, U256};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Coordinates gas-limit, access, and numeric checks and combines their results.
pub struct ConflictDetector {
    gas_limit_checker: checkers::GasLimit,
    access_checker: checkers::Access,
    i256_checker: checkers::Sum<Key, I256>,
    u256_checker: checkers::Sum<Key, U256>,
    u64_checker: checkers::Sum<Key, u64>,
    gas_lookup: BTreeMap<ScheduleKey, u64>,
    expansions: Vec<Box<dyn Expansion>>,
}

impl ConflictDetector {
    /// Creates a detector; each of `expansions` adds the records a batch's records imply before the
    /// per-key checks.
    pub fn new(expansions: Vec<Box<dyn Expansion>>) -> Self {
        Self {
            gas_limit_checker: checkers::GasLimit::new(u64::MAX),
            access_checker: checkers::Access::new(),
            i256_checker: checkers::Sum::new(),
            u256_checker: checkers::Sum::new(),
            u64_checker: checkers::Sum::new(),
            gas_lookup: BTreeMap::new(),
            expansions,
        }
    }

    pub fn set_gas_limit(&mut self, remaining_gas: u64) {
        self.gas_limit_checker.gas_limit = remaining_gas;
    }

    fn accumulate(&mut self) -> Vec<Vec<(ID, u64)>> {
        // Group jobs by their scheduled sequence.
        let mut sequences = Vec::<Vec<(ID, u64)>>::new();
        let mut previous = None;
        for (key, gas) in std::mem::take(&mut self.gas_lookup) {
            let id = key.0;
            let sequence = (id.block, id.generation, id.sequence);
            if previous != Some(sequence) {
                sequences.push(Vec::new());
                previous = Some(sequence);
            }
            let jobs = sequences.last_mut().unwrap();
            let cumulative = jobs.last().map_or(0, |(_, gas)| *gas) + gas;
            jobs.push((id, cumulative));
        }
        sequences
    }

    /// Rebuilds `job`'s scalar from its slots' (original, current) words in Min, Max, Value,
    /// PosDelta, NegDelta order: the value it started from, and its own change as the delta. An
    /// account's balance or nonce takes the type's bounds.
    fn rebuild<T>(
        job: &ExecutionOutput<Key, Tracked<Status, Status>>,
        [min, max, value, pos, neg]: [(U256, U256); 5],
        flag: scalar::Flag,
    ) -> Option<ExecutionOutput<Key, Tracked<Status, crdt::Scalar<T>>>>
    where
        T: abi::Codec,
    {
        // The value with the pending deltas before (or after) the job folded in.
        let folded = |pos, neg| {
            let scalar = scalar::Scalar::decode::<T>([min.1, max.1, value.1, pos, neg]).ok()?;
            match scalar.delta {
                Some(delta) => T::checked_apply(scalar.value, &delta).map(|value| (scalar, value)),
                None => Some((scalar.clone(), scalar.value)),
            }
        };
        let (start, base) = folded(pos.0, neg.0)?;
        let (_, after) = folded(pos.1, neg.1)?;
        let (min, max) = match flag {
            scalar::Flag::User => (start.min, start.max),
            _ => (T::MIN, T::MAX),
        };
        Some(
            job.clone_with_data(job.data.clone_with_states(ValueSnapshots {
                original: job.data.value.original.clone(),
                current: crdt::Scalar {
                    min,
                    max,
                    value: base,
                    delta: (after != base).then(|| T::delta_between(base, after)),
                },
            })),
        )
    }
}

impl Checker<Key> for ConflictDetector {
    fn import(&mut self, executed_jobs: Vec<ExecutionOutput<Key, Tracked<Status, Status>>>) {
        self.gas_limit_checker.import(&executed_jobs);
        let mut i256_records = Vec::new();
        let mut u256_records = Vec::new();
        let mut u64_records = Vec::new();
        // Each job's records, for finding a scalar's other slots.
        let records: HashMap<_, _> = executed_jobs
            .iter()
            .map(|job| ((job.id, &job.key), &job.data))
            .collect();
        // A status's word: a slot's value, or zero.
        let words = |data: &Tracked<Status, Status>| {
            let word = |status: &Status| match status {
                Status::Value(word) => *word,
                Status::Tag(_) => U256::ZERO,
            };
            (word(&data.value.original), word(&data.value.current))
        };
        for job in &executed_jobs {
            self.gas_lookup
                .entry(ScheduleKey(job.id))
                .or_insert(job.gas_used); // Insert gas used for this job if not already present.

            for expansion in &mut self.expansions {
                expansion.import(job);
            }

            let Key::Storage(owner, slot) = job.key else {
                continue;
            };
            let Some((kind, flag, property, _)) = scalar::KeyCodec::decode(slot) else {
                continue;
            };
            if property != scalar::Property::Value as u8 {
                continue;
            }
            let zero = (U256::ZERO, U256::ZERO);
            let slots = if flag == scalar::Flag::User {
                let keys = scalar::Scalar::new(slot);
                [
                    keys.min,
                    keys.max,
                    keys.value,
                    keys.pos_delta,
                    keys.neg_delta,
                ]
                .map(|key| {
                    records
                        .get(&(job.id, &Key::Storage(owner, key)))
                        .map_or(zero, |data| words(data))
                })
            } else {
                // An account's balance or nonce: its record holds the value before and after.
                let (before, after) = words(&job.data);
                [
                    zero,
                    zero,
                    (before, before),
                    (U256::ZERO, after.wrapping_sub(before)),
                    zero,
                ]
            };
            match kind {
                scalar::Kind::I256 => i256_records.extend(Self::rebuild::<I256>(job, slots, flag)),
                scalar::Kind::U256 => u256_records.extend(Self::rebuild::<U256>(job, slots, flag)),
                scalar::Kind::U64 => u64_records.extend(Self::rebuild::<u64>(job, slots, flag)),
            }
        }
        drop(records);
        self.access_checker.import(executed_jobs);
        self.i256_checker.import(i256_records);
        self.u256_checker.import(u256_records);
        self.u64_checker.import(u64_records);
    }

    /// Consumes the batch and returns job verdicts with conflict diagnostics.
    /// Accepts a single sequence directly; otherwise checks gas and conflicts.
    fn check(&mut self) -> Vec<CommitVerdict<Key>> {
        for expansion in &mut self.expansions {
            self.access_checker.import(expansion.expand());
        }

        let sequences = self.accumulate();

        let mut diagnostics = self.gas_limit_checker.check::<Key>();
        let dropped: BTreeSet<_> = diagnostics.iter().map(|diagnostic| diagnostic.id).collect();

        // Check general accesses and signed/unsigned numeric bounds concurrently.
        let (access, (i256, (u256, u64))) = rayon::join(
            || self.access_checker.check(diagnostics.clone()),
            || {
                rayon::join(
                    || self.i256_checker.check_bounds(diagnostics.clone()),
                    || {
                        rayon::join(
                            || self.u256_checker.check_bounds(diagnostics.clone()),
                            || self.u64_checker.check_bounds(diagnostics.clone()),
                        )
                    },
                )
            },
        );

        // Keep all diagnostic types for selecting accepted sequence prefixes.
        diagnostics.extend(access.into_iter().chain(i256).chain(u256).chain(u64));

        // Only access conflicts allow selection to reject either endpoint.
        let pairs: BTreeSet<_> = diagnostics
            .iter()
            .filter(|diagnostic| matches!(&diagnostic.reason, Reason::AccessConflict(_, _)))
            .flat_map(|diagnostic| {
                diagnostic
                    .peers
                    .iter()
                    .map(move |&peer| (diagnostic.id.min(peer), diagnostic.id.max(peer)))
            })
            .collect();

        // resolve conflicts and dependencies to determine accepted jobs in each sequence.
        // downstream jobs in each sequence may be rejected based on the first failure.
        let accepted = selection::resolve_conflicts_and_dependencies(
            &sequences,
            &pairs,
            dropped
                .iter()
                .copied()
                .chain(diagnostics.iter().filter_map(|diagnostic| {
                    matches!(&diagnostic.reason, Reason::NumericError(_, _))
                        .then_some(diagnostic.id)
                })),
        );

        let mut verdicts: BTreeMap<_, _> = sequences
            .iter()
            .flatten()
            .map(|&(id, _)| {
                let verdict = CommitVerdict {
                    id,
                    decision: if dropped.contains(&id) {
                        CommitDecision::Dropped
                    } else if accepted.contains(&id) {
                        CommitDecision::Accepted
                    } else {
                        CommitDecision::Rejected
                    },
                    conflicts: Vec::new(),
                };
                (id, verdict)
            })
            .collect();

        // Keep one entry per related job and reason.
        for Diagnostic {
            id,
            peers: mut related,
            reason,
        } in diagnostics
        {
            related.sort_unstable();
            related.dedup();
            let conflicts = &mut verdicts.get_mut(&id).unwrap().conflicts;
            if related.is_empty() {
                if !conflicts
                    .iter()
                    .any(|(peer, existing)| *peer == id && *existing == reason)
                {
                    conflicts.push((id, reason));
                }
            } else {
                for peer in related {
                    if !conflicts.iter().any(|(existing_peer, existing)| {
                        *existing_peer == peer && *existing == reason
                    }) {
                        conflicts.push((peer, reason.clone()));
                    }
                }
            }
        }
        // Ensure every reported peer link is visible from both endpoints, even
        // when only one endpoint received a detailed diagnostic.
        let links: Vec<_> = verdicts
            .iter()
            .flat_map(|(id, verdict)| {
                verdict
                    .conflicts
                    .iter()
                    .filter_map(move |(peer, _)| (*peer != *id).then_some((*id, *peer)))
            })
            .collect();
        for (id, peer) in links {
            let conflicts = &mut verdicts.get_mut(&peer).unwrap().conflicts;
            if !conflicts
                .iter()
                .any(|(existing_peer, _)| *existing_peer == id)
            {
                conflicts.push((id, Reason::None));
            }
        }
        // BTreeMap iteration returns verdicts ordered by job ID.
        verdicts.into_values().collect()
    }
}
