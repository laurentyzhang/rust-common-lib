use std::cell::RefCell;
use std::collections::HashMap;

use alloy_primitives::{Address, U256};

use super::{Kv, LAYOUT};
use crate::common::codec;
use crate::crdt;
use crate::execution::set::{self, Conflicts};
use crate::store::SlotStore;
use crate::store::key::Key;

/// Slots in a map; missing slots read as zero.
#[derive(Default)]
struct Slots(HashMap<(Address, U256), U256>);

/// Reads and writes the map.
impl SlotStore for Slots {
    type Error = codec::Error;

    /// Reads the slot, zero if missing.
    fn read(&mut self, owner: Address, key: U256) -> Result<U256, Self::Error> {
        Ok(self.0.get(&(owner, key)).copied().unwrap_or_default())
    }

    /// Writes the slot.
    fn write(&mut self, owner: Address, key: U256, value: U256) -> Result<(), Self::Error> {
        self.0.insert((owner, key), value);
        Ok(())
    }
}

const OWNER: Address = Address::repeat_byte(0x11);
const ID: [u8; 7] = [Conflicts::Possible as u8, 1, 1, 1, 1, 1, 1];

/// Three words: 96 bytes over three chunks.
fn words() -> Vec<U256> {
    (1..=3).map(U256::from).collect()
}

/// The Kv's value slots in `slots`, by their layout byte.
fn values(slots: &RefCell<Slots>) -> Vec<U256> {
    slots
        .borrow()
        .0
        .iter()
        .filter(|((_, key), _)| key.to_be_bytes::<32>()[13] == LAYOUT)
        .map(|(_, value)| *value)
        .collect()
}

#[test]
fn an_absent_key_reads_none_and_an_empty_value_reads_empty() {
    let slots = RefCell::new(Slots::default());
    let mut kv = Kv::<_, U256, Vec<U256>>::new(&slots, OWNER, ID);
    assert_eq!(kv.get(&U256::ONE).unwrap(), None);
    kv.put(&U256::ONE, &Vec::new()).unwrap();
    assert_eq!(kv.get(&U256::ONE).unwrap(), Some(Vec::new()));
    assert_eq!(kv.get(&U256::from(2)).unwrap(), None);
}

#[test]
fn values_round_trip_and_keys_stay_apart() {
    let slots = RefCell::new(Slots::default());
    let mut kv = Kv::<_, U256, Vec<U256>>::new(&slots, OWNER, ID);
    kv.put(&U256::ONE, &words()).unwrap();
    kv.put(&U256::from(2), &vec![U256::from(9)]).unwrap();
    assert_eq!(kv.get(&U256::ONE).unwrap(), Some(words()));
    assert_eq!(kv.get(&U256::from(2)).unwrap(), Some(vec![U256::from(9)]));

    // A shorter value replaces a longer one, and the key stays in its slot.
    kv.put(&U256::ONE, &vec![U256::from(7)]).unwrap();
    assert_eq!(kv.get(&U256::ONE).unwrap(), Some(vec![U256::from(7)]));
    assert_eq!(kv.length().unwrap(), 2);
}

#[test]
fn delete_clears_the_value_and_writes_nothing_for_an_absent_key() {
    let slots = RefCell::new(Slots::default());
    let mut kv = Kv::<_, U256, Vec<U256>>::new(&slots, OWNER, ID);
    kv.delete(&U256::ONE).unwrap();
    assert!(slots.borrow().0.is_empty());

    kv.put(&U256::ONE, &words()).unwrap();
    assert_eq!(values(&slots).len(), 4);
    kv.delete(&U256::ONE).unwrap();
    assert_eq!(kv.get(&U256::ONE).unwrap(), None);
    assert!(values(&slots).iter().all(U256::is_zero));

    // Put back, it is live again with its new value.
    kv.put(&U256::ONE, &vec![U256::from(5)]).unwrap();
    assert_eq!(kv.get(&U256::ONE).unwrap(), Some(vec![U256::from(5)]));
}

#[test]
fn get_at_reads_entries_in_insertion_order_a_deleted_one_a_hole() {
    let slots = RefCell::new(Slots::default());
    let mut kv = Kv::<_, U256, u64>::new(&slots, OWNER, ID);
    for key in 1..=3u64 {
        kv.put(&U256::from(key), &(key * 10)).unwrap();
    }
    kv.delete(&U256::from(2)).unwrap();
    assert_eq!(kv.length().unwrap(), 3);
    let entries: Vec<_> = (0..=3).map(|i| kv.get_at(i).unwrap()).collect();
    assert_eq!(
        entries,
        [
            Some((U256::from(1), 10)),
            None,
            Some((U256::from(3), 30)),
            None
        ]
    );
}

#[test]
fn a_key_must_encode_to_exactly_one_word() {
    let slots = RefCell::new(Slots::default());
    let mut kv = Kv::<_, u64, u64>::new(&slots, OWNER, ID);
    assert!(kv.put(&1, &1).is_err());
    assert!(kv.get(&1).is_err());
    assert!(slots.borrow().0.is_empty());
}

#[test]
fn value_slots_are_plain_slots_under_the_sets_conflicts_byte() {
    for (conflicts, free) in [(Conflicts::Possible, false), (Conflicts::Free, true)] {
        let slots = RefCell::new(Slots::default());
        let mut id = ID;
        id[0] = conflicts as u8;
        Kv::<_, U256, u64>::new(&slots, OWNER, id)
            .put(&U256::ONE, &1)
            .unwrap();
        let keys: Vec<_> = slots
            .borrow()
            .0
            .keys()
            .map(|&(_, key)| key)
            .filter(|key| key.to_be_bytes::<32>()[13] == LAYOUT)
            .collect();
        assert_eq!(keys.len(), 2);
        for key in keys {
            // [Set prefix:13][LAYOUT:1][reserved:2][element hash:8][chunk:8].
            let bytes = key.to_be_bytes::<32>();
            assert_eq!(&bytes[..13], &set::KeyCodec::prefix(id));
            assert_eq!((bytes[14], bytes[15]), (0, 0));
            assert_eq!(&bytes[16..24], &set::KeyCodec::id(U256::ONE)[..8]);
            assert_eq!(set::KeyCodec::decode(key), None);
            assert_eq!(crdt::KeyCodec::decode(key), None);
            assert_eq!(
                crdt::KeyCodec::is_conflict_free(&Key::Storage(OWNER, key)),
                free
            );
        }
    }
}
