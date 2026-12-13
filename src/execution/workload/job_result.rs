use crate::orchestrator::meta;
use std::collections::HashMap;

use alloy_evm::block::BlockExecutionError;
use alloy_evm::revm::context_interface::result::{ExecutionResult, ResultAndState};
use alloy_evm::revm::state::{Account, EvmState};
use op_alloy::consensus::OpReceiptEnvelope;
use op_revm::OpHaltReason as EvmHaltReason;

use super::{ID, join};
use crate::execution::{RecorderOutput, key::Key, output::ExecutionOutput, scalar};

use crate::{
    crdt::state::{
        Tracked,
        op::Operations,
        status::{Status, Tag},
        value::ValueSnapshots,
    },
    namespace,
    orchestrator::planner::Surcharge,
    orchestrator::resolver::{CommitDecision, CommitVerdict},
};
use alloy_primitives::{Address, Bytes, U256, map::Entry};

pub trait ReceiptStatus {
    fn mark_failed(&mut self);
}

impl ReceiptStatus for OpReceiptEnvelope {
    fn mark_failed(&mut self) {
        *self = Self::from_parts(
            false,
            self.cumulative_gas_used(),
            std::iter::empty(),
            self.tx_type(),
            self.deposit_nonce(),
            self.deposit_receipt_version(),
        );
    }
}

impl ReceiptStatus for () {
    fn mark_failed(&mut self) {}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HaltReason {
    Evm(EvmHaltReason),
    Custom(String),
}

/// A job's execution result, commit verdict, receipt, and inspector_record state reads.
pub struct JobResult<R, H = HaltReason> {
    pub id: ID,
    raw_result_and_state: Result<ResultAndState<H>, BlockExecutionError>,
    commit_result: Option<Result<ResultAndState<H>, BlockExecutionError>>,
    pub inspector_record: RecorderOutput, // From the inspector.
    pub receipt: Option<R>,
    pub sender: Address,
    pub fee: U256,
    pub fee_recipients: Vec<(Address, U256)>,
    /// A joiner's pool and settlement, debits then credits, which it keeps if rejected.
    pub join: (Vec<join::Change>, Vec<join::Change>),
    /// The job's surcharge, which its final gas used includes.
    pub surcharge: Surcharge,
    pub verdict: CommitVerdict<Key>, // Commit decision and conflict diagnostics
}

impl<R, H> JobResult<R, H> {
    /// Returns the execution result and verdict-filtered transitions, or an error for a pending verdict.
    pub fn result_and_state(&mut self) -> &Result<ResultAndState<H>, BlockExecutionError>
    where
        H: Clone,
        R: ReceiptStatus,
    {
        if self.raw_result_and_state.is_err() {
            return &self.raw_result_and_state;
        }

        // If the commit decision is still pending, return an error indicating so.
        if self.verdict.decision == CommitDecision::Pending {
            self.commit_result = Some(Err(BlockExecutionError::msg(format!(
                "job {:?} has a pending verdict",
                self.id
            ))));
            return self.commit_result.as_ref().unwrap();
        }

        // If the commit decision is accepted, return the raw result and state as-is.
        if self.verdict.decision == CommitDecision::Accepted {
            return &self.raw_result_and_state;
        }

        let executed = self.raw_result_and_state.as_ref().unwrap();
        let result = match &executed.result {
            ExecutionResult::Success { gas, .. }
                if self.verdict.decision == CommitDecision::Rejected =>
            {
                if let Some(receipt) = &mut self.receipt {
                    receipt.mark_failed();
                }
                ExecutionResult::Revert {
                    gas: *gas,
                    logs: Vec::new(),
                    output: Bytes::new(),
                }
            }
            _ => executed.result.clone(),
        };
        self.commit_result = Some(
            (if self.verdict.decision == CommitDecision::Dropped {
                self.receipt = None;
                Ok(EvmState::default())
            } else {
                self.retained_state()
            })
            .map(|state| ResultAndState::new(result, state))
            .map_err(BlockExecutionError::other),
        );
        self.commit_result.as_ref().unwrap()
    }

    /// Returns the final gas used, surcharged, unless the job was dropped or failed to execute.
    pub(crate) fn gas_used(&self) -> Option<u64> {
        if self.verdict.decision == CommitDecision::Dropped {
            return None;
        }
        self.raw_result_and_state
            .as_ref()
            .ok()
            .map(|executed| self.surcharge.gas(executed.result.tx_gas_used()))
    }

