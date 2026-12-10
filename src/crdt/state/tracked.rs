use super::{Status, op::Operations, status::Tag, value::ValueSnapshots};

use crate::crdt::{Scalar, Type};
use std::cmp::Ordering;

pub struct Tracked<T0, T1> {
    pub(crate) value: ValueSnapshots<T0, T1>,
    pub(crate) operations: Operations,
}

impl<T0, T1> Tracked<T0, T1> {
    pub fn original(&self) -> &T0 {
        &self.value.original
    }

    pub fn current(&self) -> &T1 {
        &self.value.current
    }

    pub fn into_current(self) -> T1 {
        self.value.current
    }

    pub fn clone_with_states<U0, U1>(&self, value: ValueSnapshots<U0, U1>) -> Tracked<U0, U1> {
        Tracked {
            value,
            operations: self.operations,
        }
    }

    pub fn map_current<U>(self, map: impl FnOnce(T1) -> U) -> Tracked<T0, U> {
        Tracked {
            value: ValueSnapshots {
                original: self.value.original,
                current: map(self.value.current),
            },
            operations: self.operations,
        }
    }
}

impl Tracked<Status, Status> {
    pub fn is_newly_created(&self) -> bool {
        return matches!(&self.value.original, Status::Tag(Tag::Missing))
            && !matches!(&self.value.current, Status::Tag(Tag::Missing));
    }

    pub fn compare(&self, other: &Self) -> Ordering {
        (
            self.operations.deltas,
            self.operations.existence_checks,
            self.operations.reads,
        )
            .cmp(&(
                other.operations.deltas,
                other.operations.existence_checks,
                other.operations.reads,
            ))
    }
}

impl<T: Type> Tracked<Status, Scalar<T>> {
    pub fn compare(&self, other: &Self) -> Ordering {
        self.value.current.compare(&other.value.current)
    }
}
