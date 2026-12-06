use alloy_primitives::{Address, U256, keccak256};
use strum_macros::FromRepr;

use super::{Kind, Property};
use crate::namespace::{self, Namespace, codec::PREFIX_LEN};

/// Layout: [namespace prefix:7, flag in its last byte][instance key:20][property:1][reserved:4], so
/// one instance's slots sort together.
pub struct KeyCodec;

/// What a scalar holds, carried in the prefix's flag byte.
#[derive(Clone, Copy, Debug, Eq, PartialEq, FromRepr)]
#[repr(u8)]
pub enum Flag {
    User = 0,
    Balance = 1,
    Nonce = 2,
}

/// Byte position of the property, after the prefix and the instance key.
const PROPERTY_AT: usize = PREFIX_LEN + 20;

impl KeyCodec {
    /// Uses an address as the instance key.
    pub fn encode(namespace: Namespace, flag: Flag, property: u8, handle: Address) -> U256 {
        Self::encode_key(namespace, flag, property, handle.into())
    }

    /// Derives the internal scalar key for a caller-supplied key, keeping the format private.
    /// The instance ID is the first 20 bytes of the key's keccak hash, under `namespace`.
    pub fn derive_key(namespace: Namespace, user_key: U256) -> U256 {
        let instance = keccak256(user_key.to_be_bytes::<32>())[..20]
            .try_into()
            .unwrap();
        Self::encode_key(namespace, Flag::User, Property::Value as u8, instance)
    }

    /// Builds the key of `instance`'s `property` under `namespace` and `flag`.
    pub fn encode_key(namespace: Namespace, flag: Flag, property: u8, instance: [u8; 20]) -> U256 {
        let mut bytes = [0; 32];
        bytes[..PREFIX_LEN].copy_from_slice(&namespace::Codec::encode(namespace, flag as u8));
        bytes[PREFIX_LEN..PROPERTY_AT].copy_from_slice(&instance);
        bytes[PROPERTY_AT] = property;
        U256::from_be_bytes(bytes)
    }

    /// Returns the key of another property of the same instance.
    pub(in crate::execution) fn with_property(key: U256, property: u8) -> U256 {
        let mut bytes = key.to_be_bytes::<32>();
        bytes[PROPERTY_AT] = property;
        U256::from_be_bytes(bytes)
    }

    /// Returns whether `key` holds a scalar's PosDelta or NegDelta, which only the stores above the
    /// persistent store hold.
    pub fn is_delta(key: U256) -> bool {
        Self::decode(key).is_some_and(|(_, _, property, _)| {
            property == Property::PosDelta as u8 || property == Property::NegDelta as u8
        })
    }

    /// Rejects other namespaces, undefined flags and undefined scalar properties.
    pub fn decode(key: U256) -> Option<(Kind, Flag, u8, [u8; 20])> {
        let (namespace, flag, payload) = namespace::Codec::decode(key)?;
        let kind = Kind::try_from(namespace).ok()?;
        let flag = Flag::from_repr(flag)?;
        let (instance, rest) = payload.split_first_chunk::<20>()?;
        let property = *rest.first()?;
        Property::from_repr(property)?;
        Some((kind, flag, property, *instance))
    }
}
