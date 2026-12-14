#![doc = include_str!("../README.md")]
#![doc = concat!(
    "## License\n\n",
    "Copyright (c) Microsoft Corporation.\n\n",
    "SPDX-License-Identifier: Apache-2.0"
)]
#![cfg_attr(all(not(feature = "std"), not(test), not(feature = "mockall")), no_std)]
#![deny(missing_docs)]
#![cfg_attr(coverage, feature(coverage_attribute))]

// SMBIOS tables require little-endian byte order. The SmbiosRecord derive macro
// uses zerocopy::IntoBytes::as_bytes() which returns native byte order.
#[cfg(not(target_endian = "little"))]
compile_error!("patina_smbios requires a little-endian target");

// Allow the derive macro to reference this crate using `::patina_smbios::`
extern crate self as patina_smbios;

pub mod component;
pub mod error;
pub mod service;
pub mod smbios_platform;
pub mod smbios_record;
pub mod smbios_types;

mod manager;

#[doc(hidden)]
pub use zerocopy;
