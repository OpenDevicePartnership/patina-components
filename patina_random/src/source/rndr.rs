//! AArch64 RNDR-backed random-number source.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

// No meaningful coverage of the architecture-specific RNDR instruction.
#![cfg_attr(coverage, coverage(off))]

use core::arch::asm;

use patina::{
    component::service::random::{RandomAlgorithm, RandomError},
    read_sysreg,
};

use super::RngSourceU64;

/// Random-number source that uses the AArch64 `RNDR` instruction.
pub struct Rndr {
    // Forces creation to go through `new`, ensuring the CPU supports `RNDR`.
    _private: (),
}

impl Rndr {
    const RNDR_SHIFT: u32 = 60;
    const RNDR_MASK: u64 = 0xF;
    const RNDR_IMPLEMENTED: u64 = 1;

    /// Creates a new instance if the CPU implements `FEAT_RNG`.
    ///
    /// # Errors
    ///
    /// Returns [`RandomError::UnsupportedAlgorithm`] if the CPU does not implement `FEAT_RNG`.
    pub fn new() -> Result<Self, RandomError> {
        Self::is_supported().then_some(Self { _private: () }).ok_or(RandomError::UnsupportedAlgorithm)
    }

    fn is_supported() -> bool {
        let features = read_sysreg!(ID_AA64ISAR0_EL1);
        (features >> Self::RNDR_SHIFT) & Self::RNDR_MASK == Self::RNDR_IMPLEMENTED
    }

    fn rndr(&self) -> Option<u64> {
        let value: u64;
        let success: u64;

        // SAFETY: Construction verifies FEAT_RNG before executing RNDR.
        unsafe {
            asm!(
                "mrs {value}, S3_3_C2_C4_0", // RNDR, without requiring FEAT_RNG for the whole binary.
                "cset {success}, ne",
                value = out(reg) value,
                success = out(reg) success,
                options(nomem, nostack),
            );
        }

        (success != 0).then_some(value)
    }
}

impl RngSourceU64 for Rndr {
    fn algorithm(&self) -> RandomAlgorithm {
        RandomAlgorithm::UnknownAArch64Rndr
    }

    fn generate(&self) -> Result<u64, RandomError> {
        self.rndr().ok_or(RandomError::NotReady)
    }
}
