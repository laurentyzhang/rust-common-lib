use super::*;
use crate::namespace::codec::PREFIX_LEN;
use alloy_primitives::Address;

#[test]
fn accepts_scalar_and_container_keys() {
    let payload = [0x42; 25];
    for namespace in [Namespace::U256, Namespace::I256, Namespace::Set] {
        let mut bytes = [0; 32];
        bytes[..PREFIX_LEN].copy_from_slice(&namespace::Codec::encode(namespace, 0));
        bytes[PREFIX_LEN..].copy_from_slice(&payload);
        assert_eq!(
            KeyCodec::decode(U256::from_be_bytes(bytes)),
            Some((namespace, payload))
        );
    }
}

#[test]
fn rejects_non_crdt_and_invalid_namespace_keys() {
    for namespace in [
        Namespace::Meta,
        Namespace::Runtime,
        Namespace::Multiprocessor,
    ] {
        let mut bytes = [0; 32];
        bytes[..PREFIX_LEN].copy_from_slice(&namespace::Codec::encode(namespace, 0));
        assert_eq!(KeyCodec::decode(U256::from_be_bytes(bytes)), None);
    }

    assert_eq!(KeyCodec::decode(U256::ZERO), None);
    let mut bytes = [0; 32];
    bytes[..PREFIX_LEN].copy_from_slice(&namespace::Codec::encode(Namespace::U256, 0));
    bytes[0] = 0;
    assert_eq!(KeyCodec::decode(U256::from_be_bytes(bytes)), None);
}

#[test]
fn tells_delta_keys_from_the_others() {
    use crate::execution::{scalar, set};
    use set::Property;

    // A scalar's delta slots are deltas; its value and bounds are not.
    for namespace in [Namespace::U256, Namespace::I256] {
        let slots = scalar::Indexer::new(scalar::KeyCodec::derive_key(namespace, U256::from(9)));
        assert!(KeyCodec::is_delta(&Key::Storage(
            Address::ZERO,
            slots.pos_delta
        )));
        assert!(KeyCodec::is_delta(&Key::Storage(
            Address::ZERO,
            slots.neg_delta
        )));
        for key in [slots.value, slots.min, slots.max] {
            assert!(!KeyCodec::is_delta(&Key::Storage(Address::ZERO, key)));
        }
    }

    // A Set's pending logs and flags are deltas; its committed and indexed slots are not.
    let id = [1; 6];
    let element = U256::from(7);
    let pending = [
        set::KeyCodec::element(Property::Added, id, element),
        set::KeyCodec::element(Property::Removed, id, element),
        set::KeyCodec::delta(Property::DeltaAdded, id)
            .key(1)
            .unwrap(),
        set::KeyCodec::delta(Property::PendingRemovals, id)
            .key(1)
            .unwrap(),
        set::KeyCodec::delta(Property::DeltaCancelled, id)
            .key(1)
            .unwrap(),
    ];
    for key in pending {
        assert!(KeyCodec::is_delta(&Key::Storage(Address::ZERO, key)));
    }
    let committed = [
        set::KeyCodec::length(id),
        set::KeyCodec::head(id),
        set::KeyCodec::tail(id),
        set::KeyCodec::indexed(id),
        set::KeyCodec::element(Property::Node, id, element),
        set::KeyCodec::element(Property::Position, id, element),
        set::KeyCodec::delta(Property::Index, id).key(1).unwrap(),
    ];
    for key in committed {
        assert!(!KeyCodec::is_delta(&Key::Storage(Address::ZERO, key)));
    }

    // A native slot is not a delta.
    assert!(!KeyCodec::is_delta(&Key::Storage(
        Address::ZERO,
        U256::from(1)
    )));
}
