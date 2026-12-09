#![doc = include_str!("../README.md")]
#![cfg_attr(not(test), no_std)]
#![deny(missing_docs)]
#![cfg_attr(coverage, feature(coverage_attribute))]

extern crate alloc;

mod component;
mod protocol;
pub mod source;
mod test;

pub use component::RngProducer;
pub use component::RngProtocolPublisher;
