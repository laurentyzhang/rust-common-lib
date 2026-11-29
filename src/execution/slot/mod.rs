use crate::store;
mod codec;
mod crdt_slot;
pub mod scalar;
pub mod set;
mod traits;

pub use codec::Codec;
pub use crdt_slot::CrdtSlot;
pub use traits::{ApplyDelta, FormatConverter};

/// Reports a store failure as a database error.
pub(in crate::execution::slot) fn database<E: std::fmt::Debug>(error: E) -> store::Error {
    store::Error::Database(format!("{error:?}"))
}
