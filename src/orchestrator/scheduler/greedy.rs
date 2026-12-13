use crate::orchestrator::scheduler;
use std::collections::{BTreeMap, BTreeSet};

use super::config::Scheduler;
use super::draft::DraftPlan;
use super::job_resolver::JobResolver;
use super::sender::Sender;
use super::sender_batcher::SenderBatcher;
use super::store::CalleeProfile;
use crate::execution::workload::{Generation, Job};
use crate::orchestrator::planner::Surcharge;

/// Greedy transaction planner driven by caller-supplied callee profiles.
///
/// Profile loading, persistence, and execution belong to the caller. Each call
/// resolves a consistent policy snapshot and finalizes nonce setup only after
/// all changes to the plan's layout are complete.
#[derive(Default)]
pub struct Greedy {
    profiles: BTreeMap<u64, CalleeProfile>,
    config: scheduler::Config,
}

impl Greedy {
    /// Creates a scheduler with default planning options and no callee profiles.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a scheduler with the supplied planning options and no callee profiles.
    pub fn with_config(config: scheduler::Config) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    /// Returns the active planning configuration.
    pub fn config(&self) -> &scheduler::Config {
        &self.config
    }

    /// Inserts or replaces the callee profile used by subsequent scheduling calls.
    pub fn set_profile(&mut self, callee: u64, profile: CalleeProfile) {
        self.profiles.insert(callee, profile);
    }

    pub fn add_conflict_peers(&mut self, callee: u64, peers: BTreeSet<u64>) {
        self.profiles
            .entry(callee)
            .or_default()
            .conflict_peers
            .extend(peers);
    }

    pub fn set_sequential_only(&mut self, callee: u64) {
        self.profiles.entry(callee).or_default().sequential_only = true;
    }

    pub fn set_joinable(&mut self, callee: u64, joinable: bool) {
        self.profiles.entry(callee).or_default().joinable = joinable;
    }
}

impl<Tx> Scheduler<Tx> for Greedy {
    /// Builds and compacts an execution plan using the current callee profiles.
    /// Orders each sender's jobs by nonce, then ID, and applies the configured
    /// join rules. A call to a sequential callee and its sender's later jobs run last, as one
    /// sequence in block order. Consecutive sequential generations merge into one sequence. Sets
    /// each job's surcharge: by its conflict peers, or the sequential ones' when it runs last.
    /// Finalizes each sequence's nonce offsets after compaction.
    fn schedule(&self, txs: impl IntoIterator<Item = Job<Tx>>) -> Vec<Generation<Tx>> {
        let resolver = JobResolver::new(&self.profiles);
        let jobs = txs
            .into_iter()
            .map(|job| resolver.resolve(job))
            .collect::<Vec<_>>();
        // Each sender's first sequential call, by nonce, then ID.
        let mut first = BTreeMap::<Sender, (u64, u64)>::new();
        for job in jobs.iter().filter(|job| job.sequential) {
            let key = (job.job.nonce, job.job.id.global);
            first
                .entry(job.job.sender)
                .and_modify(|first| *first = (*first).min(key))
                .or_insert(key);
        }
        let (mut last, mut jobs): (Vec<_>, Vec<_>) = jobs.into_iter().partition(|job| {
            first
                .get(&job.job.sender)
                .is_some_and(|first| (job.job.nonce, job.job.id.global) >= *first)
        });
        last.sort_unstable_by_key(|job| job.job.id.global);
        for job in &mut jobs {
            job.job.surcharge = Surcharge::from_conflict_peers(job.conflict_peer_count() as u64);
        }
        for job in &mut last {
            job.job.surcharge = match job.sequential {
                true => Surcharge::sequential(),
                false => Surcharge::moved(),
            };
        }

        let mut batches = SenderBatcher::new(jobs);
        let mut plan = DraftPlan::default();
        while let Some(batch) = batches.next_batch() {
            plan.push_batch(batch, &self.config);
        }
        plan.compact(&self.config);
        plan.push_last(last);
        plan.merge_sequential();
        let mut plan = plan.finalize();
        for (generation, scheduled) in plan.iter_mut().enumerate() {
            scheduled.assign_ids(generation as u64);
        }
        plan
    }
}
