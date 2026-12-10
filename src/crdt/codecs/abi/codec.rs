//! `Codec`, a CRDT scalar value as one ABI storage word.

use alloy_primitives::{I256, U256};

use crate::crdt::Type;

/// Encodes a CRDT scalar value as one ABI storage word.
pub trait Codec: Type {
    fn to_word(self) -> U256;
    fn from_word(word: U256) -> Option<Self>;
}

impl Codec for U256 {
    fn to_word(self) -> U256 {
        self
    }

    fn from_word(word: U256) -> Option<Self> {
        Some(word)
    }
}

impl Codec for I256 {
    fn to_word(self) -> U256 {
        self.into_raw()
    }

    fn from_word(word: U256) -> Option<Self> {
        Some(I256::from_raw(word))
    }
}

impl Codec for u64 {
    fn to_word(self) -> U256 {
        U256::from(self)
    }

    fn from_word(word: U256) -> Option<Self> {
        u64::try_from(word).ok()
    }
}
