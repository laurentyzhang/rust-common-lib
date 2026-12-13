//! Gas surcharges, every rule in one place. A job's final gas used is its gas used times its
//! surcharge factor, plus any base fee. The factor is the square root of its callee's conflict
//! peers, capped at the square root of the network's threads; a conflict-free job pays 1x. A
//! `setSequential` call costs one sequential base fee, its function's calls run at the largest
//! factor, and the sender's later jobs moved behind such a call pay the largest factor and two
//! sequential base fees. A Multiprocessor `run` call pays its own base fee on top of its jobs' gas.

/// Total threads the network can run; the largest factor is its square root. Rises as the
/// network grows.
pub const THREADS: u64 = 256;
/// Gas of one base-fee unit: a transaction's intrinsic gas.
const BASE_GAS: u64 = 21_000;
/// The factor's unit: thousandths.
const ONE: u64 = 1_000;

/// What a job pays for the parallelism it costs: its final gas used is its gas used × `factor`
/// ÷ 1,000, rounded up, plus `base`. A conflict-free job pays 1×; a sequential one pays the
/// largest factor, and a job moved behind it also pays two sequential base fees.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Surcharge {
    factor: u64, // Thousandths: 1,000 is 1x.
    base: u64,   // Gas added once: sequential base fees.
}

/// No surcharge: 1x, no base fee.
impl Default for Surcharge {
    /// Returns the conflict-free surcharge.
    fn default() -> Self {
        Self {
            factor: ONE,
            base: 0,
        }
    }
}

/// The surcharge of each kind of job, and the final gas it gives.
impl Surcharge {
    /// A job whose callee has `peers` conflict peers: factor √min(peers, THREADS), at least 1.
    pub fn from_conflict_peers(peers: u64) -> Self {
        Self {
            factor: (peers.min(THREADS) * ONE * ONE).isqrt().max(ONE),
            base: 0,
        }
    }

    /// A call to a `setSequential` function: the largest factor.
    pub fn sequential() -> Self {
        Self::from_conflict_peers(THREADS)
    }

    /// A job moved behind its sender's sequential call: the largest factor and two sequential base
    /// fees.
    pub fn moved() -> Self {
        Self {
            base: 2 * Self::sequential_base_fee(),
            ..Self::sequential()
        }
    }

    /// Returns the sequential base fee in gas, √THREADS x 21,000: what a `setSequential` call costs.
    pub fn sequential_base_fee() -> u64 {
        Self::sequential().factor * BASE_GAS / ONE
    }

    /// Returns the Multiprocessor base fee in gas, 5 x 21,000: what each `run` call costs on top of
    /// its jobs' gas.
    pub fn multiprocessor_base_fee() -> u64 {
        5 * BASE_GAS
    }

    /// Returns the final gas used for `gas`: gas x factor, rounded up, plus the base fee.
    pub fn gas(&self, gas: u64) -> u64 {
        let scaled = (u128::from(gas) * u128::from(self.factor)).div_ceil(u128::from(ONE));
        u64::try_from(scaled)
            .unwrap_or(u64::MAX)
            .saturating_add(self.base)
    }

    /// Returns the gas the surcharge adds to `gas`.
    pub fn extra(&self, gas: u64) -> u64 {
        self.gas(gas) - gas
    }
}

#[cfg(test)]
#[path = "tests/surcharge.rs"]
mod tests;
