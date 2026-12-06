use alloy_primitives::{Address, U256};
use rust_common_lib::orchestrator::meta;
use rust_common_lib::{
    execution::{ApiAddress, CallHandler, U256Handler, scalar},
    namespace::{self, Namespace},
    orchestrator::meta::MetaFieldId as Property,
};
use strum::IntoEnumIterator;

#[test]
fn scalar_preserves_existing_layout() {
    assert_eq!(Namespace::U256 as u8, 0x85);
    assert_eq!(Namespace::I256 as u8, 0x86);
    assert_eq!(Namespace::U64 as u8, 0x87);
    let handle = Address::repeat_byte(0x37);
    for kind in [scalar::Kind::U256, scalar::Kind::I256, scalar::Kind::U64] {
        let namespace = Namespace::from(kind);
        for flag in [
            scalar::Flag::User,
            scalar::Flag::Balance,
            scalar::Flag::Nonce,
        ] {
            for property in 0..=4 {
                let slot = scalar::KeyCodec::encode(namespace, flag, property, handle);
                let bytes = slot.to_be_bytes::<32>();
                // Prefix with the flag, then the instance (the handle), the property, reserved zeros.
                assert_eq!(
                    &bytes[..7],
                    &namespace::Codec::encode(namespace, flag as u8)
                );
                assert_eq!(&bytes[7..27], handle.as_slice());
                assert_eq!(bytes[27], property);
                assert_eq!(&bytes[28..], &[0; 4]);
                assert_eq!(
                    scalar::KeyCodec::decode(slot),
                    Some((kind, flag, property, handle.into()))
                );
                for instance in [[0; 20], [0xff; 20]] {
                    assert_eq!(
                        scalar::KeyCodec::decode(scalar::KeyCodec::encode_key(
                            namespace, flag, property, instance
                        )),
                        Some((kind, flag, property, instance))
                    );
                }
            }
        }
    }
}

#[test]
fn scalar_kinds_convert_only_scalar_namespaces() {
    for namespace in Namespace::iter() {
        let kind = scalar::Kind::try_from(namespace);
        match namespace {
            Namespace::U256 => assert_eq!(kind, Ok(scalar::Kind::U256)),
            Namespace::I256 => assert_eq!(kind, Ok(scalar::Kind::I256)),
            Namespace::U64 => assert_eq!(kind, Ok(scalar::Kind::U64)),
            _ => assert!(kind.is_err()),
        }
        if let Ok(kind) = kind {
            assert_eq!(Namespace::from(kind), namespace);
        }
    }
}

#[test]
fn meta_encodes_selector_before_property() {
    let host = Address::from_slice(&[
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19,
    ]);
    for selector in [[0; 4], [0x12, 0x34, 0x56, 0x78], [0xff; 4]] {
        for property in [0, 1, 2, 5] {
            for index in [0, 42, u32::MAX] {
                let slot = meta::Codec::encode(property, host, selector, index);
                let bytes = slot.to_be_bytes::<32>();
                assert_eq!(&bytes[..7], &namespace::Codec::encode(Namespace::Meta, 0));
                assert_eq!(&bytes[7..11], &selector);
                assert_eq!(bytes[11], property);
                assert_eq!(&bytes[12..16], &index.to_be_bytes());
                assert_eq!(&bytes[16..], &host[..16]);
                assert_eq!(
                    meta::Codec::decode(slot),
                    Some((property, selector, index, host[..16].try_into().unwrap()))
                );
            }
        }
        assert_eq!(
            Property::ConflictIndex.slot(host, selector, 42),
            meta::Codec::encode(2, host, selector, 42)
        );
    }
}

#[test]
fn codecs_reject_other_namespaces_and_invalid_properties() {
    let scalar = scalar::KeyCodec::encode(Namespace::U256, scalar::Flag::User, 2, Address::ZERO);
    let meta = meta::Codec::encode(2, Address::ZERO, [0; 4], 0);
    for namespace in Namespace::iter() {
        let mut bytes = scalar.to_be_bytes::<32>();
        bytes[..7].copy_from_slice(&namespace::Codec::encode(namespace, 0));
        assert_eq!(
            scalar::KeyCodec::decode(U256::from_be_bytes(bytes)).is_some(),
            matches!(
                namespace,
                Namespace::U256 | Namespace::I256 | Namespace::U64
            )
        );
        let mut bytes = meta.to_be_bytes::<32>();
        bytes[..7].copy_from_slice(&namespace::Codec::encode(namespace, 0));
        assert_eq!(
            meta::Codec::decode(U256::from_be_bytes(bytes)).is_some(),
            namespace == Namespace::Meta
        );
    }
    for property in 5..=u8::MAX {
        assert!(
            scalar::KeyCodec::decode(scalar::KeyCodec::encode(
                Namespace::U256,
                scalar::Flag::User,
                property,
                Address::ZERO
            ))
            .is_none()
        );
        if property > Property::TriggerPrepaidGas as u8 {
            assert!(
                meta::Codec::decode(meta::Codec::encode(property, Address::ZERO, [0; 4], 0))
                    .is_none()
            );
        }
    }
    for index in [0, 1, 2, 3, 4, 6] {
        for slot in [scalar, meta] {
            let mut bytes = slot.to_be_bytes::<32>();
            bytes[index] ^= 0xff;
            let invalid = U256::from_be_bytes(bytes);
            assert!(scalar::KeyCodec::decode(invalid).is_none());
            assert!(meta::Codec::decode(invalid).is_none());
        }
    }
}

#[test]
fn api_routing_uses_only_the_shared_prefix() {
    let scalar = scalar::KeyCodec::encode(Namespace::U256, scalar::Flag::User, 2, Address::ZERO);
    let meta = Property::ConflictCount.slot(Address::ZERO, [0; 4], 0);
    assert!(ApiAddress::is_api_storage_key(scalar));
    assert!(U256Handler.is_valid_slot(scalar));
    assert!(!ApiAddress::is_api_storage_key(meta));
    assert!(!U256Handler.is_valid_slot(meta));
    assert!(scalar::KeyCodec::decode(meta).is_none());
    assert!(meta::Codec::decode(scalar).is_none());
}
