//! Store failures reported as database errors.

use crate::store;

/// Reports a store failure as a database error.
pub(in crate::execution::slot) fn database<E: std::fmt::Debug>(error: E) -> store::Error {
    store::Error::Database(format!("{error:?}"))
}
