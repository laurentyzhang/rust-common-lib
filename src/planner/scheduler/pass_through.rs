use super::config::Scheduler;
use crate::execution::workload::{Generation, Job, JobSequence};

/// Passes jobs through in one generation with each job in its own sequence.
#[derive(Clone, Copy, Debug, Default)]
pub struct PassThrough;

impl PassThrough {
    /// Creates a pass-through scheduler.
    pub fn new() -> Self {
        Self
    }
}

impl<Tx> Scheduler<Tx> for PassThrough {
    /// Places each job in its own sequence within one generation.
    fn schedule(&self, jobs: impl IntoIterator<Item = Job<Tx>>) -> Vec<Generation<Tx>> {
        let sequences = jobs
            .into_iter()
            .map(|job| JobSequence::new(vec![job]))
            .collect::<Vec<_>>();

        if sequences.is_empty() {
            Vec::new()
        } else {
            let mut generation = Generation::new(sequences);
            generation.assign_ids(0);
            vec![generation]
        }
    }
}
