use crate::orchestrator::scheduler;
use std::collections::BTreeMap;

use super::job_resolver::{ExecutionMode, ResolvedJob};
use super::sender::Sender;
use crate::execution::workload::{Generation, Job, JobSequence};

type NonceKey = (u64, u64);

/// Draft execution plan used during scheduling before finalization.
pub(super) struct DraftPlan<'a, Tx = ()> {
    generations: Vec<DraftGeneration<'a, Tx>>,
    /// The generation after the last batch's, holding its joiners until the next batch joins them.
    next: DraftGeneration<'a, Tx>,
}

struct DraftGeneration<'a, Tx = ()> {
    sequences: Vec<DraftSequence<'a, Tx>>,
    /// Each joiner's global index, with the global indexes of its triggers in the previous
    /// generation.
    triggers: BTreeMap<u64, Vec<u64>>,
}

impl<'a, Tx> Default for DraftPlan<'a, Tx> {
    fn default() -> Self {
        Self {
            generations: Vec::new(),
            next: DraftGeneration::default(),
        }
    }
}

impl<'a, Tx> Default for DraftGeneration<'a, Tx> {
    fn default() -> Self {
        Self {
            sequences: Vec::new(),
            triggers: BTreeMap::new(),
        }
    }
}

struct DraftSequence<'a, Tx = ()> {
    transactions: Vec<DraftTransaction<'a, Tx>>,
}

struct DraftTransaction<'a, Tx = ()> {
    job: ResolvedJob<'a, Tx>,
    in_join_phase: bool,
}

impl<'a, Tx> DraftTransaction<'a, Tx> {
    /// Returns the sender address used to group jobs and compare nonce order.
    fn sender(&self) -> Sender {
        self.job.job.sender
    }

    /// Returns the nonce and transaction ID, using the ID to break equal-nonce ties.
    fn nonce_key(&self) -> NonceKey {
        (self.job.job.nonce, self.job.job.id.global)
    }

    /// Copies the planned join-phase flag into the job and drops its resolved policy.
    fn finalize(self) -> Job<Tx> {
        let mut transaction = self.job.job;
        transaction.meta.in_join_phase = self.in_join_phase;
        transaction
    }
}

impl<'a, Tx> DraftSequence<'a, Tx> {
    /// Starts a sequence with one resolved job and its planned join-phase flag.
    fn from_job(job: ResolvedJob<'a, Tx>, in_join_phase: bool) -> Self {
        Self {
            transactions: vec![DraftTransaction { job, in_join_phase }],
        }
    }

    /// Reports whether any pair of jobs across the two sequences cannot run in parallel.
    fn conflicts_with(&self, other: &Self) -> bool {
        self.transactions.iter().any(|left| {
            other
                .transactions
                .iter()
                .any(|right| !left.job.can_share_batch_with(&right.job))
        })
    }

    /// Finalizes jobs in their existing order; the generation assigns nonce offsets later.
    fn finalize(self) -> JobSequence<Tx> {
        JobSequence::new(
            self.transactions
                .into_iter()
                .map(DraftTransaction::finalize)
                .collect(),
        )
    }
}

