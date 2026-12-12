#![doc = include_str!("README.md")]

mod converter;
mod elements;
mod expansion;
mod key_codec;
pub mod layout;
mod merger;
mod set;

#[cfg(test)]
#[path = "tests/set.rs"]
mod tests;

pub use converter::Converter;
pub use elements::{Fields, IndexedElements};
pub use expansion::Expansion;
pub use key_codec::{Conflicts, KeyCodec};
pub use layout::Layout;
pub use merger::{Applier, Delta};
pub use set::Set;
