/// The original and current states of a tracked value.
#[derive(Clone, PartialEq)]
pub struct ValueSnapshots<T0, T1> {
    pub(crate) original: T0,
    pub(crate) current: T1,
}

impl<T0: Clone, T1: Clone> ValueSnapshots<T0, T1> {
    /// Creates snapshots by cloning the original and current states.
    pub fn from_refs(original: &T0, current: &T1) -> Self {
        Self {
            original: original.clone(),
            current: current.clone(),
        }
    }
}

/// An arithmetic operation used by numeric and set CRDT deltas.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeltaOp<T> {
    Add(T),
    Sub(T),
}