impl<'a, Tx> DraftGeneration<'a, Tx> {
    /// Iterates over every transaction, visiting sequences in their stored order.
    fn transactions(&self) -> impl Iterator<Item = &DraftTransaction<'_, Tx>> {
        self.sequences
            .iter()
            .flat_map(|sequence| &sequence.transactions)
    }

    /// Counts all transactions across this generation's sequences.
    fn job_count(&self) -> usize {
        self.sequences
            .iter()
            .map(|sequence| sequence.transactions.len())
            .sum::<usize>()
    }

    /// Reports whether another sequence here contains a same-sender predecessor.
    /// `src_seq_ind` selects the source sequence considered for moving; its own
    /// transactions are excluded because they move together. Order is by nonce, then ID.
    fn has_earlier_sender_transaction(&self, src_seq_ind: usize) -> bool {
        let src_seq = &self.sequences[src_seq_ind]; // candidate sequence
        self.sequences.iter().enumerate().any(|(index, remaining)| {
            index != src_seq_ind
                && remaining.transactions.iter().any(|earlier| {
                    src_seq.transactions.iter().any(|moving| {
                        earlier.sender() == moving.sender()
                            && earlier.nonce_key() < moving.nonce_key()
                    })
                })
        })
    }

    /// Checks whether appending the candidate keeps each sender's nonce span contiguous.
    /// Rejects a merge if another destination sequence contains a same-sender transaction
    /// whose nonce key falls between the first and last keys in the merged sequence.
    fn preserves_nonce_spans(&self, destination: usize, candidate: &DraftSequence<'_, Tx>) -> bool {
        let mut spans = BTreeMap::<Sender, (NonceKey, NonceKey)>::new();
        for transaction in self.sequences[destination]
            .transactions
            .iter()
            .chain(&candidate.transactions)
        {
            spans
                .entry(transaction.sender())
                .and_modify(|(first, last)| {
                    *first = (*first).min(transaction.nonce_key());
                    *last = (*last).max(transaction.nonce_key());
                })
                .or_insert_with(|| {
                    let key = transaction.nonce_key();
                    (key, key)
                });
        }

        !self.sequences.iter().enumerate().any(|(index, sequence)| {
            index != destination
                && sequence.transactions.iter().any(|transaction| {
                    spans
                        .get(&transaction.sender())
                        .is_some_and(|(first, last)| {
                            *first < transaction.nonce_key() && transaction.nonce_key() < *last
                        })
                })
        })
    }

    /// Finds a target sequence in this earlier generation for `source.sequences[source_seq_ind]`.
    /// Returns its index only when exactly one sequence conflicts with the candidate and
    /// the size, execution-mode, join, and sender-order checks allow the merge.
    /// Returns `None` otherwise. The whole source sequence is considered; this function
    /// only checks eligibility, while `merge_into` performs the move.
    fn find_merge_target(
        &self,
        source: &Self,
        source_seq_ind: usize,
        config: &scheduler::Config,
    ) -> Option<usize> {
        if self.job_count() >= config.merge_threshold {
            return None;
        }

        // Preserve isolated and join boundaries: triggers and joiners stay in their generations.
        if self
            .transactions()
            .any(|transaction| transaction.job.mode == ExecutionMode::Isolated)
        {
            return None;
        }
        let candidate = &source.sequences[source_seq_ind];
        if candidate.transactions.iter().any(|transaction| {
            transaction.job.mode == ExecutionMode::Isolated
                || (config.join_enabled && transaction.job.joinable)
        }) {
            return None;
        }

        if source.has_earlier_sender_transaction(source_seq_ind) {
            return None;
        }

        // Serializing after exactly one conflicting sequence removes the conflict
        // without preventing the other destination sequences from running in parallel.
        let mut conflicts = self
            .sequences
            .iter()
            .enumerate()
            .filter(|(_, sequence)| candidate.conflicts_with(sequence))
            .map(|(index, _)| index);
        let destination = conflicts.next()?;
        // A joiner runs as a sequence of its own.
        if conflicts.next().is_some()
            || self.sequences[destination]
                .transactions
                .iter()
                .any(|transaction| self.triggers.contains_key(&transaction.job.job.id.global))
            || !self.preserves_nonce_spans(destination, candidate)
        {
            return None;
        }
        Some(destination)
    }

    /// Moves eligible sequences from this source generation into the preceding generation.
    /// Each sequence is removed as a whole and appended to its target in transaction order.
    /// Sequences that cannot merge stay here and continue to constrain later candidates.
    fn merge_into(&mut self, destination: &mut Self, config: &scheduler::Config) {
        let mut source_seq_ind = 0;
        while source_seq_ind < self.sequences.len() {
            match destination.find_merge_target(self, source_seq_ind, config) {
                Some(destination_index) => {
                    let sequence = self.sequences.remove(source_seq_ind);
                    destination.sequences[destination_index]
                        .transactions
                        .extend(sequence.transactions);
                    // Removal shifts the next candidate into the same index.
                }
                None => source_seq_ind += 1,
            }
        }
    }

    /// Whether the generation is one sequence without a joiner.
    fn is_sequential(&self) -> bool {
        self.sequences.len() == 1 && self.triggers.is_empty()
    }

    /// Sorts sequences by their first transaction ID, finalizes their jobs, and computes
    /// sender nonce offsets using the completed generation layout.
    fn finalize(mut self) -> Generation<Tx> {
        self.sequences
            .sort_unstable_by_key(|sequence| sequence.transactions[0].job.job.id.global);
        let mut generation = Generation::new(
            self.sequences
                .into_iter()
                .map(DraftSequence::finalize)
                .collect(),
        );
        generation.triggers = self.triggers;
        generation
    }
}

