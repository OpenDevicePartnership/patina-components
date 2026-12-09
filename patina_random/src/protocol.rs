//! UEFI RNG protocol adapter.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use core::{
    mem::{self, MaybeUninit},
    ptr, slice,
};

use patina::{
    BinaryGuid,
    component::service::{Service, random::Random},
    protocol::ProtocolInterface,
    standard::efi::{self, protocols::rng},
};

#[repr(C)]
pub(crate) struct RngProtocol {
    protocol: rng::Protocol,
    random: Service<dyn Random>,
}

impl RngProtocol {
    pub(crate) fn new(random: Service<dyn Random>) -> Self {
        Self { protocol: rng::Protocol { get_info, get_rng }, random }
    }
}

// SAFETY: `RngProtocol` is `repr(C)` and its first field is the canonical r-efi RNG protocol interface.
unsafe impl ProtocolInterface for RngProtocol {
    const PROTOCOL_GUID: BinaryGuid = BinaryGuid(rng::PROTOCOL_GUID);
}

unsafe fn get_service(this: *mut rng::Protocol) -> Option<Service<dyn Random>> {
    if this.is_null() {
        None
    } else {
        // SAFETY: `RngProtocol` is `repr(C)` with `protocol` at offset zero, and the installer passes that field.
        Some(unsafe { &*this.cast::<RngProtocol>() }.random)
    }
}

unsafe extern "efiapi" fn get_info(
    this: *mut rng::Protocol,
    algorithm_list_size: *mut usize,
    algorithm_list: *mut rng::Algorithm,
) -> efi::Status {
    if algorithm_list_size.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    // SAFETY: UEFI supplies `this` as the installed first-field protocol pointer.
    let Some(rng) = (unsafe { get_service(this) }) else {
        return efi::Status::INVALID_PARAMETER;
    };

    let algorithms = rng.supported_algorithms();
    let Some(required_size) = algorithms.len().checked_mul(mem::size_of::<rng::Algorithm>()) else {
        return efi::Status::DEVICE_ERROR;
    };

    if required_size == 0 {
        return efi::Status::UNSUPPORTED;
    }

    // SAFETY: UEFI requires `algorithm_list_size` to point to a writable `usize`.
    let provided_size = unsafe { *algorithm_list_size };
    if provided_size < required_size {
        // SAFETY: The pointer validity requirement is established above.
        unsafe { *algorithm_list_size = required_size };
        return efi::Status::BUFFER_TOO_SMALL;
    }

    if algorithm_list.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    for (index, algorithm) in algorithms.iter().copied().enumerate() {
        // SAFETY: The caller reports a buffer of at least `required_size`, which covers every indexed GUID.
        unsafe { algorithm_list.add(index).write(algorithm.guid().0) };
    }

    // SAFETY: The pointer validity requirement is established above.
    unsafe { *algorithm_list_size = required_size };
    efi::Status::SUCCESS
}

