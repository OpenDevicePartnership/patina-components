#![doc = include_str!("../README.md")]
#![doc = concat!(
    "## License\n\n",
    "Copyright (c) Microsoft Corporation.\n\n",
    "SPDX-License-Identifier: Apache-2.0"
)]
#![cfg_attr(all(not(feature = "std"), not(test)), no_std)]
#![cfg_attr(coverage, feature(coverage_attribute))]
#![deny(missing_docs)]

pub mod component;
pub mod protocol;

mod save_state;
