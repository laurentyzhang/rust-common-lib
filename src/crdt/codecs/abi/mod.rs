mod codec;

pub use codec::Codec;

#[cfg(test)]
#[path = "tests/abi.rs"]
mod tests;
