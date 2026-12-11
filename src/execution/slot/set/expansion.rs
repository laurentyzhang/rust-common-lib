//! `Expansion`, which turns a prune's removal of a set's `Committed` key into removals of the
//! set's keys the batch reads, writes or checks.

use super::property::{Cached, Persistent};
use super::{KeyCodec, Property};
use crate::crdt::state::{
    Tracked,
    op::Operations,
    status::{Status, Tag},
    value::ValueSnapshots,
};
use crate::execution::output::ExecutionOutput;
use crate::orchestrator::resolver;
use crate::orchestrator::scheduler::ID;
use crate::store::key::Key;
use std::collections::{BTreeSet, HashMap};

/// A batch's prunes and the set keys they cover, by set.
pub struct Expansion {
    removals: Vec<(ID, u64, Key)>, // Job, gas used and `Committed` key of each prune.
    covered: HashMap<Key, BTreeSet<Key>>, // Keys read, written or checked, by their `Committed` key.
}

/// Creating an empty expansion and finding a key's set.
impl Expansion {
    /// Creates an expansion with no prunes.
    pub fn new() -> Self {
        Self {
            removals: Vec::new(),
            covered: HashMap::new(),
        }
    }

    /// Returns the `Committed` key of `key`'s set for that key itself and the committed values
    /// (`Position`, `Index`, `Node`). `Span` meets a prune's delta directly; the other slots are
    /// secondary, and the pending ones a prune leaves alone.
    fn committed(key: &Key) -> Option<Key> {
        let Key::Storage(owner, slot) = *key else {
            return None;
        };
        match KeyCodec::decode(slot)? {
            (
                set,
                Property::Persistent(Persistent::Committed | Persistent::Node)
                | Property::Cached(Cached::Position | Cached::Index),
                _,
            ) => Some(Key::Storage(owner, KeyCodec::committed(set))),
            _ => None,
        }
    }
}

/// Expands each prune into removals of its set's keys the batch reads, writes or checks.
impl resolver::Expansion for Expansion {
    /// Notes `record` if it prunes a set, or reads, writes or checks a key a prune covers.
    fn import(&mut self, record: &ExecutionOutput<Key, Tracked<Status, Status>>) {
        let operations = &record.data.operations;
        match Self::committed(&record.key) {
            Some(committed) if committed == record.key => {
                if operations.removes.count() > 0 {
                    self.removals.push((record.id, record.gas_used, committed));
                }
            }
            Some(committed)
                if operations.reads.count() > 0
                    || operations.writes.count() > 0
                    || operations.existence_checks.count() > 0 =>
            {
                self.covered
                    .entry(committed)
                    .or_default()
                    .insert(record.key.clone());
            }
            _ => {}
        }
    }

    /// Returns each prune's removals of the keys it covers, and starts a new batch.
    fn expand(&mut self) -> Vec<ExecutionOutput<Key, Tracked<Status, Status>>> {
        let mut removals = Vec::new();
        for (id, gas_used, committed) in std::mem::take(&mut self.removals) {
            for key in self.covered.get(&committed).into_iter().flatten() {
                let mut operations = Operations::default();
                operations.removes.increment();
                removals.push(ExecutionOutput {
                    id,
                    key: key.clone(),
                    gas_used,
                    accumulated_gas: 0,
                    data: Tracked {
                        value: ValueSnapshots {
                            original: Status::Tag(Tag::Stripped),
                            current: Status::Tag(Tag::Deleted),
                        },
                        operations,
                    },
                });
            }
        }
        self.covered.clear();
        removals
    }
}
