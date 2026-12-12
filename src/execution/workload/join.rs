//! The join phase's gas: every call's sender prepays its share in its own transaction; a trigger's
//! comes back there if the trigger reverts; the joiner, in the next generation, is credited the
//! pool, its own share included, and settles with its triggers in its own transaction: what its gas and the pool leave unused goes
//! back to all of them in proportion to their gas prices. Every debit is matched by credits.
//! A trigger that succeeds enters its callee's trigger list in its own state; the joiner takes the
//! list as its generation starts, and the engine deletes what it took once the generation folds.

use alloy_evm::revm::{
    Database, DatabaseCommit,
    state::{Account, EvmState},
};
use alloy_primitives::{Address, U256, map::Entry};
use std::fmt::Debug;

use crate::common::codec::{self, Decodable, Encodable};
use crate::execution::{Kv, set};
use crate::orchestrator::meta::CalleeId;
use crate::store::SlotStore;

/// A balance change: the account and the amount.
pub(crate) type Change = (Address, U256);

/// A trigger accepted and succeeded in the previous generation, as its joiner settles with it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Trigger {
    pub sender: Address,
    pub gas_price: u128,
    pub prepaid_gas: u64,
}

/// Prepayment value and the trigger list of one trigger.
impl Trigger {
    /// Returns the value this trigger's sender prepaid.
    pub fn prepaid(&self) -> U256 {
        U256::from(self.prepaid_gas) * U256::from(self.gas_price)
    }

    /// Returns `callee`'s trigger list on `store`: each trigger's sender and nonce to its gas
    /// price, Kv [Conflicts::Free][selector][0, 0] in the callee's storage.
    pub fn list<S: SlotStore + Copy>(store: S, callee: CalleeId) -> Kv<S, SenderNonce, u128>
    where
        S::Error: Debug,
    {
        let [a, b, c, d] = callee.selector;
        Kv::new(
            store,
            callee.account,
            [set::Conflicts::Free as u8, a, b, c, d, 0, 0],
        )
    }
}

/// A trigger's key in its callee's trigger list: its sender and nonce, a Multiprocessor job's
/// index in its run as the nonce.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SenderNonce {
    pub sender: Address,
    pub nonce: u64,
}

/// One word, [0:4][sender:20][nonce:8]: the zeros lead, so the word reads as the number.
impl Encodable for SenderNonce {
    /// Encodes as 32 bytes.
    fn encode(&self) -> Vec<u8> {
        let mut bytes = vec![0; 4];
        bytes.extend_from_slice(self.sender.as_slice());
        bytes.extend_from_slice(&self.nonce.to_be_bytes());
        bytes
    }
}

/// Reads the word `encode` wrote.
impl Decodable for SenderNonce {
    /// Decodes exactly 32 bytes whose first 4 are zero.
    fn decode(bytes: &[u8]) -> Result<Self, codec::Error> {
        if bytes.len() != 32 || bytes[..4] != [0; 4] {
            return Err(codec::Error::Invalid);
        }
        Ok(Self {
            sender: Address::from_slice(&bytes[4..24]),
            nonce: u64::decode(&bytes[24..])?,
        })
    }
}

/// Returns the triggers' prepaid gas and its value.
pub(crate) fn prepaid(triggers: &[Trigger]) -> (u64, U256) {
    triggers
        .iter()
        .fold((0, U256::ZERO), |(gas, value), trigger| {
            (
                gas.saturating_add(trigger.prepaid_gas),
                value + trigger.prepaid(),
            )
        })
}

/// Returns the join call's pool: the triggers' prepaid gas, capped at what its value buys at the
/// join call's gas price.
pub(crate) fn cap((gas, value): (u64, U256), gas_price: u128) -> u64 {
    if gas_price == 0 {
        return gas;
    }
    gas.min((value / U256::from(gas_price)).saturating_to())
}

/// Returns the pool of a join call with these triggers at its gas price.
pub(crate) fn pool(triggers: &[Trigger], gas_price: u128) -> u64 {
    cap(prepaid(triggers), gas_price)
}

/// Settles a join call that ran on its own `gas_limit` plus `pool` gas, burned together, and used
/// `gas_used` in all. The leftover, the unused gas at the join call's price plus any prepayment the
/// pool didn't carry, goes back to the triggers and the join call in proportion to their gas
/// prices. Returns the unused gas's value, which the join sender gives back, and the credits: the
/// triggers' shares, then the join sender's share with the rounding remainder.
pub(crate) fn settle(
    triggers: &[Trigger],
    sender: Address,
    gas_price: u128,
    gas_limit: u64,
    pool: u64,
    gas_used: u64,
) -> (U256, Vec<Change>) {
    if triggers.is_empty() {
        return (U256::ZERO, Vec::new());
    }
    let price = U256::from(gas_price);
    let back = U256::from((gas_limit + pool).saturating_sub(gas_used)) * price;
    let (_, prepaid) = prepaid(triggers);
    let prices = triggers
        .iter()
        .fold(price, |sum, trigger| sum + U256::from(trigger.gas_price));
    let leftover = back + prepaid - U256::from(pool) * price;
    let mut remainder = leftover;
    let mut credits = Vec::with_capacity(triggers.len() + 1);
    if !prices.is_zero() {
        for trigger in triggers {
            let refund = leftover * U256::from(trigger.gas_price) / prices;
            remainder -= refund;
            credits.push((trigger.sender, refund));
        }
    }
    credits.push((sender, remainder));
    (back, credits)
}

/// Records the balance changes `adjust` made around a job's execution in its result state:
/// `before` (the prepayment or pool) shifts the original balances the EVM loaded, `after` (the
/// refund step) their present ones; accounts the EVM didn't load are added.
pub(crate) fn record(state: &mut EvmState, before: EvmState, after: EvmState) {
    for (address, account) in before {
        match state.get_mut(&address) {
            Some(loaded) => {
                loaded.original_info_mut().balance = account.original_info().balance;
            }
            None => {
                state.insert(address, account);
            }
        }
    }
    for (address, account) in after {
        match state.get_mut(&address) {
            Some(loaded) => loaded.info.balance = account.info.balance,
            None => {
                state.insert(address, account);
            }
        }
    }
}

/// Applies `debits` then `credits` to `db` and returns every account they touched, its balance
/// before the changes as the original and after them as the present.
pub(crate) fn adjust<DB: Database + DatabaseCommit>(
    db: &mut DB,
    debits: &[Change],
    credits: &[Change],
) -> Result<EvmState, String> {
    let mut state = EvmState::default();
    let changes = debits
        .iter()
        .map(|change| (change, false))
        .chain(credits.iter().map(|change| (change, true)));
    for (&(address, amount), credit) in changes {
        if amount.is_zero() {
            continue;
        }
        let account = match state.entry(address) {
            Entry::Occupied(account) => account.into_mut(),
            Entry::Vacant(entry) => {
                let info = db
                    .basic(address)
                    .map_err(|error| error.to_string())?
                    .unwrap_or_default();
                entry.insert(Account::from(info).with_touched_mark())
            }
        };
        let balance = &mut account.info.balance;
        *balance = if credit {
            balance.checked_add(amount)
        } else {
            balance.checked_sub(amount)
        }
        .ok_or_else(|| format!("the balance of {address} can't change by {amount}"))?;
    }
    db.commit(state.clone());
    Ok(state)
}

#[cfg(test)]
#[path = "../tests/join.rs"]
mod tests;
