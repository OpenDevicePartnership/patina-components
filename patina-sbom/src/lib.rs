#![doc = include_str!("../README.md")]
#![doc = concat!(
    "## License\n\n",
    " Copyright (c) Microsoft Corporation.\n\n",
)]
#![no_std]
#![deny(missing_docs)]

extern crate alloc;

pub mod component;

mod hob;
