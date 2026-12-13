use super::*;

#[test]
fn a_conflict_free_job_pays_its_gas_as_used() {
    for surcharge in [
        Surcharge::default(),
        Surcharge::from_conflict_peers(0),
        Surcharge::from_conflict_peers(1),
    ] {
        assert_eq!(surcharge.gas(21_000), 21_000);
        assert_eq!(surcharge.extra(21_000), 0);
    }
}

#[test]
fn the_factor_is_the_root_of_the_peers_capped_at_the_root_of_the_threads() {
    // √2 = 1.414, rounded up per gas.
    assert_eq!(Surcharge::from_conflict_peers(2).gas(1_000), 1_414);
    assert_eq!(Surcharge::from_conflict_peers(2).gas(1), 2);
    assert_eq!(Surcharge::from_conflict_peers(4).gas(1_000), 2_000);
    assert_eq!(Surcharge::from_conflict_peers(9).extra(1_000), 2_000);
    assert_eq!(Surcharge::from_conflict_peers(THREADS).gas(1_000), 16_000);
    assert_eq!(
        Surcharge::from_conflict_peers(10 * THREADS),
        Surcharge::sequential()
    );
    assert_eq!(Surcharge::sequential().gas(1_000), 16_000);
}

#[test]
fn a_multiprocessor_run_costs_five_intrinsic_gases() {
    assert_eq!(Surcharge::multiprocessor_base_fee(), 105_000);
}

#[test]
fn set_sequential_costs_one_sequential_base_fee_and_a_moved_job_two() {
    assert_eq!(Surcharge::sequential_base_fee(), 16 * 21_000);
    assert_eq!(Surcharge::moved().gas(0), 2 * 16 * 21_000);
    assert_eq!(Surcharge::moved().gas(1_000), 16_000 + 2 * 16 * 21_000);
}