    pub fn new(
        id: ID,
        result_and_state: Result<ResultAndState<H>, BlockExecutionError>,
        receipt: Option<R>,
        inspector_record: RecorderOutput,
    ) -> Self {
        Self {
            id,
            raw_result_and_state: result_and_state,
            commit_result: None,
            receipt,
            inspector_record,
            sender: Address::ZERO,
            fee: U256::ZERO,
            fee_recipients: Vec::new(),
            join: (Vec::new(), Vec::new()),
            surcharge: Surcharge::default(),
            verdict: CommitVerdict {
                id,
                decision: CommitDecision::Pending,
                conflicts: Vec::new(),
            },
        }
    }
    /// Combines inspector_record operations form the inspector with EVM snapshots for the checker.
    pub fn to_records(&self, id: ID) -> Vec<ExecutionOutput<Key, Tracked<Status, Status>>> {
        let Ok(executed) = &self.raw_result_and_state else {
            return Vec::new();
        };
        let mut unique_accessed: HashMap<Key, Tracked<Status, Status>> = HashMap::new();

        // Add inspector_record operations to the unique accessed map.
        for item in &self.inspector_record {
            let tracked = item.data.clone_with_states(ValueSnapshots {
                original: item.data.original().clone(),
                current: item.data.current().clone(),
            });
            unique_accessed.insert(item.key.clone(), tracked);
        }

        // Get unique accessed records from the evmState and
        // combine them with the inspector_record operations.
        for (key, mut journal_records) in self.collect_state_changes() {
            // At this point, the unique accessed map only
            // have keys from the inspector_record operations.
            if let Some(inspector_record) = unique_accessed.get(&key) {
                // Add inspector_record counts to the journal-derived counts.
                journal_records
                    .operations
                    .merge(inspector_record.operations);
            }
            unique_accessed.insert(key, journal_records);
        }
        unique_accessed
            .into_iter()
            .map(|(key, data)| ExecutionOutput {
                id,
                key,
                gas_used: self.surcharge.gas(executed.result.tx_gas_used()),
                accumulated_gas: 0,
                data,
            })
            .collect()
    }

    /// Exports REVM account and storage accesses without consuming the result.
    fn collect_state_changes(&self) -> Vec<(Key, Tracked<Status, Status>)> {
        // Collect account delta records for the job.
        let mut records = self.collect_account_changes();

        // Collect storage delta records for the job.
        records.extend(self.collect_storage_changes());
        records
    }

    /// Collects account records from the result state, each field under its own key: the code
    /// when it changed, the balance and nonce as account-owned scalars when they changed, and the
    /// account itself (existence).
    fn collect_account_changes(&self) -> Vec<(Key, Tracked<Status, Status>)> {
        let Ok(result_and_state) = &self.raw_result_and_state else {
            return Vec::new();
        };
        let mut records = Vec::with_capacity(result_and_state.state.len());

        for (address, account) in &result_and_state.state {
            let mut operations = Operations::default();

            let original = if account.is_loaded_as_not_existing() || account.is_created() {
                Tag::Missing
            } else {
                Tag::Stripped
            };

            // A deployment writes the code; the load's read comes from the job's recorder.
            if account.info.code_hash != account.original_info().code_hash {
                let mut operations = Operations::default();
                operations.writes.increment();
                records.push((
                    Key::Code(*address),
                    Tracked {
                        value: ValueSnapshots {
                            original: Status::Tag(original),
                            current: Status::Tag(Tag::Stripped),
                        },
                        operations,
                    },
                ));
            }

            // Only a change of existence changes the account itself; balance and nonce changes
            // are their scalars' records.
            let current = if account.is_selfdestructed() {
                operations.removes.increment();
                Tag::Deleted
            } else if account.is_created()
                || (account.is_loaded_as_not_existing() && !account.is_empty())
            {
                operations.deltas.increment();
                if account.is_empty() {
                    Tag::Default // Two transactions write the same default value with no conflict.
                } else {
                    Tag::Stripped
                }
            } else {
                Tag::Missing
            };

            // Balance and nonce changes carry their values, for the sum checkers to rebuild the
            // scalars; a missing account's zero stays missing.
            let status = |before: U256| {
                if original == Tag::Missing && before.is_zero() {
                    Status::Tag(Tag::Missing)
                } else {
                    Status::Value(before)
                }
            };
            for (key, before, after) in [
                (
                    Key::balance(*address),
                    account.original_info().balance,
                    account.info.balance,
                ),
                (
                    Key::nonce(*address),
                    U256::from(account.original_info().nonce),
                    U256::from(account.info.nonce),
                ),
            ] {
                if before != after {
                    let mut operations = Operations::default();
                    operations.deltas.increment();
                    records.push((
                        key,
                        Tracked {
                            value: ValueSnapshots {
                                original: status(before),
                                current: Status::Value(after),
                            },
                            operations,
                        },
                    ));
                }
            }

            records.push((
                Key::Account(*address),
                Tracked {
                    value: ValueSnapshots {
                        original: Status::Tag(original),
                        current: Status::Tag(current),
                    },
                    operations,
                },
            ));
        }
        records
    }

