#![doc = include_str!("README.md")]

mod converter;
mod indexer;
mod key_codec;
mod merger;
mod pending;

#[cfg(test)]
#[path = "tests/set.rs"]
mod tests;

pub use converter::Converter;
pub use indexer::Indexer;
pub use key_codec::{KeyCodec, Property};
pub use merger::{Applier, Delta};
pub use pending::Pending;
