//! On-system tests for real RNG sources and platform protocol publication.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

// This is all integration tests, no coverage expected.
#![cfg_attr(coverage, coverage(off))]

use alloc::{vec, vec::Vec};
use core::{mem, ptr};
use patina::{
    BinaryGuid,
    component::service::{
        Service,
        random::Random,
        uefi_services::protocol::{ProtocolServices, ProtocolServicesExt},
    },
    standard::efi::{self, protocols::rng},
};
use patina_test::{patina_test, u_assert, u_assert_eq, u_assert_ne};

#[patina_test]
fn test_rng_producer_all_sources_generate(random: Service<dyn Random>) -> patina_test::error::Result {
    let algorithms = random.supported_algorithms();
    u_assert!(!algorithms.is_empty(), "No RNG sources advertised");

    const TEST_ITERATIONS: usize = 10;
    const CHANGES_REQUIRED: usize = 8;

    for &algorithm in algorithms {
        log::info!("Testing RNG source {algorithm:?}");
        let rng = random.get_rng_with_algorithm(algorithm).map_err(|error| {
            log::error!("Failed to select RNG source {algorithm:?}: {error:?}");
            "Failed to select advertised RNG source"
        })?;

        let mut previous: Option<u64> = None;
        let mut changes = 0;
        let mut failures = 0;

        for _ in 0..TEST_ITERATIONS {
            match rng.generate::<u64>() {
                Ok(sample) => {
                    if previous.is_some_and(|previous| previous != sample) {
                        changes += 1;
                    }

                    previous = Some(sample);
                }
                Err(error) => {
                    log::error!("RNG source {algorithm:?} failed: {error:?}");
                    failures += 1;
                }
            }
        }

        u_assert!(failures == 0, "RNG source failed {failures}/{TEST_ITERATIONS} attempts for {algorithm:?}");
        u_assert!(
            changes >= CHANGES_REQUIRED,
            "RNG source did not produce enough distinct samples. Changes observed: {changes}/{TEST_ITERATIONS}"
        );

        log::info!("Validated RNG source {algorithm:?}. Changes observed: {changes}/{TEST_ITERATIONS}");
    }

    Ok(())
}

fn published_rng_protocol(
    random: Service<dyn Random>,
    protocols: Service<dyn ProtocolServices>,
) -> Result<*mut rng::Protocol, &'static str> {
    let wrapper = crate::protocol::RngProtocol::new(random);
    // SAFETY: RngProtocol is repr(C), with the canonical RNG protocol as its first field.
    let expected = unsafe { &*ptr::from_ref(&wrapper).cast::<rng::Protocol>() };
    let handles = protocols.locate_handles_for::<rng::Protocol>().map_err(|_| "Failed to enumerate RNG protocols")?;
    for handle in handles {
        let interface = protocols
            .interface_on_handle(handle, BinaryGuid(rng::PROTOCOL_GUID))
            .map_err(|_| "Failed to retrieve an RNG protocol interface")?
            .as_raw()
            .cast::<rng::Protocol>();
        // SAFETY: The protocol service returned a live interface for the canonical RNG protocol GUID.
        let matches = unsafe {
            ptr::fn_addr_eq((*interface).get_info, expected.get_info)
                && ptr::fn_addr_eq((*interface).get_rng, expected.get_rng)
        };
        if matches {
            return Ok(interface);
        }
    }
    Err("Patina RNG protocol publisher did not install an interface")
}

#[patina_test]
fn test_rng_protocol_publisher_reports_algorithms(
    random: Service<dyn Random>,
    protocols: Service<dyn ProtocolServices>,
) -> patina_test::error::Result {
    let this = published_rng_protocol(random, protocols)?;
    // SAFETY: The helper located the live Patina RNG interface, which is not uninstalled during this test.
    let protocol = unsafe { &*this };
    let expected: Vec<_> = random.supported_algorithms().iter().map(|algorithm| algorithm.guid().0).collect();
    u_assert!(!expected.is_empty(), "No RNG sources advertised");
    let mut size = 0;
    // SAFETY: this is live, size is writable, and a null list is valid for a zero-sized query.
    let status = unsafe { (protocol.get_info)(this, &mut size, ptr::null_mut()) };
    u_assert_eq!(status, efi::Status::BUFFER_TOO_SMALL, "RNG protocol must report the required buffer size");
    u_assert_eq!(size, mem::size_of_val(expected.as_slice()), "RNG protocol reported an incorrect buffer size");

    let mut reported = vec![efi::Guid::from_fields(0, 0, 0, 0, 0, &[0; 6]); expected.len()];
    // SAFETY: The GUID list has the reported writable size.
    let status = unsafe { (protocol.get_info)(this, &mut size, reported.as_mut_ptr()) };
    u_assert_eq!(status, efi::Status::SUCCESS, "RNG protocol failed to enumerate algorithms");
    u_assert_eq!(size, mem::size_of_val(expected.as_slice()), "RNG protocol must return the actual list size");
    u_assert_eq!(reported, expected, "Protocol and service algorithms differ");
    Ok(())
}

#[patina_test]
fn test_rng_protocol_publisher_generates_bytes(
    random: Service<dyn Random>,
    protocols: Service<dyn ProtocolServices>,
) -> patina_test::error::Result {
    let this = published_rng_protocol(random, protocols)?;
    // SAFETY: The helper located the live Patina RNG interface, which is not uninstalled during this test.
    let protocol = unsafe { &*this };
    let mut algorithms: Vec<_> = random.supported_algorithms().iter().map(|algorithm| algorithm.guid().0).collect();
    u_assert!(!algorithms.is_empty(), "No RNG sources advertised");
    for requested in core::iter::once(ptr::null_mut()).chain(algorithms.iter_mut().map(ptr::from_mut)) {
        let mut output = [0x5a; 31];
        // SAFETY: this is live, requested is null or a readable GUID, and the output has 31 writable bytes.
        let status = unsafe { (protocol.get_rng)(this, requested, output.len(), output.as_mut_ptr()) };
        u_assert_eq!(status, efi::Status::SUCCESS, "RNG protocol failed to generate bytes");
        u_assert_ne!(output, [0x5a; 31], "RNG protocol did not write random bytes");
    }
    Ok(())
}
