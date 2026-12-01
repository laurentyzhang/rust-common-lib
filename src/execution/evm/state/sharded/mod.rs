//! EVM state split into shards, without locks: read through `&self`, written through `&mut self`.

mod lockless;
mod sharded;

pub use lockless::{Batch, LocklessWriter};
pub use sharded::Sharded;

#[cfg(test)]
#[path = "tests/sharded.rs"]
mod tests;
