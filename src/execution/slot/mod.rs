mod codec;
mod crdt_slot;
mod database;
pub mod scalar;
pub mod set;
mod traits;

pub use codec::Codec;
pub use crdt_slot::{CrdtSlot, Loaded};
pub(in crate::execution::slot) use database::database;
pub use traits::{ApplyDelta, FormatConverter};
