use super::util::run_parallel;
use crate::crdt;
use crate::crdt::state::{Tracked, status::Status};
use crate::execution::output::ExecutionOutput;
use crate::orchestrator::resolver::{AccessConflict, Diagnostic, Reason};
use crate::store::key::Key;
use std::collections::{BTreeSet, HashMap};

/// Checks access conflicts for both numeric and nonnumeric records.
pub struct Access {
    pub(in crate::orchestrator::resolver) entries:
        BTreeSet<ExecutionOutput<Key, Tracked<Status, Status>>>,
    counts: HashMap<Key, usize>,
}

impl Access {
    pub fn new() -> Self {
        Self {
            entries: BTreeSet::new(),
            counts: HashMap::new(),
        }
    }

    /// Adds the records, skipping keys that can't conflict; a job's second record on a key adds
    /// its operations to the first.
    pub fn import(&mut self, transitions: Vec<ExecutionOutput<Key, Tracked<Status, Status>>>) {
        for transition in transitions {
            if crdt::KeyCodec::is_conflict_free(&transition.key) {
                continue;
            }
            match self.entries.take(&transition) {
                Some(mut existing) => {
                    existing.data.operations.merge(transition.data.operations);
                    self.entries.insert(existing);
                }
                None => {
                    *self.counts.entry(transition.key.clone()).or_default() += 1;
                    self.entries.insert(transition);
                }
            }
        }
    }

    pub fn check(&mut self, diagnostics: Vec<Diagnostic<Key>>) -> Vec<Diagnostic<Key>> {
        self.entries.retain(|record| {
            if !diagnostics
                .iter()
                .any(|diagnostic| diagnostic.id == record.id)
            {
                return true;
            }
            let count = self.counts.get_mut(&record.key).unwrap();
            *count -= 1;
            if *count == 0 {
                self.counts.remove(&record.key);
            }
            false
        });
        run_parallel(&mut self.entries, &mut self.counts, Self::do_check)
    }

    pub fn do_check(
        mut records: Vec<ExecutionOutput<Key, Tracked<Status, Status>>>,
    ) -> Vec<Diagnostic<Key>> {
        let mut diagnostics = Vec::new();

        // Retain only records that have meaningful operations.
        records.retain(|record| {
            let operations = &record.data.operations;
            operations.reads.count() > 0
                || operations.writes.count() > 0
                || operations.existence_checks.count() > 0
                || operations.deltas.count() > 0
                || operations.removes.count() > 0
        });

        // The records share one key; deltas to it commute, so only a read among them can conflict.
        let is_delta: bool = records
            .first()
            .is_some_and(|record| crdt::KeyCodec::is_delta(&record.key));

        // Report every conflicting pair so the resolver can select either sequence.
        while let Some(record) = records.pop() {
            for first in &records {
                if (record.id.block, record.id.generation, record.id.sequence)
                    == (first.id.block, first.id.generation, first.id.sequence)
                {
                    continue;
                }

                if is_delta
                    && record.data.operations.reads.count() == 0
                    && first.data.operations.reads.count() == 0
                {
                    continue;
                }

                let result = if record.data.operations.reads.count() > 0
                    && record.data.operations.deltas.count() > 0
                    && first.data.operations.deltas.count() > 0
                {
                    Err(AccessConflict::ReadConflict(
                        "Read conflict detected with earlier delta".to_string(),
                    ))
                } else {
                    let key = &record.key;
                    record
                        .data
                        .read_conflict_with(key, &first.data)
                        .and_then(|_| record.data.write_conflict_with(key, &first.data))
                        .and_then(|_| record.data.creation_conflict_with(key, &first.data))
                        .and_then(|_| record.data.delta_conflict_with(key, &first.data))
                        .and_then(|_| record.data.existence_conflict_with(key, &first.data))
                        .and_then(|_| record.data.remove_conflict_with(key, &first.data))
                };

                if let Err(error) = result {
                    // Either endpoint may be rejected by selection.
                    let reason = Reason::AccessConflict(record.key.clone(), error);
                    diagnostics.push(Diagnostic {
                        id: record.id,
                        peers: vec![first.id],
                        reason: reason.clone(),
                    });
                    diagnostics.push(Diagnostic {
                        id: first.id,
                        peers: vec![record.id],
                        reason,
                    });
                }
            }
        }
        diagnostics
    }
}

/// The checkers run on one pair of accesses to `key`; the key is there for rules that depend on it.
impl Tracked<Status, Status> {
    /// Checks a read of `key` against the other access.
    pub fn read_conflict_with(
        &self,
        key: &Key,
        other: &Tracked<Status, Status>,
    ) -> Result<(), AccessConflict> {
        if self.operations.reads.count() == 0 {
            return Ok(());
        }

        self.creation_conflict(key, other, "Creation".to_string())?;
        self.write_conflict(key, other, "Reads".to_string())?;
        self.delta_conflict(key, other, "Reads".to_string())?;
        self.remove_conflict(key, other, "Reads".to_string())?;
        Ok(())
    }

    /// Checks a write of `key` against the other access: it conflicts with a read, a removal or a
    /// write of different data.
    pub fn write_conflict_with(
        &self,
        key: &Key,
        other: &Tracked<Status, Status>,
    ) -> Result<(), AccessConflict> {
        if self.operations.writes.count() == 0 {
            return Ok(());
        }

        self.read_conflict(key, other, "Write".to_string())?;
        self.remove_conflict(key, other, "Write".to_string())?;
        if other.operations.writes.count() > 0
            && !self.value.current.equal_base(&other.value.current)
        {
            return Err(AccessConflict::ReadConflict(
                "Write conflict with differing values".to_string(),
            ));
        }
        Ok(())
    }