    /// Collects storage records from the result state for access and bound checks.
    /// It need to handle both original and current storage slot values.
    fn collect_storage_changes(&self) -> Vec<(Key, Tracked<Status, Status>)> {
        let Ok(result_and_state) = &self.raw_result_and_state else {
            return Vec::new();
        };
        let mut records = Vec::new();

        for (address, account) in &result_and_state.state {
            for (slot_key, value) in &account.storage {
                let mut operations = Operations::default();

                let original = if value.original_value().is_zero() {
                    Tag::Missing
                } else {
                    Tag::Stripped
                };

                let decoded = scalar::KeyCodec::decode(*slot_key);
                let current = if let Some((_, _, property, _)) = decoded
                    && property == scalar::Property::Value as u8
                {
                    let slots = scalar::Scalar::new(*slot_key);
                    if [
                        slots.min,
                        slots.max,
                        slots.value,
                        slots.pos_delta,
                        slots.neg_delta,
                    ]
                    .iter()
                    .any(|key| {
                        account
                            .storage
                            .get(key)
                            .is_some_and(|slot| slot.is_changed())
                    }) {
                        operations.deltas.increment();
                    }
                    Status::Tag(original)
                } else if !value.is_changed() {
                    Status::Tag(original)
                } else if !value.original_value().is_zero()
                    && value.present_value().is_zero()
                    && namespace::Codec::decode(*slot_key).is_none()
                {
                    // For evm native slot. None zero => Zero is considered a removal.
                    operations.removes.increment();
                    Status::Tag(Tag::Deleted)
                } else if crate::crdt::KeyCodec::decode(*slot_key).is_some()
                    || meta::Codec::is_crdt(*slot_key)
                {
                    operations.deltas.increment();
                    Status::Tag(Tag::Stripped)
                } else {
                    // A write carries its data, so writes of different data conflict.
                    operations.writes.increment();
                    Status::Value(value.present_value())
                };

                // Scalar slots carry their words, for the sum checkers to rebuild the scalars.
                let status = |word: U256| {
                    if word.is_zero() {
                        Status::Tag(Tag::Missing)
                    } else {
                        Status::Value(word)
                    }
                };
                let (original, current) = match decoded {
                    Some(_) => (
                        status(value.original_value()),
                        status(value.present_value()),
                    ),
                    None => (Status::Tag(original), current),
                };

                records.push((
                    Key::Storage(*address, *slot_key),
                    Tracked {
                        value: ValueSnapshots { original, current },
                        operations,
                    },
                ));
            }
        }

        records
    }

    // When a transaction is rejected, we only want to keep the fee and
    // nonce changes in the state, plus a joiner's pool and settlement.
    // This fn constructs a new EvmState containing only these updates.
    fn retained_state(&self) -> Result<EvmState, std::io::Error> {
        let Ok(executed) = &self.raw_result_and_state else {
            return Ok(EvmState::default());
        };

        let mut state = EvmState::default();
        // Keep the nonce transition from the original execution account.
        if let Some(sender) = executed.state.get(&self.sender) {
            let mut account = Account::from(sender.original_info()).with_touched_mark();
            account.info.nonce = sender.info.nonce;
            state.insert(self.sender, account);
        }

        // A joiner's pool and settlement credits, its debits and the fee, then the fee recipients
        // (OP has several), each on its baseline account or on the sender above.
        let (debits, credits) = &self.join;
        let fee = [(self.sender, self.fee)];
        let changes = credits
            .iter()
            .map(|change| (change, true))
            .chain(debits.iter().chain(&fee).map(|change| (change, false)))
            .chain(self.fee_recipients.iter().map(|change| (change, true)));
        for (&(address, amount), credit) in changes {
            if amount.is_zero() {
                continue;
            }
            let account = match state.entry(address) {
                Entry::Occupied(account) => account.into_mut(),
                Entry::Vacant(entry) => {
                    let original = executed
                        .state
                        .get(&address)
                        .expect("a balance change's account is present in the executed state")
                        .original_info();
                    entry.insert(Account::from(original).with_touched_mark())
                }
            };
            let balance = &mut account.info.balance;
            *balance = if credit {
                balance.checked_add(amount)
            } else {
                balance.checked_sub(amount)
            }
            .ok_or_else(|| {
                std::io::Error::other(format!(
                    "the balance of {address} can't change by {amount} for a rejected transaction"
                ))
            })?;
        }
        Ok(state)
    }
}

#[cfg(test)]
#[path = "../tests/job_result.rs"]
mod tests;
