use alloy_primitives::{Address, U256};

use crate::execution::scalar;
use crate::namespace::Namespace;

#[derive(Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    Account(Address),
    Code(Address),
    Storage(Address, U256), // Slot key
    Block(u64),             // block number
}

/// Record keys of an account's balance and nonce, kept as scalars under the account.
impl Key {
    /// Record key of `address`'s balance, a U256 scalar.
    pub fn balance(address: Address) -> Self {
        Self::Storage(
            address,
            scalar::KeyCodec::encode(
                Namespace::U256,
                scalar::Flag::Balance,
                scalar::Property::Value as u8,
                address,
            ),
        )
    }

    /// Record key of `address`'s nonce, a U64 scalar.
    pub fn nonce(address: Address) -> Self {
        Self::Storage(
            address,
            scalar::KeyCodec::encode(
                Namespace::U64,
                scalar::Flag::Nonce,
                scalar::Property::Value as u8,
                address,
            ),
        )
    }
}
