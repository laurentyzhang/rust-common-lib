use super::*;
use strum::IntoEnumIterator;

#[test]
fn round_trip_namespaces_preserves_payload() {
    let payload: [u8; 25] = std::array::from_fn(|index| index as u8);
    for namespace in Namespace::iter() {
        let mut encoded = [0; 32];
        encoded[..PREFIX_LEN].copy_from_slice(&Codec::encode(namespace, 0));
        encoded[PREFIX_LEN..].copy_from_slice(&payload);
        assert_eq!(
            Codec::decode(U256::from_be_bytes(encoded)),
            Some((namespace, 0, payload))
        );
    }
}

#[test]
fn rejects_invalid_prefixes() {
    let prefix = Codec::encode(Namespace::Meta, 0);
    assert_eq!(prefix, [b'A', b'R', b'C', b'O', VERSION, 0xc0, 0]);
    let mut valid = [0; 32];
    valid[..PREFIX_LEN].copy_from_slice(&prefix);
    assert_eq!(Codec::decode(U256::ZERO), None);
    for index in [0, 1, 2, 3, 5] {
        let mut encoded = valid;
        encoded[index] ^= 0xff;
        assert_eq!(Codec::decode(U256::from_be_bytes(encoded)), None);
    }
    // The flag byte passes through for the namespace's codec to interpret.
    let mut flagged = valid;
    flagged[6] = 0xff;
    assert_eq!(
        Codec::decode(U256::from_be_bytes(flagged)),
        Some((Namespace::Meta, 0xff, [0; 25]))
    );
    for version in u8::MIN..=u8::MAX {
        let mut encoded = valid;
        encoded[4] = version;
        assert_eq!(
            Codec::decode(U256::from_be_bytes(encoded)).is_some(),
            version == VERSION
        );
    }
}
