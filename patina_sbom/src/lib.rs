#![doc = include_str!("../README.md")]
#![doc = concat!(
    "## License\n\n",
    " Copyright (c) Microsoft Corporation.\n\n",
)]
#![no_std]
#![deny(missing_docs)]
#![cfg_attr(all(coverage, test), feature(coverage_attribute))]

extern crate alloc;

pub mod component;

mod hob;