unsafe extern "efiapi" fn get_rng(
    this: *mut rng::Protocol,
    algorithm: *mut rng::Algorithm,
    output_size: usize,
    output: *mut u8,
) -> efi::Status {
    if output_size == 0 || output.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    // SAFETY: UEFI supplies `this` as the installed first-field protocol pointer.
    let Some(rng) = (unsafe { get_service(this) }) else {
        return efi::Status::INVALID_PARAMETER;
    };

    let generator = if algorithm.is_null() {
        rng.get_rng()
    } else {
        // SAFETY: A non-null algorithm pointer supplied by UEFI points to a readable GUID.
        let guid = unsafe { ptr::read_unaligned(algorithm) };
        let Some(algorithm) = rng.supported_algorithms().iter().find(|algorithm| algorithm.guid().0 == guid) else {
            return efi::Status::UNSUPPORTED;
        };
        rng.get_rng_with_algorithm(*algorithm)
    };
    let generator = match generator {
        Ok(generator) => generator,
        Err(error) => return error.into(),
    };

    // SAFETY: UEFI supplies `output_size` writable bytes, which need not be initialized.
    // MaybeUninit<u8> has byte alignment and does not require reading the buffer.
    let output = unsafe { slice::from_raw_parts_mut(output.cast::<MaybeUninit<u8>>(), output_size) };
    match generator.generate_bytes(output) {
        Ok(_) => efi::Status::SUCCESS,
        Err(error) => error.into(),
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use alloc::{boxed::Box, sync::Arc};
    use patina::component::service::random::{
        MockRandom, MockRngAlgorithmImpl, RandomAlgorithm, RandomError, RandomNumberGenerator,
    };

    #[test]
    fn test_random_protocol_reports_advertised_algorithm_guids() {
        let algorithms = [
            RandomAlgorithm::Sp80090Hash256,
            RandomAlgorithm::Sp80090Hmac256,
            RandomAlgorithm::Sp80090Ctr256,
            RandomAlgorithm::UnknownAArch64Rndr,
            RandomAlgorithm::from_guid(BinaryGuid::from_string("12345678-9abc-4def-8012-3456789abcde"))
                .expect("custom algorithms are supported"),
            RandomAlgorithm::InsecurePseudoRandom,
        ];
        let mut random = MockRandom::new();
        random.expect_supported_algorithms().times(2).return_const(algorithms.to_vec());
        let mut wrapper = RngProtocol::new(Service::mock(Box::new(random)));
        let mut size = 0;

        // SAFETY: The protocol and size pointers refer to live, writable values.
        let status = unsafe {
            (wrapper.protocol.get_info)(ptr::from_mut(&mut wrapper.protocol), ptr::from_mut(&mut size), ptr::null_mut())
        };
        assert_eq!(status, efi::Status::BUFFER_TOO_SMALL);
        assert_eq!(size, mem::size_of_val(&algorithms.map(|algorithm| algorithm.guid().0)));

        let guard = efi::Guid::from_fields(0, 0, 0, 0, 0, &[0; 6]);
        let mut guids = [guard; 7];
        size = mem::size_of_val(&guids);
        // SAFETY: All pointers are live and the GUID buffer has the reported writable size.
        let status = unsafe {
            (wrapper.protocol.get_info)(
                ptr::from_mut(&mut wrapper.protocol),
                ptr::from_mut(&mut size),
                guids.as_mut_ptr(),
            )
        };
        assert_eq!(status, efi::Status::SUCCESS);
        assert_eq!(size, mem::size_of_val(&algorithms.map(|algorithm| algorithm.guid().0)));
        assert_eq!(&guids[..algorithms.len()], &algorithms.map(|algorithm| algorithm.guid().0));
        assert_eq!(guids[algorithms.len()], guard);
    }

    #[test]
    fn test_random_protocol_rejects_invalid_info_arguments() {
        let mut random = MockRandom::new();
        random.expect_supported_algorithms().once().return_const(vec![RandomAlgorithm::Sp80090Ctr256]);
        let mut wrapper = RngProtocol::new(Service::mock(Box::new(random)));
        let this = ptr::from_mut(&mut wrapper.protocol);
        let mut size = mem::size_of::<rng::Algorithm>();
        for (interface, size_ptr) in
            [(this, ptr::null_mut()), (ptr::null_mut(), ptr::from_mut(&mut size)), (this, ptr::from_mut(&mut size))]
        {
            // SAFETY: The implementation rejects these null arguments before dereferencing them.
            let status = unsafe { (wrapper.protocol.get_info)(interface, size_ptr, ptr::null_mut()) };
            assert_eq!(status, efi::Status::INVALID_PARAMETER);
        }
    }

    #[test]
    fn test_random_protocol_uses_handles_for_default_and_custom_algorithms() {
        let algorithm = RandomAlgorithm::from_guid(BinaryGuid::from_string("12345678-9abc-4def-8012-3456789abcde"))
            .expect("custom algorithms are supported");
        let mut backend = MockRngAlgorithmImpl::new();
        backend.expect_fill_bytes().times(2).returning(|output| {
            output.copy_from_slice(&[0xa5; 31]);
            Ok(())
        });
        let generator = RandomNumberGenerator::new(Arc::new(backend));
        let mut random = MockRandom::new();
        random.expect_get_rng().once().return_const(Ok(generator.clone()));
        random.expect_supported_algorithms().once().return_const(vec![algorithm]);
        random
            .expect_get_rng_with_algorithm()
            .with(mockall::predicate::eq(algorithm))
            .once()
            .return_const(Ok(generator));
        let mut wrapper = RngProtocol::new(Service::mock(Box::new(random)));
        let mut guid = algorithm.guid().0;

        for requested in [ptr::null_mut(), ptr::from_mut(&mut guid)] {
            let mut output = [0x5a; 33];
            // SAFETY: All pointers refer to live values and the middle 31 bytes are writable.
            let status = unsafe {
                (wrapper.protocol.get_rng)(
                    ptr::from_mut(&mut wrapper.protocol),
                    requested,
                    31,
                    output[1..32].as_mut_ptr(),
                )
            };
            assert_eq!(status, efi::Status::SUCCESS);
            assert_eq!(&output[1..32], &[0xa5; 31]);
            assert_eq!(output[0], 0x5a);
            assert_eq!(output[32], 0x5a);
        }
    }

    #[test]
    fn test_random_protocol_rejects_invalid_rng_arguments() {
        let mut wrapper = RngProtocol::new(Service::mock(Box::new(MockRandom::new())));
        let this = ptr::from_mut(&mut wrapper.protocol);
        let mut output = [0x5a; 31];
        for (interface, length, buffer) in [
            (ptr::null_mut(), output.len(), output.as_mut_ptr()),
            (this, 0, output.as_mut_ptr()),
            (this, output.len(), ptr::null_mut()),
        ] {
            // SAFETY: The implementation rejects these null or zero-length arguments before accessing them.
            let status = unsafe { (wrapper.protocol.get_rng)(interface, ptr::null_mut(), length, buffer) };
            assert_eq!(status, efi::Status::INVALID_PARAMETER);
            assert_eq!(output, [0x5a; 31]);
        }
    }

    #[test]
    fn test_random_protocol_handles_unavailable_generators() {
        for error in [RandomError::NotReady, RandomError::UnsupportedAlgorithm] {
            let supported = RandomAlgorithm::Sp80090Ctr256;
            let mut random = MockRandom::new();
            random.expect_supported_algorithms().times(2).return_const(vec![supported]);
            random.expect_get_rng().once().return_const(Err(error));
            random
                .expect_get_rng_with_algorithm()
                .with(mockall::predicate::eq(supported))
                .once()
                .return_const(Err(error));
            let mut wrapper = RngProtocol::new(Service::mock(Box::new(random)));
            let mut supported_guid = supported.guid().0;
            let mut unknown_guid = rng::ALGORITHM_RAW;

            for (requested, expected) in [
                (ptr::null_mut(), efi::Status::from(error)),
                (ptr::from_mut(&mut supported_guid), efi::Status::from(error)),
                (ptr::from_mut(&mut unknown_guid), efi::Status::UNSUPPORTED),
            ] {
                let mut output = [0x5au8; 31];
                // SAFETY: All pointers refer to live values, with the supplied writable output size.
                let status = unsafe {
                    (wrapper.protocol.get_rng)(
                        ptr::from_mut(&mut wrapper.protocol),
                        requested,
                        output.len(),
                        output.as_mut_ptr().cast(),
                    )
                };
                assert_eq!(status, expected);
                assert_eq!(output, [0x5a; 31]);
            }
        }
    }

    #[test]
    fn test_random_protocol_propagates_generation_errors() {
        for error in [RandomError::NotReady, RandomError::UnsupportedAlgorithm] {
            let mut backend = MockRngAlgorithmImpl::new();
            backend.expect_fill_bytes().once().returning(move |output| {
                output[0] = 0xa5;
                Err(error)
            });
            let generator = RandomNumberGenerator::new(Arc::new(backend));
            let mut random = MockRandom::new();
            random.expect_get_rng().once().return_const(Ok(generator));
            let mut wrapper = RngProtocol::new(Service::mock(Box::new(random)));
            let mut output = [MaybeUninit::<u8>::uninit(); 7];

            // SAFETY: All pointers refer to live values, with the supplied writable output size.
            let status = unsafe {
                (wrapper.protocol.get_rng)(
                    ptr::from_mut(&mut wrapper.protocol),
                    ptr::null_mut(),
                    output.len(),
                    output.as_mut_ptr().cast(),
                )
            };
            assert_eq!(status, efi::Status::from(error));
        }
    }
}
