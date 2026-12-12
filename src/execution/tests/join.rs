use super::*;
use crate::execution::StateDb;
use alloy_evm::revm::state::AccountInfo;

fn trigger(index: u8, gas_price: u128) -> Trigger {
    Trigger {
        sender: Address::with_last_byte(index),
        gas_price,
        prepaid_gas: 1_000,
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
    let triggers = [trigger(1, 10), trigger(2, 30)];
    // They prepaid 1_000 * (10 + 30) = 40_000: 2_000 gas at 20, 1_000 gas at 40.
    assert_eq!(pool(&triggers, 20), 2_000);
    assert_eq!(pool(&triggers, 40), 1_000);
    assert_eq!(pool(&triggers, 0), 2_000);
    assert_eq!(pool(&[], 10), 0);
}

#[test]
fn the_unused_gas_goes_back_to_everyone_in_proportion_to_the_prices() {
    let join = Address::with_last_byte(9);
    let triggers = [trigger(1, 10), trigger(2, 30), trigger(3, 20)];
    let pool = pool(&triggers, 20);
    assert_eq!(pool, 3_000);
    // Its own 2_000 gas and the pool's 3_000 burn together: 1_400 used, 3_600 unused at 20.
    let (back, credits) = settle(&triggers, join, 20, 2_000, pool, 1_400);
    assert_eq!(back, U256::from(3_600 * 20));
    // The leftover, 72_000, goes back in proportion to the prices: 10:30:20:20.
    assert_eq!(
        credits,
        vec![
            (triggers[0].sender, U256::from(9_000)),
            (triggers[1].sender, U256::from(27_000)),
            (triggers[2].sender, U256::from(18_000)),
            (join, U256::from(18_000)),
        ]
    );
    // Nothing is created or lost: prepayments plus what comes back equal the pool plus the credits.
    let prepaid = U256::from(1_000 * (10 + 30 + 20));
    assert_eq!(prepaid + back, U256::from(pool * 20) + total(&credits));
}

#[test]
fn prepayment_the_pool_did_not_carry_goes_back_too() {
    let join = Address::with_last_byte(9);
    let triggers = [trigger(1, 30), trigger(2, 30)];
    // 60_000 prepaid buys 3_000 gas at 20, but the pool carries only the 2_000 prepaid gas.
    let pool = pool(&triggers, 20);
    assert_eq!(pool, 2_000);
    // All gas used: only the 20_000 not carried goes back, 30:30:20.
    let (back, credits) = settle(&triggers, join, 20, 1_000, pool, 3_000);
    assert!(back.is_zero());
    assert_eq!(
        credits,
        vec![
            (triggers[0].sender, U256::from(7_500)),
            (triggers[1].sender, U256::from(7_500)),
            (join, U256::from(5_000)),
        ]
    );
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

#[test]
fn a_trigger_key_is_one_word_that_round_trips() {
    let key = SenderNonce {
        sender: Address::repeat_byte(0x11),
        nonce: 7,
    };
    let bytes = key.encode();
    assert_eq!(bytes.len(), 32);
    assert_eq!(SenderNonce::decode(&bytes), Ok(key));
    // The leading 4 bytes must be zero.
    let mut padded = bytes;
    padded[0] = 1;
    assert_eq!(SenderNonce::decode(&padded), Err(codec::Error::Invalid));
}
