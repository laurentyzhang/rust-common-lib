//! The join phase's gas: each trigger's sender prepays its share in its own transaction and gets it
//! back there if the trigger reverts; the joiner, in the next generation, is credited its triggers'
//! pool and settles with them in its own transaction, giving back what the join work didn't use.
//! Every debit is matched by credits.

use alloy_evm::revm::{
    Database, DatabaseCommit,
    state::{Account, EvmState},
};
use alloy_primitives::{Address, U256, map::Entry};

/// A balance change: the account and the amount.
pub(crate) type Change = (Address, U256);

/// A trigger accepted and succeeded in the previous generation, as its joiner settles with it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Trigger {
    pub sender: Address,
    pub gas_price: u128,
    pub prepaid_gas: u64,
    pub gas_used: u64,
}

/// Prepayment value and refunds of one trigger.
impl Trigger {
    /// Returns the value this trigger's sender prepaid.
    pub fn prepaid(&self) -> U256 {
        U256::from(self.prepaid_gas) * U256::from(self.gas_price)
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

/// Settles a join call credited `pool` gas that used `gas_used` in all. The join work is the gas
/// used above the triggers' median, at least what exceeds the call's own `gas_limit`, at most the
/// pool, shared by the triggers and the join call: the join call's share stays in its own gas, the
/// prepayments cover the triggers' shares. Returns what the join sender gives back of the pool,
/// and the credits: the prepayments' leftover to the triggers in proportion to their prepayments,
/// the rounding remainder to the join sender.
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
    let mut used = triggers
        .iter()
        .map(|trigger| trigger.gas_used)
        .collect::<Vec<_>>();
    used.sort_unstable();
    let median = used[used.len() / 2];
    let work = gas_used
        .saturating_sub(median)
        .max(gas_used.saturating_sub(gas_limit))
        .min(pool);
    let paid = work - work / (triggers.len() as u64 + 1);
    let price = U256::from(gas_price);
    let back = U256::from(pool - paid) * price;

    let prepaid = triggers
        .iter()
        .fold(U256::ZERO, |sum, trigger| sum + trigger.prepaid());
    let prices = triggers.iter().fold(U256::ZERO, |sum, trigger| {
        sum + U256::from(trigger.gas_price)
    });
    let leftover = prepaid - U256::from(paid) * price;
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
