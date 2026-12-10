use super::Scalar;
use crate::crdt;
use crate::crdt::{
    Crdt, Type,
    state::{DeltaOp, NumericError},
};
use alloy_primitives::{I256, U256};

#[test]
fn constructors_validate_bounds() {
    assert!(Scalar::<I256>::new(I256::unchecked_from(-10), I256::unchecked_from(10)).is_ok());
    assert!(Scalar::<I256>::new(I256::unchecked_from(10), I256::unchecked_from(-10)).is_err());
    assert!(Scalar::<U256>::new(U256::ZERO, U256::from(100)).is_ok());
    assert!(Scalar::<U256>::new(U256::from(100), U256::ZERO).is_err());
}

#[test]
fn with_delta_keeps_the_initial_value_until_applied() {
    let delta = DeltaOp::Sub(U256::from(3));
    let mut unsigned = Scalar::with_delta(U256::from(10), delta).unwrap();
    assert_eq!(unsigned.value(), Some(&U256::from(10)));
    assert_eq!(unsigned.delta(), Some(&delta));
    assert_eq!(unsigned.bounds(), Some((&U256::ZERO, &U256::MAX)));
    assert_eq!(
        unsigned.apply_delta().unwrap().value(),
        Some(&U256::from(7))
    );
    assert_eq!(unsigned.delta(), None);

    let mut signed =
        Scalar::with_delta(I256::unchecked_from(-2), DeltaOp::Add(U256::from(5))).unwrap();
    assert_eq!(
        signed.apply_delta().unwrap().value(),
        Some(&I256::unchecked_from(3))
    );
}

#[test]
fn with_delta_rejects_unapplicable_deltas() {
    let one = U256::from(1);
    assert!(Scalar::with_delta(U256::MAX, DeltaOp::Add(one)).is_err());
    assert!(Scalar::with_delta(U256::ZERO, DeltaOp::Sub(one)).is_err());
    assert!(Scalar::with_delta(I256::MAX, DeltaOp::Add(one)).is_err());
    assert!(Scalar::with_delta(I256::MIN, DeltaOp::Sub(one)).is_err());
}

#[test]
fn signed_and_unsigned_deltas_share_the_same_operations() {
    let mut signed = Scalar::<I256>::default();
    signed.add_delta(&DeltaOp::Add(U256::from(10))).unwrap();
    signed.add_delta(&DeltaOp::Sub(U256::from(13))).unwrap();
    assert_eq!(signed.delta(), Some(&DeltaOp::Sub(U256::from(3))));

    let mut unsigned = Scalar::<U256>::default();
    unsigned.add_delta(&DeltaOp::Add(U256::from(10))).unwrap();
    unsigned.add_delta(&DeltaOp::Sub(U256::from(3))).unwrap();
    assert_eq!(unsigned.delta(), Some(&DeltaOp::Add(U256::from(7))));
}

#[test]
fn signed_delta_supports_the_full_i256_range() {
    let mut value = Scalar::<I256>::default();
    value
        .add_delta(&DeltaOp::Sub(U256::from(1) << 255))
        .unwrap();
    value.apply_delta().unwrap();
    assert_eq!(value.value(), Some(&I256::MIN));

    value.add_delta(&DeltaOp::Add(U256::MAX)).unwrap();
    value.apply_delta().unwrap();
    assert_eq!(value.value(), Some(&I256::MAX));
}

#[test]
fn u64_deltas_use_the_full_range_and_reject_overflow_and_underflow() {
    let mut scalar = Scalar::with_delta(0u64, u64::delta_between(0, u64::MAX)).unwrap();
    assert_eq!(scalar.value(), Some(&0));
    assert_eq!(scalar.apply_delta().unwrap().value(), Some(&u64::MAX));
    let before = scalar.clone();
    assert!(matches!(
        scalar.add_delta(&DeltaOp::Add(1)),
        Err(crdt::Error::U64(NumericError::Overflow(_)))
    ));
    assert_eq!(scalar, before);
    scalar.add_delta(&u64::delta_between(u64::MAX, 0)).unwrap();
    assert_eq!(scalar.apply_delta().unwrap().value(), Some(&0));
    let before = scalar.clone();
    assert!(matches!(
        scalar.add_delta(&DeltaOp::Sub(1)),
        Err(crdt::Error::U64(NumericError::Underflow(_)))
    ));
    assert_eq!(scalar, before);
}

#[test]
fn u64_nonce_deltas_accumulate_and_respect_bounds() {
    let mut nonce = Scalar::with_delta(7u64, u64::delta_between(7, 8)).unwrap();
    nonce.add_delta(&u64::delta_between(8, 10)).unwrap();
    assert_eq!(nonce.delta(), Some(&DeltaOp::Add(3)));
    assert_eq!(nonce.apply_delta().unwrap().value(), Some(&10));

    let mut bounded = Scalar::<u64>::new(0, 10).unwrap();
    bounded.add_delta(&DeltaOp::Add(8)).unwrap();
    let before = bounded.clone();
    assert!(matches!(
        bounded.add_delta(&DeltaOp::Add(3)),
        Err(crdt::Error::U64(NumericError::UpperBound(_)))
    ));
    assert_eq!(bounded, before);
}

#[test]
fn equal_base_ignores_the_pending_delta() {
    let base = Scalar::<U256>::new(U256::ZERO, U256::from(100)).unwrap();
    let mut first = base.clone();
    first.add_delta(&DeltaOp::Add(U256::from(3))).unwrap();
    let mut second = base.clone();
    second.add_delta(&DeltaOp::Add(U256::from(5))).unwrap();

    assert!(first.equal_base(&second));
    assert!(first.equal_base(&base));
    // Full equality still sees the deltas.
    assert!(first != second);

    // Opposite signed deltas over one base.
    let mut up = Scalar::<I256>::default();
    up.add_delta(&DeltaOp::Add(U256::from(1))).unwrap();
    let mut down = Scalar::<I256>::default();
    down.add_delta(&DeltaOp::Sub(U256::from(1))).unwrap();
    assert!(up.equal_base(&down));
}

#[test]
fn equal_base_compares_the_value_and_both_bounds() {
    let base = Scalar::<I256>::new(I256::unchecked_from(-5), I256::unchecked_from(5)).unwrap();
    let mut applied = base.clone();
    applied.add_delta(&DeltaOp::Add(U256::from(3))).unwrap();
    applied.apply_delta().unwrap();
    let mut pending = base.clone();
    pending.add_delta(&DeltaOp::Add(U256::from(3))).unwrap();
    let lower = Scalar::<I256>::new(I256::unchecked_from(-6), I256::unchecked_from(5)).unwrap();
    let upper = Scalar::<I256>::new(I256::unchecked_from(-5), I256::unchecked_from(6)).unwrap();

    assert!(base.equal_base(&base.clone()));
    assert!(!base.equal_base(&applied));
    // The same total, but one holds it as its base and the other as a pending delta.
    assert!(!pending.equal_base(&applied));
    assert!(!base.equal_base(&lower));
    assert!(!base.equal_base(&upper));
}
