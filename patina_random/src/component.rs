//! Random-number generator components.
//!
//! [`RngProducer`] produces the [`Random`] service.
//! [`RngProtocolPublisher`] consumes the [`Random`] service and produces the `EFI_RNG_PROTOCOL` UEFI protocol.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use crate::{source::RngSourceU64, source::adaptor::RngSourceAdapter};
use alloc::{boxed::Box, sync::Arc, vec::Vec};

use patina::{
    component::{
        Storage, component,
        service::{
            IntoService, Service,
            random::{Random, RandomAlgorithm, RandomError, RandomNumberGenerator, RngAlgorithmImpl},
            uefi_services::protocol::{ProtocolServices, ProtocolServicesExt},
        },
    },
    error::EfiError,
};

use crate::{protocol::RngProtocol, source};

/// Aggregates RNG sources and implements the Patina [`Random`] service.
///
/// # Configuration
///
/// - [`Self::new_default`] (also used by [`Default`]) registers the available CPU-backed source
///   (`RDRAND` on x64 or `RNDR` on AArch64), followed by an insecure timer-based source.
///   If the CPU source is unavailable, the timer becomes the default.
/// - [`Self::new_empty`] starts without sources. Use [`Self::with_u64_source`] to register
///   implementations of [`RngSourceU64`], or [`Self::with_raw_source`] for byte-filling
///   implementations of [`RngAlgorithmImpl`].
///
/// Sources are registered in builder-call order and must advertise distinct algorithms. The first
/// source will be returned by [`Random::get_rng`]. If any secure source is available, register a
/// secure source first so it is the default. An insecure source can only be the default when no
/// secure source is configured.
///
/// # Examples
///
/// ```no_run
/// use patina_random::{RngProducer, source};
///
/// // Prefer the CPU source, with an insecure timer available if the CPU source is absent.
/// let default = RngProducer::new_default();
///
/// // Only x64 RDRAND support.
/// #[cfg(target_arch = "x86_64")]
/// let mut cpu_only = RngProducer::new_empty().with_u64_source(source::rdrand::RdRand::new().unwrap());
/// ```
#[derive(IntoService)]
#[service(dyn Random)]
pub struct RngProducer {
    algorithms: Vec<RandomAlgorithm>,
    sources: Vec<Arc<dyn RngAlgorithmImpl>>,
}

impl Default for RngProducer {
    fn default() -> Self {
        Self::new_default()
    }
}

#[component]
impl RngProducer {
    /// Creates an RNG component with no sources.
    ///
    /// `new_default` can be used to create a RNG component with the default sources.
    pub const fn new_empty() -> Self {
        Self { algorithms: Vec::new(), sources: Vec::new() }
    }

    /// Creates an RNG component with CPU-backed sources first and an insecure timer fallback.
    ///
    /// The priority of the default sources cannot be changed. To create an RNG with a different source order or
    /// selection, use [`Self::new_empty`] and append sources manually, placing a secure source first if one is available.
    pub fn new_default() -> Self {
        let mut producer = Self::new_empty();

        #[cfg(target_arch = "x86_64")]
        if let Some(rdrand) = source::rdrand::RdRand::new() {
            producer.add_source(RngSourceAdapter::new(rdrand));
        }

        #[cfg(target_arch = "aarch64")]
        if let Some(rndr) = source::rndr::Rndr::new() {
            producer.add_source(RngSourceAdapter::new(rndr));
        }

        if producer.sources.is_empty() {
            log::warn!("No CPU-backed RNG source found. Only the insecure timer-based RNG is available.");
        }

        producer.add_source(RngSourceAdapter::new(source::timer::TimerRng::new()));
        producer
    }

    /// Appends a 64-bit random-number source in generator selection order.
    ///
    /// The first registered source supplies the default generator.
    /// Register a secure source first whenever one is available.
    /// Sources provided by this crate can be found in the [`source`] module.
    pub fn with_u64_source<T: RngSourceU64 + 'static>(mut self, source: T) -> Self {
        self.add_source(RngSourceAdapter::new(source));
        self
    }

    /// Appends an RNG source implementing [`RngAlgorithmImpl`].
    ///
    /// The first registered source supplies the default generator.
    /// Register a secure source first whenever one is available.
    ///
    /// For sources that produce 64-bit words rather than arbitrary-length byte buffers,
    /// implement [`RngSourceU64`] and use [`Self::with_u64_source`] instead.
    pub fn with_raw_source<T: RngAlgorithmImpl + 'static>(mut self, source: T) -> Self {
        self.add_source(source);
        self
    }

    fn add_source<T: RngAlgorithmImpl + 'static>(&mut self, source: T) {
        let algo = source.algorithm();
        debug_assert!(!self.algorithms.contains(&algo), "Duplicate RNG algorithm added");
        let boxed: Arc<dyn RngAlgorithmImpl> = Arc::new(source);
        self.algorithms.push(algo);
        self.sources.push(boxed);
    }

    fn entry_point(self, storage: &mut Storage) -> patina::error::Result<()> {
        if self.sources.is_empty() {
            log::error!("No RNG sources available!");
            return Err(EfiError::NotFound);
        }

        // Sanity check the algorithm lists are consistent
        if self.algorithms.len() != self.sources.len() {
            log::error!("Algorithm and source lists are inconsistent!");
            debug_assert!(false);
            return Err(EfiError::DeviceError);
        }

        for (algo, source) in self.algorithms.iter().zip(self.sources.iter()) {
            if source.algorithm() != *algo {
                log::error!("Algorithm and source mismatch!");
                debug_assert!(false);
                return Err(EfiError::DeviceError);
            }
        }

        // Ensure that if a secure algorithm is available, that the default algorithm is not insecure.
        if self.algorithms.iter().any(|algo| !algo.is_insecure()) && self.algorithms[0].is_insecure() {
            log::error!("An insecure algorithm used as default when secure algorithm is available!");
            debug_assert!(false);
            return Err(EfiError::DeviceError);
        }

        log::info!("RNG sources available: {:?}", self.algorithms);

        storage.add_service(self);
        Ok(())
    }
}

