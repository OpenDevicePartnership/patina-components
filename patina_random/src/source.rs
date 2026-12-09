//! Random-number source interface and built-in implementations.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use patina::component::service::random::{RandomAlgorithm, RandomError};

pub(crate) mod adaptor;
#[cfg(target_arch = "x86_64")]
pub mod rdrand;
#[cfg(target_arch = "aarch64")]
pub mod rndr;
pub mod timer;

/// A random-number source that produces 64-bit words.
///
/// Register implementations with [`RngProducer::with_u64_source`](crate::RngProducer::with_u64_source).
#[cfg_attr(test, mockall::automock)]
pub trait RngSourceU64: Send + Sync {
    /// Returns the algorithm provided by this source.
    fn algorithm(&self) -> RandomAlgorithm;

    /// Generates a random 64-bit word.
    ///
    /// # Errors
    ///
    /// Returns [`RandomError::NotReady`] if the source cannot currently produce a word.
    fn generate(&self) -> Result<u64, RandomError>;
}
