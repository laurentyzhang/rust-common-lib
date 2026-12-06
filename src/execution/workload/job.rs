use super::JobResult;
use super::join;
use crate::orchestrator::meta::{CalleeId, Meta};
use crate::orchestrator::scheduler::sender::Sender;
use alloy_evm::{
    Evm,
    block::{BlockExecutionError, BlockExecutor, ExecutableTx, TxResult},
    revm::context_interface::{Cfg, Transaction},
    revm::database_interface::WrapDatabaseRef,
    revm::{Database, DatabaseCommit, DatabaseRef},
};
use alloy_op_evm::block::OpTxEnv;
use alloy_primitives::{Address, TxKind, U256};
use op_alloy::consensus::DEPOSIT_TX_TYPE_ID;
use op_revm::{L1BlockInfo, constants::*};
use std::ops::DerefMut;

use crate::execution::{ArcologyEvm, ArcologyTx, Recorder, key::Key};

#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ID {
    /// Block number containing this transaction.
    pub block: u64,
    /// Original zero-based transaction position within the block.
    pub global: u64,
    /// Zero-based generation position in the finalized plan.
    pub generation: u64,
    /// Zero-based sequence position within the generation.
    pub sequence: u64,
    /// Zero-based job position within the sequence.
    pub job: u64,
}

impl ID {
    /// Creates an unscheduled ID. The scheduler fills in its plan coordinates.
    pub const fn new(block: u64, global: u64) -> Self {
        Self {
            block,
            global,
            generation: 0,
            sequence: 0,
            job: 0,
        }
    }
}

/// Transaction data supplied to the scheduler before planning.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Job<Tx> {
    /// Original executable transaction carried through scheduling.
    pub tx: Tx,
    /// Stable global ID plus the location assigned by the scheduler.
    pub id: ID,
    pub sender: Sender,
    pub nonce: u64,
    /// L1-originated OP deposit transaction.
    pub is_l1_deposit: bool,
    /// Full destination address used for contract metadata storage.
    pub contract: Option<Address>,
    pub meta: Meta,
    /// A joiner's triggers accepted and succeeded in the previous generation, which it draws its
    /// pool from and settles with; its generation sets them before it runs.
    pub triggers: Vec<join::Trigger>,
}

/// Supplies a transaction's declared gas limit for planning and execution.
pub trait TransactionGasLimit {
    /// Returns the gas limit declared by the transaction.
    fn gas_limit(&self) -> u64;
}

impl<TxEnv: Transaction, R> TransactionGasLimit for (TxEnv, R) {
    /// Reads the declared limit from the transaction environment.
    fn gas_limit(&self) -> u64 {
        self.0.gas_limit()
    }
}

#[cfg(test)]
impl TransactionGasLimit for () {
    /// Gives scheduling-only test jobs a zero gas reservation.
    fn gas_limit(&self) -> u64 {
        0
    }
}

impl<Tx> Job<Tx> {
    pub(crate) fn id(&self) -> Option<CalleeId> {
        (self.contract.is_some() || self.meta.id != CalleeId::default()).then_some(self.meta.id)
    }

