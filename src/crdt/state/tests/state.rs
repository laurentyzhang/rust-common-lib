use crate::crdt;
use crate::crdt::Crdt;
use crate::crdt::state::{DeltaOp, NumericError};

macro_rules! unsigned_delta_tests {
    ($module:ident, $crdt:ty, $number:ty, $error:ident) => {
        mod $module {
            use super::*;
            fn n(value: u64) -> $number {
                <$number>::from(value)
            }

            #[test]
            fn bounds_are_checked_before_mutating_pending_delta() {
                type TestCrdt = $crdt;
                let mut value = TestCrdt {
                    value: n(10),
                    min: n(5),
                    max: n(15),
                    ..Default::default()
                };
                value.add_delta(&DeltaOp::Sub(n(5))).unwrap();
                let before = value.clone();
                assert!(matches!(
                    value.add_delta(&DeltaOp::Sub(n(1))),
                    Err(crdt::Error::$error(NumericError::LowerBound(_)))
                ));
                assert!(value == before);
                value.add_delta(&DeltaOp::Add(n(10))).unwrap();
                let before = value.clone();
                assert!(matches!(
                    value.add_delta(&DeltaOp::Add(n(1))),
                    Err(crdt::Error::$error(NumericError::UpperBound(_)))
                ));
                assert!(value == before);
                value.apply_delta().unwrap();
                assert_eq!(value.value(), Some(&n(15)));
                assert_eq!(value.delta, None);
            }
        }
    };
}

unsigned_delta_tests!(
    u256_delta,
    crate::crdt::Scalar<alloy_primitives::U256>,
    alloy_primitives::U256,
    U256
);

mod tracked_creation {
    use crate::crdt::state::{Status, Tracked, status::Tag, value::ValueSnapshots};

    fn status_record(original: Status, current: Status) -> Tracked<Status, Status> {
        Tracked {
            value: ValueSnapshots { original, current },
            operations: Default::default(),
        }
    }

    #[test]
    fn missing_to_present_is_newly_created() {
        let record = status_record(Status::Tag(Tag::Missing), Status::Tag(Tag::Default));

        assert!(record.is_newly_created());
    }

    #[test]
    fn missing_to_missing_is_not_newly_created() {
        let record = status_record(Status::Tag(Tag::Missing), Status::Tag(Tag::Missing));

        assert!(!record.is_newly_created());
    }

    #[test]
    fn preexisting_value_and_deletion_are_not_newly_created() {
        let preexisting = status_record(Status::Tag(Tag::Stripped), Status::Tag(Tag::Stripped));
        let deleted = status_record(Status::Tag(Tag::Stripped), Status::Tag(Tag::Deleted));

        assert!(!preexisting.is_newly_created());
        assert!(!deleted.is_newly_created());
    }
}

mod equal_base {
    use crate::crdt::state::{Status, status::Tag};
    use alloy_primitives::U256;

    #[test]
    fn statuses_compare_values_and_tags_as_they_are() {
        let first = Status::Value(U256::from(3));

        assert!(first.equal_base(&Status::Value(U256::from(3))));
        assert!(!first.equal_base(&Status::Value(U256::from(5))));
        assert!(Status::Tag(Tag::Missing).equal_base(&Status::Tag(Tag::Missing)));
        assert!(!Status::Tag(Tag::Missing).equal_base(&Status::Tag(Tag::Deleted)));
        assert!(!Status::Tag(Tag::Default).equal_base(&first));
        assert!(!first.equal_base(&Status::Tag(Tag::Default)));
    }
}
