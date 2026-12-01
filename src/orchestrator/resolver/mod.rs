mod checker;
pub mod checkers;
pub mod detector;
mod diagnostic;
mod reason;
mod selection;
pub mod verdict;

pub use checker::Checker;
pub use detector::ConflictDetector;
pub use diagnostic::{Diagnostic, TransactionConflictReport};
pub use reason::{AccessConflict, Reason};
pub use verdict::{CommitDecision, CommitVerdict, accepted_ids, rejected_ids};

#[cfg(test)]
#[path = "tests/resolver.rs"]
mod tests;
