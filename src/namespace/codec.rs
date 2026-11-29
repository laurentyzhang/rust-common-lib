use super::Namespace;
use alloy_primitives::U256;

/// Supported namespace-prefix format version.
pub const VERSION: u8 = 1;
/// Number of prefix bytes before the namespace-specific payload.
pub const PREFIX_LEN: usize = 7;
/// Marks every ARCO key; it fills the bytes before the version.
const MARKER: [u8; 4] = *b"ARCO";
/// Byte positions of the prefix fields after the marker.
const VERSION_AT: usize = 4;
const NAMESPACE_AT: usize = 5;
const RESERVED_AT: usize = 6;

/// Encodes and validates the prefix shared by all ARCO namespaces.
///
/// Layout: ARCO(4) | version(1) | namespace(1) | reserved(1).
/// The reserved byte must be zero. Payload encoding belongs to the caller.
pub struct Codec;

/// Building and checking the ARCO prefix.
impl Codec {
    /// Builds the prefix using the current version and a registered namespace ID.
    pub fn encode(namespace: Namespace) -> [u8; PREFIX_LEN] {
        let mut prefix = [0; PREFIX_LEN];
        prefix[..VERSION_AT].copy_from_slice(&MARKER);
        prefix[VERSION_AT] = VERSION;
        prefix[NAMESPACE_AT] = namespace as u8;
        prefix
    }

    /// Returns the registered namespace and an owned 25-byte payload.
    /// Rejects invalid markers, versions, reserved bytes, and unknown namespaces.
    pub fn decode(key: U256) -> Option<(Namespace, [u8; 25])> {
        let bytes = key.to_be_bytes::<32>();
        if bytes[..VERSION_AT] != MARKER || bytes[VERSION_AT] != VERSION || bytes[RESERVED_AT] != 0
        {
            return None;
        }
        let namespace = Namespace::from_repr(bytes[NAMESPACE_AT])?;
        let payload = bytes[PREFIX_LEN..].try_into().ok()?;
        Some((namespace, payload))
    }
}

#[cfg(test)]
#[path = "tests/codec.rs"]
mod tests;
