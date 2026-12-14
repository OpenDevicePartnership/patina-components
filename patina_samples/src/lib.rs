#![doc = include_str!("../README.md")]
#![doc = concat!(
    "## License\n\n",
    "Copyright (c) Microsoft Corporation.\n\n",
    "SPDX-License-Identifier: Apache-2.0"
)]
#![cfg_attr(not(feature = "std"), no_std)]
#![deny(missing_docs)]
#![cfg_attr(coverage, feature(coverage_attribute))]
#![cfg_attr(coverage, coverage(off))] // Disable all coverage instrumentation for sample code

extern crate alloc;

pub mod component;
