use crate::execution::workload::{Generation, Job};

/// Options for the scheduler's planning passes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    /// Enable the join phase for callees whose profiles support it.
    pub join_enabled: bool,
    /// Maximum transaction count in a generation considered for compaction.
    /// Zero disables compaction.
    pub merge_threshold: usize,
}

impl Default for Config {
    /// Enables joins and sets the generation compaction threshold to 16 jobs.
    fn default() -> Self {
        Self {
            join_enabled: true,
            merge_threshold: 16,
        }
    }
}

pub trait Scheduler<Tx> {
    fn schedule(&self, transactions: impl IntoIterator<Item = Job<Tx>>) -> Vec<Generation<Tx>>;
}
