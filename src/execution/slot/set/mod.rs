#![doc = include_str!("README.md")]

mod adapter;
mod converter;
mod key_codec;
mod merger;
pub mod property;
mod set;

#[cfg(test)]
#[path = "tests/set.rs"]
mod tests;

pub use converter::Converter;
pub use key_codec::KeyCodec;
pub use merger::{Applier, Delta};
pub use property::Property;
pub use set::Set;
