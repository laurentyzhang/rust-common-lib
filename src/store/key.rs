use alloy_primitives::{Address, U256};

#[derive(Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    Account(Address),
    Balance(Address),
    Code(Address),
    Storage(Address, U256), // Slot key
    Block(u64),             // block number
}