impl Random for RngProducer {
    fn supported_algorithms(&self) -> &[RandomAlgorithm] {
        self.algorithms.as_slice()
    }

    fn get_rng(&self) -> Result<RandomNumberGenerator, RandomError> {
        self.sources.first().cloned().map(RandomNumberGenerator::new).ok_or(RandomError::NotReady)
    }

    fn get_rng_with_algorithm(&self, algorithm: RandomAlgorithm) -> Result<RandomNumberGenerator, RandomError> {
        self.algorithms
            .iter()
            .position(|supported| *supported == algorithm)
            .map(|index| RandomNumberGenerator::new(self.sources[index].clone()))
            .ok_or(RandomError::UnsupportedAlgorithm)
    }
}

/// Component responsible for installing the RNG protocol using the [`Random`] service.
///
/// This component takes the [`Random`] service as a dependency and will install the corresponding RNG protocol
/// wrapping its functionality. This component takes no dependency on the specific [`Random`] trait implementation
/// provided.
pub struct RngProtocolPublisher;

#[component]
impl RngProtocolPublisher {
    fn entry_point(
        self,
        rng: Service<dyn Random>,
        protocols: Service<dyn ProtocolServices>,
    ) -> patina::error::Result<()> {
        let rng_protocol = Box::new(RngProtocol::new(rng));
        protocols.install_protocol::<RngProtocol>(None, rng_protocol)?;
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage, coverage(off))]
mod tests {
    use super::*;
    use crate::source::MockRngSourceU64;
    use patina::{
        BinaryGuid,
        component::service::{
            random::MockRandom,
            uefi_services::protocol::{Handle, MockProtocolServices, ProtocolError},
        },
        standard::efi::{self, protocols::rng},
    };

    #[test]
    fn test_rng_producer_without_sources() {
        let random = RngProducer::new_empty();
        assert!(random.supported_algorithms().is_empty());
        assert!(matches!(random.get_rng(), Err(RandomError::NotReady)));
        assert!(matches!(
            random.get_rng_with_algorithm(RandomAlgorithm::Sp80090Ctr256),
            Err(RandomError::UnsupportedAlgorithm)
        ));
        let mut storage = Storage::new();
        assert_eq!(random.entry_point(&mut storage), Err(EfiError::NotFound));
        assert!(storage.get_service::<dyn Random>().is_none());
    }

    #[test]
    fn test_rng_producer_selects_shared_sources_in_priority_order() {
        let mut default = MockRngSourceU64::new();
        default.expect_algorithm().times(3).return_const(RandomAlgorithm::Sp80090Ctr256);
        let mut next = 0u64;
        default.expect_generate().times(2).returning(move || {
            next += 1;
            Ok(next)
        });
        let mut other = MockRngSourceU64::new();
        other.expect_algorithm().times(2).return_const(RandomAlgorithm::Sp80090Hmac256);
        other.expect_generate().once().return_const(Ok(0xa5a5_a5a5_a5a5_a5a5));
        let random = RngProducer::new_empty().with_u64_source(default).with_u64_source(other);

        assert_eq!(random.supported_algorithms(), &[RandomAlgorithm::Sp80090Ctr256, RandomAlgorithm::Sp80090Hmac256]);
        assert!(matches!(
            random.get_rng_with_algorithm(RandomAlgorithm::Sp80090Hash256),
            Err(RandomError::UnsupportedAlgorithm)
        ));
        let default = random.get_rng().unwrap();
        let same = random.get_rng_with_algorithm(RandomAlgorithm::Sp80090Ctr256).unwrap();
        let other = random.get_rng_with_algorithm(RandomAlgorithm::Sp80090Hmac256).unwrap();
        assert_eq!(default.algorithm(), RandomAlgorithm::Sp80090Ctr256);
        assert_eq!(same.algorithm(), RandomAlgorithm::Sp80090Ctr256);
        assert_eq!(other.algorithm(), RandomAlgorithm::Sp80090Hmac256);
        drop(random);

        assert_eq!(default.generate::<u64>(), Ok(1));
        assert_eq!(same.generate::<u64>(), Ok(2));
        let mut output = [core::mem::MaybeUninit::uninit(); 7];
        let initialized = other.generate_bytes(&mut output).unwrap();
        assert_eq!(initialized, [0xa5; 7]);
    }

