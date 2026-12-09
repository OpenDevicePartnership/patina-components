//! Implementation for adapting simple RNG traits to `RngAlgorithmImpl`.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use super::RngSourceU64;
use core::mem::MaybeUninit;
use patina::component::service::random::{RandomAlgorithm, RandomError, RngAlgorithmImpl};

/// Simple adaptor to safely convert a simple `RngSourceU64` into `RngAlgorithmImpl`.
pub(crate) struct RngSourceAdapter<T>(T);

impl<T> RngSourceAdapter<T> {
    pub(crate) fn new(source: T) -> Self {
        Self(source)
    }
}

// SAFETY: The adapter initializes every chunk before returning success. A source error
// returns before the remaining uninitialized bytes can be exposed as initialized.
unsafe impl<T: RngSourceU64> RngAlgorithmImpl for RngSourceAdapter<T> {
    fn algorithm(&self) -> RandomAlgorithm {
        self.0.algorithm()
    }

    fn fill_bytes(&self, output: &mut [MaybeUninit<u8>]) -> Result<(), RandomError> {
        for chunk in output.chunks_mut(8) {
            let bytes = self.0.generate()?.to_ne_bytes();
            chunk.write_copy_of_slice(&bytes[..chunk.len()]);
        }
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use crate::source::MockRngSourceU64;

    #[test]
    fn test_random_sources_fill_uninitialized_buffers() {
        let word: u64 = 0x0123_4567_89ab_cdef;
        for length in [0usize, 1, 7, 8, 9, 16, 17, 31] {
            let expected: Vec<_> = word.to_ne_bytes().into_iter().cycle().take(length).collect();
            let mut output = vec![MaybeUninit::new(0x5a); length + 2];
            let mut uninitialized = vec![MaybeUninit::uninit(); length];
            let mut source = MockRngSourceU64::new();
            source.expect_algorithm().once().return_const(RandomAlgorithm::Sp80090Ctr256);
            source.expect_generate().times(2 * length.div_ceil(8)).return_const(Ok(word));
            let rng = RngSourceAdapter(source);
            assert_eq!(rng.algorithm(), RandomAlgorithm::Sp80090Ctr256);
            rng.fill_bytes(&mut output[1..length + 1]).unwrap();
            rng.fill_bytes(&mut uninitialized).unwrap();
            // SAFETY: Both successful fills initialized their complete output slices.
            assert_eq!(unsafe { output[1..length + 1].assume_init_ref() }, expected.as_slice());
            // SAFETY: The successful fill initialized the complete output slice.
            assert_eq!(unsafe { uninitialized.assume_init_ref() }, expected.as_slice());

            // SAFETY: The untouched guard bytes were initialized when the buffer was created.
            assert_eq!(unsafe { output[0].assume_init() }, 0x5a);
            // SAFETY: The untouched guard bytes were initialized when the buffer was created.
            assert_eq!(unsafe { output[length + 1].assume_init() }, 0x5a);
        }
    }

    #[test]
    fn test_random_sources_preserve_partial_output_on_failure() {
        let word: u64 = 0x0123_4567_89ab_cdef;
        let mut source = MockRngSourceU64::new();
        let mut words = [Ok(word), Err(RandomError::NotReady), Ok(word), Err(RandomError::NotReady)].into_iter();
        source.expect_generate().times(4).returning(move || words.next().unwrap());
        let rng = RngSourceAdapter(source);
        let mut initialized = [MaybeUninit::new(0x5a); 9];
        assert_eq!(rng.fill_bytes(&mut initialized), Err(RandomError::NotReady));
        // SAFETY: The entire buffer was initialized on entry and the adapter only writes initialized bytes.
        assert_eq!(unsafe { initialized.assume_init_ref() }, [&word.to_ne_bytes()[..], &[0x5a]].concat());

        let mut uninitialized = [MaybeUninit::uninit(); 9];
        assert_eq!(rng.fill_bytes(&mut uninitialized), Err(RandomError::NotReady));
        // SAFETY: The first successful word initialized these eight bytes before the subsequent error.
        assert_eq!(unsafe { uninitialized[..8].assume_init_ref() }, &word.to_ne_bytes());
    }
}