impl<'a, Tx> DraftPlan<'a, Tx> {
    /// Appends a generation for a conflict-compatible batch, joined by the previous batch's
    /// joiners when they can share it, else after their own generation. With joins enabled, each joinable callee called more than once joins its calls on
    /// its last call whose sender has no later job in the batch: that joiner is held back into the
    /// next generation as a sequence of its own, recording the other calls as its triggers. Every
    /// other call to a joinable callee joins itself.
    pub(super) fn push_batch(
        &mut self,
        batch: Vec<ResolvedJob<'a, Tx>>,
        config: &scheduler::Config,
    ) {
        // Each joinable callee's calls, and each sender's last job, in the batch.
        let mut calls = BTreeMap::<u64, Vec<(u64, Sender)>>::new();
        let mut last_jobs = BTreeMap::<Sender, u64>::new();
        for job in &batch {
            last_jobs.insert(job.job.sender, job.job.id.global);
            if config.join_enabled
                && job.joinable
                && let Some(callee) = job.job.id()
            {
                calls
                    .entry(callee.compact)
                    .or_default()
                    .push((job.job.id.global, job.job.sender));
            }
        }
        let joiners = calls
            .iter()
            .filter(|(_, calls)| calls.len() > 1)
            .filter_map(|(callee, calls)| {
                calls
                    .iter()
                    .rev()
                    .find(|(global, sender)| last_jobs[sender] == *global)
                    .map(|(global, _)| (*callee, *global))
            })
            .collect::<BTreeMap<_, _>>();

        // The previous batch's joiners join this batch's generation, unless one can't share it.
        let mut generation = std::mem::take(&mut self.next);
        if generation
            .transactions()
            .any(|held| batch.iter().any(|job| !held.job.can_share_batch_with(job)))
        {
            self.push_generation(generation);
            generation = DraftGeneration::default();
        }
        for job in batch {
            let callee = job.job.id().map(|callee| callee.compact);
            match callee.and_then(|callee| joiners.get(&callee).map(|joiner| (callee, *joiner))) {
                Some((callee, joiner)) if joiner == job.job.id.global => {
                    let triggers = calls[&callee]
                        .iter()
                        .map(|(global, _)| *global)
                        .filter(|global| *global != joiner)
                        .collect();
                    self.next.triggers.insert(joiner, triggers);
                    self.next.sequences.push(DraftSequence::from_job(job, true));
                }
                Some(_) => generation
                    .sequences
                    .push(DraftSequence::from_job(job, false)),
                None => {
                    let in_join_phase = job.joinable;
                    generation
                        .sequences
                        .push(DraftSequence::from_job(job, in_join_phase));
                }
            }
        }
        self.push_generation(generation);
    }

    /// Appends the generation only if it contains at least one sequence.
    fn push_generation(&mut self, generation: DraftGeneration<'a, Tx>) {
        if !generation.sequences.is_empty() {
            self.generations.push(generation);
        }
    }

    /// Appends the last batch's joiners as the final generation, then reduces execution rounds by
    /// merging into the immediately preceding retained generation. Drops generations emptied by
    /// merging; partially merged generations remain as boundaries for subsequent moves. A zero
    /// merge threshold disables merging.
    pub(super) fn compact(&mut self, config: &scheduler::Config) {
        let next = std::mem::take(&mut self.next);
        self.push_generation(next);
        if config.merge_threshold == 0 {
            return;
        }

        let mut compacted = Vec::<DraftGeneration<'a, Tx>>::with_capacity(self.generations.len());
        for mut source in self.generations.drain(..) {
            if let Some(previous) = compacted.last_mut() {
                source.merge_into(previous, config);
            }
            // A partially merged generation stays as the next merge destination.
            if !source.sequences.is_empty() {
                compacted.push(source);
            }
        }
        self.generations = compacted;
    }

    /// Appends `jobs` as the last generation: one sequence in the given order, each joinable call
    /// joining itself. Nothing is appended for no jobs.
    pub(super) fn push_last(&mut self, jobs: Vec<ResolvedJob<'a, Tx>>) {
        let transactions = jobs
            .into_iter()
            .map(|job| DraftTransaction {
                in_join_phase: job.joinable,
                job,
            })
            .collect::<Vec<_>>();
        if !transactions.is_empty() {
            self.generations.push(DraftGeneration {
                sequences: vec![DraftSequence { transactions }],
                triggers: BTreeMap::new(),
            });
        }
    }

    /// Merges consecutive sequential generations into one sequence, in order.
    pub(super) fn merge_sequential(&mut self) {
        let mut merged = Vec::<DraftGeneration<'a, Tx>>::with_capacity(self.generations.len());
        for mut generation in self.generations.drain(..) {
            match merged.last_mut() {
                Some(previous) if previous.is_sequential() && generation.is_sequential() => {
                    previous.sequences[0]
                        .transactions
                        .append(&mut generation.sequences[0].transactions)
                }
                _ => merged.push(generation),
            }
        }
        self.generations = merged;
    }

    /// Builds the public plan in generation order, finalizing each generation's jobs
    /// and sender nonce offsets after all layout changes are complete.
    /// Finalizes the scheduler's mutable draft into generations.
    pub(super) fn finalize(self) -> Vec<Generation<Tx>> {
        self.generations
            .into_iter()
            .map(DraftGeneration::finalize)
            .collect()
    }
}