    #[test]
    fn test_rng_producer_registers_configured_sources() {
        let mut source = MockRngSourceU64::new();
        source.expect_algorithm().times(2).return_const(RandomAlgorithm::Sp80090Ctr256);
        source.expect_generate().once().return_const(Ok(0x0123_4567_89ab_cdef_u64));
        let producer = RngProducer::new_empty().with_u64_source(source);

        let mut storage = Storage::new();
        producer.entry_point(&mut storage).unwrap();
        let random = storage.get_service::<dyn Random>().unwrap();
        assert_eq!(random.supported_algorithms(), &[RandomAlgorithm::Sp80090Ctr256]);
        assert_eq!(random.get_rng().unwrap().generate::<u64>(), Ok(0x0123_4567_89ab_cdef));
    }

    #[test]
    fn test_rng_producer_rejects_inconsistent_algorithm_counts() {
        for algorithms in [vec![], vec![RandomAlgorithm::Sp80090Ctr256, RandomAlgorithm::Sp80090Hmac256]] {
            let mut source = MockRngSourceU64::new();
            source.expect_algorithm().once().return_const(RandomAlgorithm::Sp80090Ctr256);
            let mut producer = RngProducer::new_empty().with_u64_source(source);
            producer.algorithms = algorithms;

            let mut storage = Storage::new();
            assert_eq!(producer.entry_point(&mut storage), Err(EfiError::DeviceError));
            assert!(storage.get_service::<dyn Random>().is_none());
        }
    }

    #[test]
    fn test_rng_producer_rejects_mismatched_source_algorithm() {
        let mut source = MockRngSourceU64::new();
        source.expect_algorithm().times(2).return_const(RandomAlgorithm::Sp80090Ctr256);
        let mut producer = RngProducer::new_empty().with_u64_source(source);
        producer.algorithms[0] = RandomAlgorithm::Sp80090Hmac256;

        let mut storage = Storage::new();
        assert_eq!(producer.entry_point(&mut storage), Err(EfiError::DeviceError));
        assert!(storage.get_service::<dyn Random>().is_none());
    }

    #[test]
    fn test_rng_producer_rejects_insecure_default_when_secure_source_available() {
        let mut insecure = MockRngSourceU64::new();
        insecure.expect_algorithm().times(2).return_const(RandomAlgorithm::InsecurePseudoRandom);
        let mut secure = MockRngSourceU64::new();
        secure.expect_algorithm().times(2).return_const(RandomAlgorithm::Sp80090Ctr256);
        let producer = RngProducer::new_empty().with_u64_source(insecure).with_u64_source(secure);

        let mut storage = Storage::new();
        assert_eq!(producer.entry_point(&mut storage), Err(EfiError::DeviceError));
        assert!(storage.get_service::<dyn Random>().is_none());
    }

    #[test]
    fn test_rng_protocol_publisher_installs_protocol() {
        let mut random = MockRandom::new();
        random.expect_supported_algorithms().once().return_const(vec![RandomAlgorithm::Sp80090Ctr256]);
        let mut protocols = MockProtocolServices::new();
        protocols.expect_install_interface().once().returning(|handle, guid, interface| {
            assert!(handle.is_none());
            assert_eq!(guid, BinaryGuid(rng::PROTOCOL_GUID));
            let this = interface.as_raw().cast::<rng::Protocol>();
            let mut size = 0;
            // SAFETY: The publisher supplies a live RNG protocol and size is writable.
            let status = unsafe { ((*this).get_info)(this, &mut size, core::ptr::null_mut()) };
            assert_eq!(status, efi::Status::BUFFER_TOO_SMALL);
            assert_eq!(size, core::mem::size_of::<rng::Algorithm>());
            Ok(Handle::from_raw(core::ptr::dangling_mut::<core::ffi::c_void>()).unwrap())
        });

        assert_eq!(
            RngProtocolPublisher.entry_point(Service::mock(Box::new(random)), Service::mock(Box::new(protocols))),
            Ok(())
        );
    }

    #[test]
    fn test_rng_protocol_publisher_propagates_installation_failure() {
        let mut protocols = MockProtocolServices::new();
        protocols.expect_install_interface().once().returning(|_, _, _| Err(ProtocolError::OutOfResources));

        assert_eq!(
            RngProtocolPublisher
                .entry_point(Service::mock(Box::new(MockRandom::new())), Service::mock(Box::new(protocols))),
            Err(EfiError::OutOfResources)
        );
    }
}
