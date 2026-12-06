use super::*;
use crate::execution::StateDb;
use alloy_evm::revm::state::AccountInfo;

fn trigger(index: u8, gas_price: u128, gas_used: u64) -> Trigger {
    Trigger {
        sender: Address::with_last_byte(index),
        gas_price,
        prepaid_gas: 1_000,
        gas_used,
    }
}

/// Sums the amounts of `changes`.
fn total(changes: &[Change]) -> U256 {
    changes
        .iter()
        .fold(U256::ZERO, |sum, (_, amount)| sum + amount)
}

#[test]
fn the_pool_is_capped_at_what_the_triggers_prepaid_at_the_join_price() {
    let triggers = [trigger(1, 10, 0), trigger(2, 30, 0)];
    // They prepaid 1_000 * (10 + 30) = 40_000: 2_000 gas at 20, 1_000 gas at 40.
    assert_eq!(pool(&triggers, 20), 2_000);
    assert_eq!(pool(&triggers, 40), 1_000);
    assert_eq!(pool(&triggers, 0), 2_000);
    assert_eq!(pool(&[], 10), 0);
}

#[test]
fn the_join_work_above_the_median_is_shared_and_the_rest_goes_back() {
    let join = Address::with_last_byte(9);
    let triggers = [
        trigger(1, 10, 300),
        trigger(2, 30, 500),
        trigger(3, 20, 400),
    ];
    let pool = pool(&triggers, 20);
    assert_eq!(pool, 3_000);
    // Join work: 1_400 - median 400 = 1_000 gas, shared four ways: the prepayments cover the
    // triggers' 750 at 20, the join call keeps its 250 in its own gas.
    let (back, credits) = settle(&triggers, join, 20, 10_000, pool, 1_400);
    assert_eq!(back, U256::from(2_250 * 20));
    // The prepayments' leftover, 60_000 - 15_000, goes back in proportion to the prices: 10:30:20.
    assert_eq!(
        credits[0],
        (triggers[0].sender, U256::from(45_000 * 10 / 60))
    );
    assert_eq!(
        credits[1],
        (triggers[1].sender, U256::from(45_000 * 30 / 60))
    );
    assert_eq!(
        credits[2],
        (triggers[2].sender, U256::from(45_000 * 20 / 60))
    );
    // Nothing is created or lost: prepayments plus what comes back equal the pool plus the credits.
    let prepaid = U256::from(1_000 * (10 + 30 + 20));
    assert_eq!(prepaid + back, U256::from(pool * 20) + total(&credits));
}

#[test]
fn the_join_sender_pays_at_most_its_own_gas_limit_and_the_pool_at_most_itself() {
    let join = Address::with_last_byte(9);
    let triggers = [trigger(1, 10, 2_000), trigger(2, 10, 2_000)];
    // Its own limit is 500, so of 1_500 gas used, 1_000 is join work despite the high median;
    // the prepayments cover the triggers' 667 of it.
    let (back, _) = settle(&triggers, join, 10, 500, 2_000, 1_500);
    assert_eq!(back, U256::from((2_000 - 667) * 10));
    // Join work never exceeds the pool: the prepayments cover the triggers' 1_334 of 2_000.
    let (back, _) = settle(&triggers, join, 10, 500, 2_000, 9_000);
    assert_eq!(back, U256::from((2_000 - 1_334) * 10));
}

#[test]
fn a_join_with_no_triggers_settles_nothing() {
    let (back, credits) = settle(&[], Address::with_last_byte(9), 10, 500, 0, 400);
    assert!(back.is_zero() && credits.is_empty());
}

#[test]
fn adjustments_record_balances_before_and_after_and_refuse_overdrafts() {
    let (from, to) = (Address::with_last_byte(1), Address::with_last_byte(2));
    let mut db = StateDb::new(EvmState::from_iter([(
        from,
        Account::from(AccountInfo {
            balance: U256::from(100),
            ..Default::default()
        }),
    )]));
    let moved = adjust(&mut db, &[(from, U256::from(40))], &[(to, U256::from(40))]).unwrap();
    assert_eq!(moved[&from].original_info().balance, U256::from(100));
    assert_eq!(moved[&from].info.balance, U256::from(60));
    assert_eq!(moved[&to].info.balance, U256::from(40));
    assert_eq!(db.basic(to).unwrap().unwrap().balance, U256::from(40));
    assert!(adjust(&mut db, &[(from, U256::from(61))], &[]).is_err());

    // Made before execution, the change shifts the original the EVM loaded.
    let mut state = EvmState::from_iter([(
        from,
        Account::from(AccountInfo {
            balance: U256::from(60),
            ..Default::default()
        }),
    )]);
    record(&mut state, moved, EvmState::default());
    assert_eq!(state[&from].original_info().balance, U256::from(100));
    assert_eq!(state[&to].info.balance, U256::from(40));

    // Made after execution, the change shifts the present balance and adds accounts not loaded.
    let refunded = adjust(&mut db, &[(from, U256::from(10))], &[(to, U256::from(10))]).unwrap();
    record(&mut state, EvmState::default(), refunded);
    assert_eq!(state[&from].original_info().balance, U256::from(100));
    assert_eq!(state[&from].info.balance, U256::from(50));
    assert_eq!(state[&to].info.balance, U256::from(50));
}
