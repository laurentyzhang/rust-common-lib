/// A CRDT over value `T` with pending delta `D`, taking incoming deltas of `I`.
pub trait Crdt<T: ?Sized + PartialEq, D: ?Sized + PartialEq, I: ?Sized = D>: PartialEq {
    type Error;

    fn value(&self) -> Option<&T>;
    fn delta(&self) -> Option<&D>;
    /// Merges `delta` into the pending delta; returns whether the pending delta changed.
    fn add_delta(&mut self, delta: &I) -> Result<bool, Self::Error>;
    /// Applies the pending delta and clears it; returns the applied value.
    fn apply_delta(&mut self) -> Result<&Self, Self::Error>;
    fn bounds(&self) -> Option<(&T, &T)>;
    /// Whether `self` and `other` have the same base, ignoring their pending deltas.
    fn equal_base(&self, other: &Self) -> bool;
}

pub trait CacheableCrdt<T: ?Sized + PartialEq, D: ?Sized + PartialEq>: Crdt<T, D> {
    fn cache_weight(&self) -> usize;
}