    /// Executes one transaction, commits it to the database, and returns its raw outcome. A trigger
    /// prepays its join gas out of its own gas and gets it back at its refund step if it reverts; a
    /// joiner runs with its triggers' pool on top of its own gas and settles with them at its
    /// refund step, whether it succeeds or reverts.
    pub fn run<E, DB>(self, executor: &mut E) -> JobResult<E::Receipt, <E::Evm as Evm>::HaltReason>
    where
        E: BlockExecutor,
        E::Evm: Evm<DB = DB, Tx = ArcologyTx> + DerefMut<Target = ArcologyEvm<DB, Recorder>>,
        E::Receipt: Clone,
        DB: Database + DatabaseCommit + DatabaseRef + std::fmt::Debug,
        Tx: ExecutableTx<E>,
    {
        executor.evm_mut().reset_reads(self.id.global);
        // Only a planned trigger's fork phase sees `inJoinPhase()` false.
        let is_trigger = self.meta.trigger_prepaid_gas > 0 && !self.meta.in_join_phase;
        executor.evm_mut().set_in_join_phase(!is_trigger);
        let (mut tx, recovered) = self.tx.into_parts();
        let evm = executor.evm_mut().deref_mut();
        let block = evm.block().clone();
        let spec = evm.cfg_env().spec;
        let charge_fees =
            tx.tx_type() != DEPOSIT_TX_TYPE_ID && !evm.cfg_env().is_fee_charge_disabled();
        let l1_info = if charge_fees {
            L1BlockInfo::try_fetch(&mut WrapDatabaseRef(evm.db()), block.number, spec)
                .map_err(BlockExecutionError::other)
        } else {
            Ok(L1BlockInfo::default())
        };
        let sender = tx.caller();
        let gas_price = tx.effective_gas_price(block.basefee as u128);
        let encoded = tx.encoded_bytes().cloned().unwrap_or_default();

        // Debit the trigger's prepayment, or credit the joiner its triggers' pool.
        let gas_limit = tx.gas_limit();
        let pool = join::pool(&self.triggers, gas_price);
        let prepaid = U256::from(self.meta.trigger_prepaid_gas) * U256::from(gas_price);
        let prepay = if is_trigger {
            let Some(limit) = gas_limit.checked_sub(self.meta.trigger_prepaid_gas) else {
                return JobResult::new(
                    self.id,
                    Err(BlockExecutionError::msg(
                        "gas not enough to prepay for the join phase",
                    )),
                    None,
                    executor.evm_mut().drain_recorder(),
                );
            };
            tx.set_gas_limit(limit);
            (vec![(sender, prepaid)], Vec::new())
        } else {
            tx.set_gas_limit(gas_limit + pool);
            let value = U256::from(pool) * U256::from(gas_price);
            (Vec::new(), vec![(sender, value)])
        };
        let before = match join::adjust(executor.evm_mut().db_mut(), &prepay.0, &prepay.1) {
            Ok(before) => before,
            Err(error) => {
                return JobResult::new(
                    self.id,
                    Err(BlockExecutionError::msg(error)),
                    None,
                    executor.evm_mut().drain_recorder(),
                );
            }
        };

        let mut result_and_state = None;
        let execution =
            executor.execute_transaction_with_result_closure((tx, recovered), |result| {
                result_and_state = Some(result.result().clone());
            });
        let mut l1_info = match execution.and(l1_info) {
            Ok(info) => info,
            Err(error) => {
                return JobResult::new(
                    self.id,
                    Err(error),
                    None,
                    executor.evm_mut().drain_recorder(),
                );
            }
        };
        let receipt = executor
            .receipts()
            .last()
            .cloned()
            .expect("a committed transaction has a receipt");
        let mut executed = result_and_state.expect("a successful execution has a result");
        // The refund step: a reverted trigger gets its prepayment back; a joiner settles.
        let refund = if is_trigger {
            let credits = if executed.result.is_success() {
                Vec::new()
            } else {
                vec![(sender, prepaid)]
            };
            (Vec::new(), credits)
        } else {
            let (back, credits) = join::settle(
                &self.triggers,
                sender,
                gas_price,
                gas_limit,
                pool,
                executed.result.tx_gas_used(),
            );
            (vec![(sender, back)], credits)
        };
        let after = match join::adjust(executor.evm_mut().db_mut(), &refund.0, &refund.1) {
            Ok(after) => after,
            Err(error) => {
                return JobResult::new(
                    self.id,
                    Err(BlockExecutionError::msg(error)),
                    None,
                    executor.evm_mut().drain_recorder(),
                );
            }
        };
        join::record(&mut executed.state, before, after);
        // Every account the job loaded is a read of its code, including targets without code.
        let recorder = executor.evm_mut().deref_mut().inspector_mut();
        for address in executed.state.keys() {
            recorder.log_read(Key::Code(*address));
        }
        let inspector_records = executor.evm_mut().drain_recorder();
        let gas = U256::from(executed.result.tx_gas_used());
        let mut raw = JobResult::new(self.id, Ok(executed), Some(receipt), inspector_records);
        raw.sender = sender;
        raw.gas_price = gas_price;
        if charge_fees {
            let l1_fee = l1_info.calculate_tx_l1_cost(&encoded, spec);
            let operator_fee = l1_info.operator_fee_charge(&encoded, gas, spec);
            raw.fee = gas * U256::from(gas_price) + l1_fee + operator_fee;
            raw.fee_recipients = vec![
                (
                    block.beneficiary,
                    gas * U256::from(gas_price.saturating_sub(block.basefee as u128)),
                ),
                (BASE_FEE_RECIPIENT, gas * U256::from(block.basefee)),
                (L1_FEE_RECIPIENT, l1_fee),
                (OPERATOR_FEE_RECIPIENT, operator_fee),
            ];
        }
        raw
    }
}

impl<TxEnv: Transaction, R> Job<(TxEnv, R)> {
    /// Builds a job from an executable transaction.
    pub fn new(id: ID, (tx_env, recovered): (TxEnv, R)) -> Self {
        let (contract, callee) = match tx_env.kind() {
            TxKind::Call(to) => {
                let mut selector = [0u8; 4];
                let input = tx_env.input();
                let n = input.len().min(4);
                selector[..n].copy_from_slice(&input[..n]);
                (Some(to), CalleeId::new(to, selector))
            }
            TxKind::Create => (None, CalleeId::default()),
        };
        Self {
            id,
            sender: tx_env.caller().0.0,
            nonce: tx_env.nonce(),
            is_l1_deposit: tx_env.tx_type() == DEPOSIT_TX_TYPE_ID,
            contract,
            meta: Meta {
                id: callee,
                ..Meta::default()
            },
            triggers: Vec::new(),
            tx: (tx_env, recovered),
        }
    }
}
