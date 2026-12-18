//! Performance time & counter based pseudo-random number generator source.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use core::{
    hash::{Hash, Hasher},
    sync::atomic::AtomicU64,
};

use patina::{
    arch::get_timer_value,
    component::service::random::{RandomAlgorithm, RandomError},
    hash::Xorshift64starHasher,
};

use super::RngSourceU64;

/// Timer-based insecure pseudo-random number generator.
///
/// Uses the [`get_timer_value`] function to obtain the current timer as the insecure source of entropy.
/// This implementation uses an internal counter to ensure that consecutive calls produce distinct values
/// even if the timer hasn't advanced. Values are hashed using [`Xorshift64starHasher`], which will additionally
/// use the compile time as an initial source of entropy.
#[derive(Default)]
pub struct TimerRng {
    counter: AtomicU64,
}

impl TimerRng {
    /// Creates a new instance of [`TimerRng`].
    pub const fn new() -> Self {
        Self { counter: AtomicU64::new(0) }
    }

    fn next(&self) -> u64 {
        let tick = get_timer_value();
        let count = self.counter.fetch_add(1, core::sync::atomic::Ordering::Relaxed);

        let mut hasher = Xorshift64starHasher::default();
        count.hash(&mut hasher);
        tick.hash(&mut hasher);
        hasher.finish()
    }
}

impl RngSourceU64 for TimerRng {
    fn algorithm(&self) -> RandomAlgorithm {
        RandomAlgorithm::InsecurePseudoRandom
    }

    fn generate(&self) -> Result<u64, RandomError> {
        Ok(self.next())
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn test_timer_rng_source_generates_distinct_values() {
        const ITERATIONS: usize = 10;
        let mut values = vec![0u64; ITERATIONS];

        let rng = TimerRng::new();
        assert!(rng.algorithm() == RandomAlgorithm::InsecurePseudoRandom);
        for value in &mut values {
            *value = rng.generate().unwrap();
        }

        values.sort_unstable();
        values.dedup();
        assert!(values.len() == ITERATIONS);
    }
}