    /// Checks a delta to `key` against the other access.
    pub fn delta_conflict_with(
        &self,
        key: &Key,
        other: &Tracked<Status, Status>,
    ) -> Result<(), AccessConflict> {
        if self.operations.deltas.count() == 0 {
            return Ok(());
        }

        if self.is_newly_created() && other.is_newly_created() {
            return self.created_value_conflict(key, other);
        }

        self.creation_conflict(key, other, "Creation".to_string())?;
        self.read_conflict(key, other, "Delta".to_string())?;
        self.remove_conflict(key, other, "Remove".to_string())?;

        Ok(())
    }

    /// Checks a creation of `key` against the other access.
    pub fn creation_conflict_with(
        &self,
        key: &Key,
        other: &Tracked<Status, Status>,
    ) -> Result<(), AccessConflict> {
        if !self.is_newly_created() {
            return Ok(());
        }

        // self.creation_conflict(key, other, "Creation".to_string())?;
        self.existence_conflict(key, other, "Existence".to_string())?;
        self.read_conflict(key, other, "Read".to_string())?;
        if !other.is_newly_created() {
            self.delta_conflict_with(key, other)?;
        }
        self.remove_conflict(key, other, "Remove".to_string())?;

        self.created_value_conflict(key, other)
    }

    /// Checks an existence check of `key` against the other access.
    pub fn existence_conflict_with(
        &self,
        key: &Key,
        other: &Tracked<Status, Status>,
    ) -> Result<(), AccessConflict> {
        if self.operations.existence_checks.count() == 0 {
            return Ok(());
        }

        self.creation_conflict(key, other, "Creation".to_string())?;
        // self.existence_conflict(key, other, "Existence".to_string())?;
        // self.read_conflict(key, other, "Read".to_string())?;
        // self.delta_conflict(key, other, "Delta".to_string())?;
        self.remove_conflict(key, other, "Remove".to_string())?;
        Ok(())
    }

    /// Checks a removal of `key` against the other access.
    pub fn remove_conflict_with(
        &self,
        key: &Key,
        other: &Tracked<Status, Status>,
    ) -> Result<(), AccessConflict> {
        if self.operations.removes.count() == 0 {
            return Ok(());
        }

        self.creation_conflict(key, other, "Creation".to_string())?;
        self.existence_conflict(key, other, "Existence".to_string())?;
        self.read_conflict(key, other, "Read".to_string())?;
        self.write_conflict(key, other, "Write".to_string())?;
        self.delta_conflict(key, other, "Delta".to_string())?;
        Ok(())
    }
}

/// The rules a pair of accesses to one key is checked against.
impl Tracked<Status, Status> {
    /// Checks that two creations of `key` produced the same base, ignoring pending deltas, as
    /// deltas commute; a delta key's values don't matter.
    fn created_value_conflict(
        &self,
        key: &Key,
        other: &Tracked<Status, Status>,
    ) -> Result<(), AccessConflict> {
        if !crdt::KeyCodec::is_delta(key) && !self.value.current.equal_base(&other.value.current) {
            return Err(AccessConflict::CreationConflict(
                "Creation conflict with differing values".to_string(),
            ));
        }
        Ok(())
    }

    // 1. Checks for conflicts arising from creation operations on the current record.
    fn creation_conflict(
        &self,
        _key: &Key,
        other: &Tracked<Status, Status>,
        other_op: String,
    ) -> Result<(), AccessConflict> {
        if other.is_newly_created() {
            return Err(AccessConflict::ReadConflict(format!(
                "creation_conflict conflict detected with: {}",
                other_op
            )));
        }
        Ok(())
    }

    // 2. Checks for conflicts arising from existence checks on the current record.
    fn existence_conflict(
        &self,
        _key: &Key,
        other: &Tracked<Status, Status>,
        other_op: String,
    ) -> Result<(), AccessConflict> {
        if other.operations.existence_checks.count() > 0 {
            return Err(AccessConflict::ExistenceConflict(format!(
                "Existence conflict detected with: {}",
                other_op
            )));
        }
        Ok(())
    }

    // 3. Checks for conflicts arising from read operations on the current record.
    fn read_conflict(
        &self,
        _key: &Key,
        other: &Tracked<Status, Status>,
        other_op: String,
    ) -> Result<(), AccessConflict> {
        if other.operations.reads.count() > 0 {
            return Err(AccessConflict::ReadConflict(format!(
                "Reads conflict detected with: {}",
                other_op
            )));
        }
        Ok(())
    }
    // 4. Checks for conflicts arising from delta operations on the current record.
    fn delta_conflict(
        &self,
        _key: &Key,
        other: &Tracked<Status, Status>,
        other_op: String,
    ) -> Result<(), AccessConflict> {
        if other.operations.deltas.count() > 0 {
            return Err(AccessConflict::DeltaConflict(format!(
                "Delta conflict detected with: {}",
                other_op
            )));
        }
        Ok(())
    }

    // Checks for conflicts arising from write operations on the current record.
    fn write_conflict(
        &self,
        _key: &Key,
        other: &Tracked<Status, Status>,
        other_op: String,
    ) -> Result<(), AccessConflict> {
        if other.operations.writes.count() > 0 {
            return Err(AccessConflict::ReadConflict(format!(
                "Write conflict detected with: {}",
                other_op
            )));
        }
        Ok(())
    }

    //5. Checks for conflicts arising from remove operations on the current record.
    fn remove_conflict(
        &self,
        _key: &Key,
        other: &Tracked<Status, Status>,
        other_op: String,
    ) -> Result<(), AccessConflict> {
        if other.operations.removes.count() > 0 {
            return Err(AccessConflict::RemoveConflict(format!(
                "Remove conflict detected with: {}",
                other_op
            )));
        }
        Ok(())
    }
}
