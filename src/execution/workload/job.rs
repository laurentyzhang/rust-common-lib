use super::JobResult;
use super::join;
use crate::orchestrator::meta::{CalleeId, Meta};
use crate::orchestrator::planner::Surcharge;
use crate::orchestrator::scheduler::sender::Sender;
use alloy_evm::revm::state::EvmState;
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
use std::cell::RefCell;
use std::ops::DerefMut;

use crate::execution::evm::state::StateOverlay;
use crate::execution::{ArcologyEvm, ArcologyTx, Recorder, StateDb, key::Key};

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
    /// A joiner's triggers, which it draws its pool from and settles with; its generation reads
    /// them from its callee's trigger list before it runs.
    pub triggers: Vec<join::Trigger>,
    /// Set by the scheduler; multiplies the gas the job uses.
    pub surcharge: Surcharge,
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

    /// Returns the most gas the job can count against the block: its declared limit, surcharged.
    pub fn gas_limit(&self) -> u64
    where
        Tx: TransactionGasLimit,
    {
        self.surcharge.gas(self.tx.gas_limit())
    }

    /// Executes one transaction, commits it to the database, and returns its raw outcome. Every
    /// call prepays its join gas out of its own gas, failing if its gas limit can't cover it. A
    /// trigger's prepayment waits in the pool for its joiner and comes back at its refund step if
    /// it reverts; if it succeeds, it enters its callee's trigger list. A joiner takes the pool, its
    /// own share included, and settles with its triggers at its refund step, whether it succeeds,
    /// reverts or is rejected. A fee-paying job also prepays its surcharge on its whole gas limit
    /// and gets back what its gas used doesn't take; the fee recipients get the rest.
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

        // Every call pays its prepayment into the pool; a joiner then takes the pool, its own share
        // included, on top of the rest of its gas.
        let gas_limit = tx.gas_limit();
        let pool = join::pool(&self.triggers, gas_price);
        let prepaid = U256::from(self.meta.trigger_prepaid_gas) * U256::from(gas_price);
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
        let (limit, credit) = if is_trigger {
            (limit, U256::ZERO)
        } else {
            (
                gas_limit + pool,
                prepaid + U256::from(pool) * U256::from(gas_price),
            )
        };
        tx.set_gas_limit(limit);
        let prepay = (vec![(sender, prepaid)], vec![(sender, credit)]);
        let price = U256::from(gas_price);
        let surcharge = match charge_fees {
            true => U256::from(self.surcharge.extra(limit)) * price,
            false => U256::ZERO,
        };
        let debits = [prepay.0.as_slice(), &[(sender, surcharge)]].concat();
        let before = match join::adjust(executor.evm_mut().db_mut(), &debits, &prepay.1) {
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
        // The surcharge on the gas used goes to the fee recipients; the rest comes back.
        let used = executed.result.tx_gas_used();
        let gas = U256::from(self.surcharge.gas(used));
        let mut credits = refund.1.clone();
        if charge_fees {
            let extra = U256::from(self.surcharge.extra(used));
            let tip = U256::from(gas_price.saturating_sub(block.basefee as u128));
            credits.extend([
                (sender, surcharge - extra * price),
                (block.beneficiary, extra * tip),
                (BASE_FEE_RECIPIENT, extra * U256::from(block.basefee)),
            ]);
        }
        let after = match join::adjust(executor.evm_mut().db_mut(), &refund.0, &credits) {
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
        // A trigger that succeeded enters its callee's trigger list, in its own state.
        if is_trigger && executed.result.is_success() {
            let db = executor.evm_mut().db_mut();
            let list = RefCell::new(StateDb::with_fallback(
                StateOverlay::new(EvmState::default(), StateOverlay::copy_balance_nonce),
                Some(&*db),
            ));
            let key = join::SenderNonce {
                sender,
                nonce: if self.is_l1_deposit {
                    self.id.global
                } else {
                    self.nonce
                },
            };
            if let Err(error) = join::Trigger::list(&list, self.meta.id).put(&key, &gas_price) {
                return JobResult::new(
                    self.id,
                    Err(BlockExecutionError::other(error)),
                    None,
                    executor.evm_mut().drain_recorder(),
                );
            }
            let entered = list.into_inner().into_inner();
            db.commit(entered.clone());
            for (address, mut account) in entered {
                let storage = std::mem::take(&mut account.storage);
                executed
                    .state
                    .entry(address)
                    .or_insert(account)
                    .storage
                    .extend(storage);
            }
        }
        // Every account the job loaded is a read of its code, including targets without code.
        let recorder = executor.evm_mut().deref_mut().inspector_mut();
        for address in executed.state.keys() {
            recorder.log_read(Key::Code(*address));
        }
        let inspector_records = executor.evm_mut().drain_recorder();
        let mut raw = JobResult::new(self.id, Ok(executed), Some(receipt), inspector_records);
        raw.sender = sender;
        raw.surcharge = self.surcharge;
        // A joiner keeps its pool and settlement if rejected; a trigger's prepayment goes with it.
        if !is_trigger {
            let (mut debits, mut credits) = prepay;
            debits.extend(refund.0);
            credits.extend(refund.1);
            raw.join = (debits, credits);
        }
        if charge_fees {
            let l1_fee = l1_info.calculate_tx_l1_cost(&encoded, spec);
            let operator_fee = l1_info.operator_fee_charge(&encoded, U256::from(used), spec);
            raw.fee = gas * price + l1_fee + operator_fee;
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
            surcharge: Surcharge::default(),
            tx: (tx_env, recovered),
        }
    }
}
