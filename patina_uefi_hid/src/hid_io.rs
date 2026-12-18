//! HidIo Support.
//!
//! Abstractions for interacting with HID devices via the UEFI HidIo protocol.
//!
//! ## Architecture
//!
//! Incoming reports are buffered through a `ReportQueue` rather than being
//! processed inline from the HidIo producer's callback. This ensures all report
//! processing occurs at a consistent TPL_CALLBACK regardless of the producer's
//! calling TPL:
//!
//! 1. **Report callback** (any TPL): locks [`TplMutex`] at TPL_NOTIFY, pushes
//!    raw bytes onto a [`Vec`], signals a TPL_CALLBACK event.
//! 2. **Event handler** (TPL_CALLBACK): locks the same mutex, dequeues all
//!    pending reports, then dispatches to shared, controller-owned receivers without
//!    the lock. Shared ControllerDriver access prevents Stop during dispatch. Reentrant drain
//!    notifications defer to the active dispatcher, which also drains newly queued reports.
//!
//! Reports received before controller-state publication by ControllerDriver are discarded.
//!
//! ## Internal Traits
//!
//! - `HidIo` — narrow, receiver-facing interface for reading descriptors and
//!   exchanging output and feature reports.
//! - `HidReportReceiver` — interface for logic that receives HID reports.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
pub mod protocol;
use alloc::{boxed::Box, vec::Vec};
use core::{any::Any, ffi::c_void, mem::ManuallyDrop, slice::from_raw_parts};

#[cfg(test)]
use mockall::automock;
use patina::standard::efi;

#[cfg(test)]
use self::protocol::HID_IO_PROTOCOL_GUID;
use self::protocol::HidIoProtocol;
use crate::HidServices;
use crate::descriptor::DescriptorRouting;
use hidparser::ReportDescriptor;
use patina::{
    component::service::{
        Service,
        uefi_services::{
            driver_model::controller_driver::ControllerStateRef,
            event::{Event, Tpl as ServiceTpl},
            handle::Handle,
            tpl::TplServices,
        },
    },
    error::EfiError,
    uefi::{boot_services::tpl::Tpl, tpl_mutex::TplMutex},
};

/// Interface for logic that receives HID reports from a device.
#[cfg_attr(test, automock)]
pub(crate) trait HidReportReceiver: Any {
    /// Passes an incoming report to the receiver for processing.
    fn receive_report(&self, report: &[u8], hid_io: &dyn HidIo);
    /// Releases this controller's published interfaces and events, retaining resources on failure for a later retry.
    fn shutdown(&self, _controller: Handle) -> Result<(), EfiError> {
        Ok(())
    }
}

/// Factory function that creates a fully initialized HidReportReceiver for a controller.
///
/// Returns the receiver on success, or an error if the device is not supported
/// by this receiver type (e.g. wrong report descriptor). Each factory borrows the same
/// pre-parsed descriptor routing; receivers must own any metadata needed after initialization.
pub(crate) type ReceiverFactory =
    Box<dyn FnOnce(Handle, &dyn HidIo, &DescriptorRouting<'_>) -> Result<Box<dyn HidReportReceiver>, EfiError>>;

/// Receiver-facing interface for interacting with a HID device.
///
/// Provides read-only access to the report descriptor and the ability to send
/// output reports (e.g. keyboard LED state) and exchange feature reports. Does not manage device lifecycle.
#[cfg_attr(test, automock)]
pub(crate) trait HidIo {
    /// Returns the parsed report descriptor for the device.
    fn get_report_descriptor(&self) -> Result<ReportDescriptor, EfiError>;
    /// Sends an output report to the device.
    fn set_output_report(&self, id: Option<u8>, report: &[u8]) -> Result<(), EfiError>;
    /// Reads a feature report from the device into `report`, which excludes the report ID byte.
    fn get_feature_report(&self, id: Option<u8>, report: &mut [u8]) -> Result<(), EfiError>;
    /// Sends a feature report to the device.
    fn set_feature_report(&self, id: Option<u8>, report: &[u8]) -> Result<(), EfiError>;
}

// -- ReportQueue ----------------------------------------------------------

/// State shared between the HidIo report callback and the TPL_CALLBACK drain event.
///
/// Owned by the controller through a [`Box`]; its contents must not be moved or replaced while callbacks
/// are registered. Because the report callback can preempt the drain event at a higher TPL, only shared
/// references are ever formed once the queue is published; all mutation goes through interior mutability.
struct ReportQueue {
    state: TplMutex<ReportQueueState, Service<TplServices>>,
    /// Services used for signaling the drain event.
    services: HidServices,
    controller: ControllerStateRef<crate::hid::HidDriver>,
    receivers: Vec<Box<dyn HidReportReceiver>>,
}

#[derive(Default)]
struct ReportQueueState {
    queue: Vec<Vec<u8>>,
    /// TPL_CALLBACK event that drains the queue and dispatches reports to the receivers.
    process_queue_event: Option<Event>,
    /// Suppresses incoming reports from the beginning of teardown, including failed cleanup attempts.
    shutting_down: bool,
    callback_registered: bool,
    shutdown_complete: bool,
}

impl ReportQueue {
    fn new(services: HidServices, controller: ControllerStateRef<crate::hid::HidDriver>) -> Self {
        Self {
            state: TplMutex::new(services.tpl.clone(), Tpl::NOTIFY, ReportQueueState::default()),
            services,
            controller,
            receivers: Vec::new(),
        }
    }

    /// Removes and returns all pending reports.
    #[cfg(test)]
    fn take_reports(&self) -> Vec<Vec<u8>> {
        core::mem::take(&mut self.state.checked_lock().expect("test state lock must be available").queue)
    }

    fn enqueue_report(&self, report: &[u8]) {
        let event = {
            let mut state = match self.state.checked_lock() {
                Ok(state) => state,
                Err(error) => {
                    log::error!("UEFI HID: cannot enqueue report: {error}");
                    return;
                }
            };
            if state.shutting_down {
                return;
            }
            state.queue.push(report.to_vec());
            state.process_queue_event
        };
        if let Some(event) = event {
            let _ = self.services.events.signal_event(event);
        }
    }

    fn process_reports(&self, hid_io: &dyn HidIo) {
        let mut reports = {
            let mut state = match self.state.checked_lock() {
                Ok(state) => state,
                Err(error) => {
                    log::error!("UEFI HID: cannot start report dispatch: {error}");
                    return;
                }
            };
            if state.shutting_down {
                return;
            }
            core::mem::take(&mut state.queue)
        };
        loop {
            dispatch_reports(&reports, &self.receivers, hid_io);
            let mut state = match self.state.checked_lock() {
                Ok(state) => state,
                Err(error) => {
                    log::error!("UEFI HID: cannot finish report dispatch: {error}");
                    return;
                }
            };
            if state.shutting_down || state.queue.is_empty() {
                break;
            }
            reports = core::mem::take(&mut state.queue);
        }
    }
}

/// Dispatches each report to every receiver.
///
/// Called from the TPL_CALLBACK drain event, ensuring that report processing happens at the lowest possible TPL
/// regardless of the TPL the report was received at.
fn dispatch_reports(reports: &[Vec<u8>], receivers: &[Box<dyn HidReportReceiver>], hid_io: &dyn HidIo) {
    log::trace!("dispatch_reports: dispatching {:?} queued reports", reports.len());
    for report in reports {
        for receiver in receivers {
            receiver.receive_report(report, hid_io);
        }
    }
}

// -- UefiHidIo --------------------------------------------------------------

fn validate_report_ids(descriptor: &ReportDescriptor) -> Result<(), EfiError> {
    let report_ids = descriptor
        .input_reports
        .iter()
        .chain(&descriptor.output_reports)
        .chain(&descriptor.features)
        .map(|report| report.report_id);
    let mut numbered = false;
    let mut unnumbered = false;
    for id in report_ids {
        match id {
            Some(id) => {
                if !(1..=u8::MAX as u32).contains(&u32::from(id)) {
                    log::error!("UEFI HID: report ID is outside the valid range 1..=255");
                    return Err(EfiError::DeviceError);
                }
                numbered = true;
            }
            None => unnumbered = true,
        }
    }
    // HID 1.11 section 6.2.2.7 requires IDs on all report types and collections if used anywhere.
    if numbered && unnumbered {
        log::error!("UEFI HID: descriptor mixes numbered and unnumbered reports");
        return Err(EfiError::DeviceError);
    }
    Ok(())
}

/// HID device using UEFI services to interact with HidIo controllers.
///
/// Reports are buffered in a [`TplMutex`]-protected queue and processed at
/// TPL_CALLBACK via a UEFI event, rather than inline from the producer's
/// callback. Dispatch begins after controller-state publication by ControllerDriver; resources
/// are released explicitly in Stop or failed-Start rollback.
pub struct UefiHidIo {
    /// Stable callback context, retained if cleanup cannot revoke all external references.
    report_queue: ManuallyDrop<Box<ReportQueue>>,
}

impl UefiHidIo {
    pub(crate) fn receiver<T: Any>(&self) -> Option<&T> {
        let shutting_down = match self.report_queue.state.checked_lock() {
            Ok(state) => state.shutting_down,
            Err(error) => {
                log::error!("UEFI HID: cannot resolve report receiver: {error}");
                return None;
            }
        };
        if shutting_down {
            return None;
        }
        self.report_queue.receivers.iter().find_map(|receiver| (receiver.as_ref() as &dyn Any).downcast_ref())
    }

    /// Initializes receivers and callbacks while ControllerDriver holds the controller's HidIo usage.
    ///
    /// Reads and parses the report descriptor once, validates report IDs across all report types and collections,
    /// and shares the resulting routing with every receiver factory.
    pub(crate) fn new(
        services: HidServices,
        controller: ControllerStateRef<crate::hid::HidDriver>,
        hid_io: &HidIoProtocol,
        receiver_factories: Vec<ReceiverFactory>,
    ) -> Result<Self, EfiError> {
        let report_queue = ManuallyDrop::new(Box::new(ReportQueue::new(services.clone(), controller)));
        let mut device = Self { report_queue };
        let initialize = (|| {
            let descriptor = hid_io.get_report_descriptor()?;
            validate_report_ids(&descriptor)?;
            let routing = DescriptorRouting::new(&descriptor);
            let receivers: Vec<_> = receiver_factories
                .into_iter()
                .filter_map(|factory| factory(controller.controller(), hid_io, &routing).ok())
                .collect();
            if receivers.is_empty() {
                return Err(EfiError::Unsupported);
            }
            device.report_queue.receivers = receivers;
            let notify = move || {
                let _ = controller.with_shared_protocol(|state, hid_io| state.report_queue.process_reports(hid_io));
            };
            let event = services.events.on_event(ServiceTpl::Callback, notify)?;
            {
                let mut state = match device.report_queue.state.checked_lock() {
                    Ok(state) => state,
                    Err(error) => {
                        if let Err(cleanup_error) = services.events.close_event(event) {
                            log::error!(
                                "UEFI HID: failed to close drain event after state lock failure: {cleanup_error:?}"
                            );
                        }
                        return Err(EfiError::from(error));
                    }
                };
                state.process_queue_event = Some(event);
                state.callback_registered = true;
            }
            // SAFETY: the controller owns this stable queue until callbacks are revoked or it is retained.
            let status = unsafe {
                (hid_io.register_report_callback)(
                    hid_io,
                    Some(Self::report_callback),
                    (&**device.report_queue as *const ReportQueue).cast_mut().cast(),
                )
            };
            if status != efi::Status::SUCCESS {
                return Err(status.into());
            }
            Ok(())
        })();
        if let Err(status) = initialize {
            // Initialization still holds the source usage. ControllerDriver need not retain it until State::drop.
            if let Err(error) = device.shutdown(hid_io) {
                log::error!("UEFI HID: failed to clean up initialization: {error:x?}");
            }
            return Err(status);
        }
        Ok(device)
    }

    /// HidIo protocol report callback. Enqueues the report and signals the drain event. This runs at
    /// whatever TPL the HidIo instance generating the report runs at, which may vary by controller and report type.
    ///
    /// # Safety
    ///
    /// `context` must be a valid pointer to the [`ReportQueue`] that was passed during
    /// `register_report_callback`. `report_buffer` must be valid for `report_buffer_size` bytes.
    unsafe extern "efiapi" fn report_callback(
        report_buffer_size: u16,
        report_buffer: *mut c_void,
        context: *mut c_void,
    ) {
        // SAFETY: registration retains this queue until the callback is revoked. Only copy its controller
        // reference here; all report handling uses the state protected by the ControllerDriver shared borrow.
        let controller =
            unsafe { (context as *const ReportQueue).as_ref() }.expect("null report_callback context").controller;
        let _ = controller.with_shared(|state| {
            let report_queue = &**state.report_queue;
            let shutting_down = match report_queue.state.checked_lock() {
                Ok(state) => state.shutting_down,
                Err(error) => {
                    log::error!("UEFI HID: cannot receive report: {error}");
                    return;
                }
            };
            if shutting_down {
                return;
            }
            // SAFETY: the producer supplies a buffer valid for the reported length.
            let report = unsafe { from_raw_parts(report_buffer.cast::<u8>(), report_buffer_size as usize) };
            report_queue.enqueue_report(report);
        });
    }
}

impl UefiHidIo {
    pub(crate) fn shutdown(&self, hid_io: &HidIoProtocol) -> Result<(), EfiError> {
        {
            let mut state = self.report_queue.state.checked_lock()?;
            if state.shutdown_complete {
                return Ok(());
            }
            state.shutting_down = true;
        }
        let registered = self.report_queue.state.checked_lock()?.callback_registered;
        if registered {
            // SAFETY: ControllerDriver keeps HidIo opened until Stop or failed-Start rollback completes.
            let status = unsafe { (hid_io.unregister_report_callback)(hid_io, Some(Self::report_callback)) };
            if status != efi::Status::SUCCESS && status != efi::Status::NOT_STARTED {
                return Err(status.into());
            }
            self.report_queue.state.checked_lock()?.callback_registered = false;
        }
        let event = self.report_queue.state.checked_lock()?.process_queue_event.take();
        if let Some(event) = event
            && let Err(error) = self.report_queue.services.events.close_event(event)
        {
            self.report_queue.state.checked_lock()?.process_queue_event = Some(event);
            return Err(EfiError::from(error));
        }
        let mut result = Ok(());
        for receiver in &self.report_queue.receivers {
            if let Err(status) = receiver.shutdown(self.report_queue.controller.controller()) {
                result = result.and(Err(status));
            }
        }
        result?;
        self.report_queue.state.checked_lock()?.shutdown_complete = true;
        Ok(())
    }
}

impl Drop for UefiHidIo {
    fn drop(&mut self) {
        let mut state = match self.report_queue.state.checked_lock() {
            Ok(state) => state,
            Err(error) => {
                log::error!("UEFI HID: retaining resources after state lock failure during Drop: {error}");
                return;
            }
        };
        if state.shutdown_complete {
            drop(state);
            // SAFETY: shutdown revoked all callbacks and closed the queue event.
            unsafe { ManuallyDrop::drop(&mut self.report_queue) };
            return;
        }
        // ControllerDriver teardown can close the source before dropping unpublished state. Only Start error handling
        // and Stop may use a managed source; preserve callback targets if either cannot finish cleanup.
        state.shutting_down = true;
        log::error!("UEFI HID: retaining resources of unpublished controller state");
    }
}

#[cfg(test)]
pub(crate) mod test {
    use alloc::{boxed::Box, vec};
    use core::ffi::c_void;

    use patina::standard::efi;

    use super::protocol::{HidIoReportCallback, HidReportType};
    use crate::test_stubs::{mock_services, test_handle};
    use patina::component::service::uefi_services::{
        event::EventError,
        protocol::{ProtocolError, ProtocolPtr},
    };

    use super::*;

    fn mock_receiver() -> MockHidReportReceiver {
        let mut receiver = MockHidReportReceiver::new();
        receiver.expect_shutdown().return_const(Ok(()));
        receiver
    }

    #[test]
    fn supported_probes_hid_io_through_the_sdk() {
        let source = Source::new(false);
        let harness = managed_with(&source, false, false, |protocols, _, _| {
            protocols.expect_open_interface().times(1).returning(|_, _, _, _| Err(ProtocolError::NotFound));
        });
        assert_eq!(harness.supported(), efi::Status::NOT_FOUND);
        assert_eq!(harness.closes.get(), 0);
        assert_eq!(harness.supported(), efi::Status::SUCCESS);
        assert_eq!(harness.closes.get(), 1);
    }

    #[test]
    fn supported_rejects_already_managed_controller() {
        let source = Source::new(false);
        let harness = managed_with(&source, false, false, |protocols, _, _| {
            protocols.expect_open_interface().returning(|_, _, _, _| Err(ProtocolError::AlreadyStarted));
            protocols.expect_close_interface().never();
        });
        assert_eq!(harness.supported(), efi::Status::ALREADY_STARTED);
    }

    #[test]
    fn start_propagates_source_open_failure() {
        let source = Source::new(false);
        let harness = managed_with(&source, false, false, |protocols, _, _| {
            protocols.expect_open_interface().returning(|_, _, _, _| Err(ProtocolError::NotFound));
            protocols.expect_close_interface().never();
        });
        assert_eq!(harness.start(), efi::Status::NOT_FOUND);
        assert!(harness.driver.controllers().is_empty());
    }

    #[test]
    fn sdk_keeps_hid_io_usage_open_until_stop() {
        let source = Source::new(false);
        let harness = managed(&source, false, false);
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        assert_eq!(harness.closes.get(), 0);
        harness
            .driver
            .with_shared_state(test_handle(2), |state| {
                assert_eq!(state.report_queue.controller.controller(), test_handle(2));
            })
            .unwrap();
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
        assert_eq!(harness.closes.get(), 1);
    }

    #[test]
    fn start_rejects_descriptors_without_supported_receivers() {
        let source = Source::new(false);
        source.unsupported_descriptor.set(true);
        let harness = managed(&source, false, false);
        for attempt in 1..=2 {
            assert_eq!(harness.start(), efi::Status::UNSUPPORTED);
            assert!(harness.driver.controllers().is_empty());
            assert_eq!(harness.closes.get(), attempt);
            assert_eq!(source.descriptor_reads.get(), attempt);
        }
    }

    #[test]
    fn start_reads_descriptor_once_and_shares_routing_with_factories() {
        let source = Source::new(false);
        let harness = managed(&source, false, false);
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        assert_eq!(source.descriptor_reads.get(), 1);
        harness
            .driver
            .with_shared_state(test_handle(2), |state| {
                assert!(state.receiver::<crate::pointer::PointerHidHandler>().is_some());
                assert!(state.receiver::<crate::keyboard::KeyboardHidHandler>().is_none());
            })
            .unwrap();
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
    }

    #[test]
    fn start_rejects_mixed_report_ids_before_creating_receivers() {
        for main_item in [0x81, 0x91, 0xb1] {
            for numbered_pointer in [false, true] {
                #[rustfmt::skip]
                let unrelated = [
                    0x75, 0x08,       // REPORT_SIZE (8)
                    0x95, 0x01,       // REPORT_COUNT (1)
                    0x06, 0x00, 0xff, // USAGE_PAGE (Vendor Defined)
                    0x09, 0x01,       // USAGE (Vendor Usage 1)
                    0xa1, 0x01,       // COLLECTION (Application)
                    main_item, 0x01,  // INPUT/OUTPUT/FEATURE (Constant)
                    0xc0,             // END_COLLECTION
                ];
                let mut source = Source::new(false);
                let (unnumbered, numbered): (&[u8], &[u8]) = if numbered_pointer {
                    (&unrelated, &POINTER_DESCRIPTOR)
                } else {
                    (&POINTER_DESCRIPTOR, &unrelated)
                };
                source.descriptor = unnumbered.to_vec();
                source.descriptor.extend_from_slice(&[0x85, 0x01]); // REPORT_ID (1)
                source.descriptor.extend_from_slice(numbered);
                let harness = managed_with(&source, false, false, |_, events, _| {
                    events.expect_create_event().never();
                    events.expect_create_wait_event().never();
                });
                assert_eq!(harness.start(), efi::Status::DEVICE_ERROR);
                assert!(harness.driver.controllers().is_empty());
                assert!(source.callback.get().is_none());
                assert_eq!(source.unregisters.get(), 0);
                assert_eq!(harness.closes.get(), 1);
            }
        }
    }

    #[test]
    fn start_accepts_consistent_report_ids_across_report_types() {
        for id in [None, Some(1), Some(255)] {
            let mut source = Source::new(false);
            source.descriptor.clear();
            if let Some(id) = id {
                source.descriptor.extend_from_slice(&[0x85, id]);
            }
            source.descriptor.extend_from_slice(&POINTER_DESCRIPTOR);
            if id.is_some() {
                source.descriptor.extend_from_slice(&[0x85, 0x02]);
            }
            source.descriptor.extend_from_slice(&[0x91, 0x01]); // OUTPUT (Constant)
            if id.is_some() {
                source.descriptor.extend_from_slice(&[0x85, 0x03]);
            }
            source.descriptor.extend_from_slice(&[0xb1, 0x01]); // FEATURE (Constant)
            let harness = managed(&source, false, false);
            assert_eq!(harness.start(), efi::Status::SUCCESS);
            assert_eq!(harness.stop(), efi::Status::SUCCESS);
        }
    }

    #[test]
    fn start_rejects_zero_and_out_of_range_report_ids() {
        for id in [0u16, 256] {
            let mut source = Source::new(false);
            source.descriptor = vec![0x86, id as u8, (id >> 8) as u8];
            source.descriptor.extend_from_slice(&POINTER_DESCRIPTOR);
            let harness = managed(&source, false, false);
            assert_eq!(harness.start(), efi::Status::DEVICE_ERROR);
            assert!(harness.driver.controllers().is_empty());
            assert!(source.callback.get().is_none());
        }
    }

    #[test]
    fn report_id_validation_includes_failed_reports() {
        for main_item in [0x81, 0x91, 0xb1] {
            // An unnumbered report missing Report Size, followed by a valid numbered pointer report.
            let mut bytes = vec![0x95, 0x01, main_item, 0x01, 0x85, 0x01];
            bytes.extend_from_slice(&POINTER_DESCRIPTOR);
            let descriptor = hidparser::parse_report_descriptor(&bytes).unwrap();
            let bad_reports: Vec<_> = descriptor
                .bad_input_reports
                .iter()
                .chain(&descriptor.bad_output_reports)
                .chain(&descriptor.bad_features)
                .collect();
            assert_eq!(
                bad_reports,
                vec![&(None, hidparser::report_descriptor_parser::ReportDescriptorError::InvalidReportNoSize)]
            );
            assert_eq!(validate_report_ids(&descriptor), Err(EfiError::DeviceError));
        }
    }

    #[test]
    fn failed_drain_event_creation_releases_receiver_events_and_source_usage() {
        let source = Source::new(false);
        let harness = managed_with(&source, false, false, |_, events, _| {
            events.expect_create_event().returning(|_, _| Err(EventError::Internal));
        });
        assert_eq!(harness.start(), efi::Status::UNSUPPORTED);
        assert!(harness.driver.controllers().is_empty());
        assert!(harness.wait.borrow().is_none());
        assert_eq!(harness.closes.get(), 1);
        assert_eq!(source.unregisters.get(), 0);
    }

    #[test]
    fn hid_io_set_output_report_uses_sdk_borrowed_protocol() {
        extern "efiapi" fn set_report(
            _: *const HidIoProtocol,
            id: u8,
            report_type: HidReportType,
            size: usize,
            buffer: *mut c_void,
        ) -> efi::Status {
            assert_eq!(id, 5);
            assert_eq!(report_type, HidReportType::OutputReport);
            assert_eq!(size, 4);
            // SAFETY: HidIo::set_output_report provides a buffer valid for the supplied length.
            assert_eq!(unsafe { core::slice::from_raw_parts(buffer.cast::<u8>(), size) }, [0, 1, 2, 3]);
            efi::Status::SUCCESS
        }
        let mut source = Source::new(false);
        source.protocol.set_report = set_report;
        let harness = managed(&source, false, false);
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        assert_eq!(
            harness
                .driver
                .with_shared_controller(test_handle(2), |_, protocol| {
                    protocol.set_output_report(Some(5), &[0, 1, 2, 3])
                })
                .unwrap(),
            Ok(())
        );
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
    }

    #[test]
    fn hid_io_set_feature_report_uses_feature_report_type() {
        extern "efiapi" fn set_report(
            _: *const HidIoProtocol,
            id: u8,
            report_type: HidReportType,
            size: usize,
            buffer: *mut c_void,
        ) -> efi::Status {
            assert_eq!(id, 3);
            assert_eq!(report_type, HidReportType::Feature);
            // SAFETY: HidIo::set_feature_report provides a buffer valid for the supplied length.
            assert_eq!(unsafe { core::slice::from_raw_parts(buffer.cast::<u8>(), size) }, [3, 0]);
            efi::Status::SUCCESS
        }
        let mut source = Source::new(false);
        source.protocol.set_report = set_report;
        assert_eq!(source.protocol.set_feature_report(Some(3), &[3, 0]), Ok(()));
    }

    #[test]
    fn hid_io_get_feature_report_uses_feature_report_type() {
        extern "efiapi" fn get_report(
            _: *const HidIoProtocol,
            id: u8,
            report_type: HidReportType,
            size: usize,
            buffer: *mut c_void,
        ) -> efi::Status {
            assert_eq!(id, 3);
            assert_eq!(report_type, HidReportType::Feature);
            assert_eq!(size, 2);
            // SAFETY: HidIo::get_feature_report provides a buffer valid for the supplied length.
            unsafe { core::slice::from_raw_parts_mut(buffer.cast::<u8>(), size) }.copy_from_slice(&[5, 1]);
            efi::Status::SUCCESS
        }
        let mut source = Source::new(false);
        source.protocol.get_report = get_report;
        let mut report = [0u8; 2];
        assert_eq!(source.protocol.get_feature_report(Some(3), &mut report), Ok(()));
        assert_eq!(report, [5, 1]);
    }

    #[test]
    fn hid_io_converts_protocol_failures_to_typed_errors() {
        unsafe extern "efiapi" fn descriptor(_: *const HidIoProtocol, _: *mut usize, _: *mut c_void) -> efi::Status {
            efi::Status::ACCESS_DENIED
        }
        unsafe extern "efiapi" fn set_report(
            _: *const HidIoProtocol,
            _: u8,
            _: HidReportType,
            _: usize,
            _: *mut c_void,
        ) -> efi::Status {
            efi::Status::WARN_UNKNOWN_GLYPH
        }
        let mut source = Source::new(false);
        source.protocol.get_report_descriptor = descriptor;
        source.protocol.set_report = set_report;
        assert!(matches!(source.protocol.get_report_descriptor(), Err(EfiError::AccessDenied)));
        assert_eq!(
            source.protocol.set_output_report(None, &[1]),
            Err(EfiError::Unknown(efi::Status::WARN_UNKNOWN_GLYPH))
        );
    }

    #[test]
    fn receiver_shutdown_receives_the_controller_handle() {
        let source = Source::new(false);
        let harness = managed(&source, false, false);
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        let mut receiver = MockHidReportReceiver::new();
        receiver.expect_shutdown().times(1).withf(|controller| *controller == test_handle(2)).return_const(Ok(()));
        harness.replace_receivers(vec![Box::new(receiver)]);
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
    }

    #[test]
    fn receiver_lookup_preserves_factory_injection_and_suppresses_shutting_down_receivers() {
        let source = Source::new(false);
        let harness = managed(&source, false, false);
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        let factory: ReceiverFactory = Box::new(|_, _, _| Ok(Box::new(mock_receiver())));
        let descriptor = hidparser::parse_report_descriptor(&POINTER_DESCRIPTOR).unwrap();
        let routing = DescriptorRouting::new(&descriptor);
        let receiver = harness
            .driver
            .with_shared_controller(test_handle(2), |_, protocol| factory(test_handle(2), protocol, &routing))
            .unwrap()
            .unwrap();
        harness.replace_receivers(vec![receiver]);
        harness
            .driver
            .with_shared_state(test_handle(2), |state| {
                assert!(state.receiver::<MockHidReportReceiver>().is_some());
                assert!(state.receiver::<crate::keyboard::KeyboardHidHandler>().is_none());
                assert!(state.receiver::<crate::pointer::PointerHidHandler>().is_none());
            })
            .unwrap();
        harness.begin_shutdown();
        harness
            .driver
            .with_shared_state(test_handle(2), |state| {
                assert!(state.receiver::<MockHidReportReceiver>().is_none());
            })
            .unwrap();
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
    }

    // Deliberately violate the locking invariant; checked_lock asserts this failure in debug builds.
    #[cfg(not(debug_assertions))]
    #[test]
    fn report_lock_failure_allows_later_reports_and_receiver_lookup() {
        let source = Source::new(false);
        let harness = managed(&source, false, false);
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        harness.dispatch.set(false);
        harness.replace_receivers(vec![Box::new(mock_receiver())]);
        harness
            .driver
            .with_shared_state(test_handle(2), |state| {
                let queue = state.report_queue.state.checked_lock().unwrap();
                source.send(1);
                state.report_queue.process_reports(&source.protocol);
                assert!(state.receiver::<MockHidReportReceiver>().is_none());
                drop(queue);
                source.send(2);
                assert_eq!(state.report_queue.take_reports(), vec![vec![2]]);
                assert!(state.receiver::<MockHidReportReceiver>().is_some());
            })
            .unwrap();
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
        assert_eq!(source.unregisters.get(), 1);
    }

    #[test]
    fn reports_enqueued_during_dispatch_are_delivered_in_the_next_batch() {
        struct Receiver {
            source: alloc::rc::Rc<Source>,
            reports: alloc::rc::Rc<core::cell::RefCell<Vec<u8>>>,
            dispatching: core::cell::Cell<bool>,
        }

        impl HidReportReceiver for Receiver {
            fn receive_report(&self, report: &[u8], _: &dyn HidIo) {
                assert!(!self.dispatching.replace(true));
                self.reports.borrow_mut().push(report[0]);
                if report == [1] {
                    self.source.send(2);
                }
                self.dispatching.set(false);
            }
        }

        let source = alloc::rc::Rc::new(Source::new(false));
        let harness = managed(&source, false, false);
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        harness.dispatch.set(false);
        let reports = alloc::rc::Rc::new(core::cell::RefCell::new(Vec::new()));
        harness.replace_receivers(vec![Box::new(Receiver {
            source: source.clone(),
            reports: reports.clone(),
            dispatching: core::cell::Cell::new(false),
        })]);
        source.send(1);
        harness.drain();
        assert_eq!(*reports.borrow(), [1, 2]);
        harness
            .driver
            .with_shared_state(test_handle(2), |state| {
                let queue = state.report_queue.state.checked_lock().expect("test state lock must be available");
                assert!(queue.queue.is_empty());
            })
            .unwrap();
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
    }

    #[test]
    fn report_callback_buffers_and_dispatches_to_all_receivers() {
        let source = Source::new(false);
        let harness = managed(&source, false, false);
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        harness.dispatch.set(false);
        let receivers: Vec<Box<dyn HidReportReceiver>> = (0..2)
            .map(|_| {
                let mut receiver = mock_receiver();
                receiver
                    .expect_receive_report()
                    .times(1)
                    .withf(|report, _| report == [0x10, 0x20, 0x30])
                    .return_const(());
                Box::new(receiver) as Box<dyn HidReportReceiver>
            })
            .collect();
        harness.replace_receivers(receivers);
        source.send_report(&mut [0x10, 0x20, 0x30]);
        assert_eq!(harness.signals.get(), 1);
        harness
            .driver
            .with_shared_state(test_handle(2), |state| {
                assert_eq!(
                    state.report_queue.state.checked_lock().expect("test state lock must be available").queue,
                    vec![vec![0x10, 0x20, 0x30]]
                );
            })
            .unwrap();
        harness.drain();
        harness
            .driver
            .with_shared_state(test_handle(2), |state| {
                assert!(
                    state
                        .report_queue
                        .state
                        .checked_lock()
                        .expect("test state lock must be available")
                        .queue
                        .is_empty()
                );
            })
            .unwrap();
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
    }

    #[test]
    fn report_callback_is_noop_when_shutting_down() {
        let source = Source::new(false);
        let harness = managed_with(&source, false, false, |_, events, _| {
            events.expect_signal_event().never();
        });
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        harness
            .driver
            .with_shared_state(test_handle(2), |state| {
                state.report_queue.state.checked_lock().expect("test state lock must be available").shutting_down =
                    true;
            })
            .unwrap();
        source.send(1);
        harness
            .driver
            .with_shared_state(test_handle(2), |state| {
                assert!(
                    state
                        .report_queue
                        .state
                        .checked_lock()
                        .expect("test state lock must be available")
                        .queue
                        .is_empty()
                );
            })
            .unwrap();
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
    }

    #[test]
    fn report_event_can_reenter_shared_queue() {
        let source = Source::new(false);
        let harness = managed(&source, false, false);
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        harness.dispatch.set(false);
        let controller = harness.driver.state_ref(test_handle(2));
        *harness.on_signal.borrow_mut() = Some(Box::new(move || {
            controller
                .with_shared(|state| {
                    assert_eq!(state.report_queue.take_reports(), vec![vec![1, 2]]);
                })
                .unwrap();
        }));
        source.send_report(&mut [1, 2]);
        harness
            .driver
            .with_shared_state(test_handle(2), |state| {
                assert!(
                    state
                        .report_queue
                        .state
                        .checked_lock()
                        .expect("test state lock must be available")
                        .queue
                        .is_empty()
                );
            })
            .unwrap();
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
    }

    #[test]
    fn stop_closes_events_and_releases_sdk_protocol_usage() {
        let source = Source::new(false);
        let harness = managed(&source, false, false);
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
        assert!(harness.drain_event.borrow().is_none());
        assert!(harness.wait.borrow().is_none());
        assert!(harness.driver.controllers().is_empty());
        assert_eq!(harness.closes.get(), 1);
        assert_eq!(source.unregisters.get(), 1);
    }

    #[test]
    fn callback_registration_failure_rolls_back_events_and_source_usage() {
        let source = Source::new(false);
        source.fail_register.set(true);
        let harness = managed(&source, false, false);
        assert_eq!(harness.start(), efi::Status::DEVICE_ERROR);
        assert!(harness.drain_event.borrow().is_none());
        assert!(harness.wait.borrow().is_none());
        assert!(harness.driver.controllers().is_empty());
        assert_eq!(harness.closes.get(), 1);
        assert_eq!(source.unregisters.get(), 1);
    }

    type Binding = efi::protocols::driver_binding::Protocol;
    type Notify = Box<dyn FnMut(Event)>;
    type SignalHook = alloc::rc::Rc<core::cell::RefCell<Option<Box<dyn FnMut()>>>>;
    const POINTER_DESCRIPTOR: [u8; 20] =
        [0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x09, 0x30, 0x15, 0, 0x26, 0xff, 0, 0x75, 8, 0x95, 1, 0x81, 2, 0xc0];

    #[repr(C)]
    pub(crate) struct Source {
        protocol: HidIoProtocol,
        descriptor: Vec<u8>,
        callback: core::cell::Cell<Option<HidIoReportCallback>>,
        context: core::cell::Cell<*mut c_void>,
        fail_unregister: core::cell::Cell<bool>,
        fail_register: core::cell::Cell<bool>,
        unsupported_descriptor: core::cell::Cell<bool>,
        descriptor_reads: core::cell::Cell<usize>,
        unregisters: core::cell::Cell<usize>,
        initial_report: bool,
        pub(crate) output_reports: core::cell::RefCell<Vec<Vec<u8>>>,
        pub(crate) on_output_report: core::cell::RefCell<Option<Box<dyn FnMut()>>>,
    }

    impl Source {
        pub(crate) fn new(initial_report: bool) -> Self {
            unsafe extern "efiapi" fn descriptor(
                this: *const HidIoProtocol,
                size: *mut usize,
                buffer: *mut c_void,
            ) -> efi::Status {
                // SAFETY: this is the protocol field of the live mock source.
                let source = unsafe { &*this.cast::<Source>() };
                source.descriptor_reads.set(source.descriptor_reads.get() + 1);
                if source.unsupported_descriptor.get() {
                    return efi::Status::UNSUPPORTED;
                }
                // SAFETY: the receiver supplies a size pointer and, when large enough, a writable buffer.
                unsafe {
                    let available = *size;
                    *size = source.descriptor.len();
                    if available < source.descriptor.len() {
                        return efi::Status::BUFFER_TOO_SMALL;
                    }
                    core::ptr::copy_nonoverlapping(source.descriptor.as_ptr(), buffer.cast(), source.descriptor.len());
                }
                efi::Status::SUCCESS
            }
            unsafe extern "efiapi" fn register(
                this: *const HidIoProtocol,
                callback: Option<HidIoReportCallback>,
                context: *mut c_void,
            ) -> efi::Status {
                // SAFETY: this points to the first field of the live Source installed below.
                let source = unsafe { &*this.cast::<Source>() };
                source.callback.set(callback);
                source.context.set(context);
                if source.fail_register.get() {
                    return efi::Status::DEVICE_ERROR;
                }
                if source.initial_report {
                    source.send(42);
                }
                efi::Status::SUCCESS
            }
            unsafe extern "efiapi" fn unregister(
                this: *const HidIoProtocol,
                _: Option<HidIoReportCallback>,
            ) -> efi::Status {
                // SAFETY: this points to the first field of the live Source installed below.
                let source = unsafe { &*this.cast::<Source>() };
                source.unregisters.set(source.unregisters.get() + 1);
                source.send(42);
                if source.fail_unregister.replace(false) {
                    return efi::Status::DEVICE_ERROR;
                }
                source.callback.set(None);
                source.context.set(core::ptr::null_mut());
                efi::Status::SUCCESS
            }
            unsafe extern "efiapi" fn set_report(
                this: *const HidIoProtocol,
                _: u8,
                report_type: HidReportType,
                size: usize,
                buffer: *mut c_void,
            ) -> efi::Status {
                assert_eq!(report_type, HidReportType::OutputReport);
                // SAFETY: this is the live source, and the caller supplies a buffer of the reported size.
                let source = unsafe { &*this.cast::<Source>() };
                // SAFETY: the output report buffer is valid for size bytes during this call.
                let report = unsafe { from_raw_parts(buffer.cast::<u8>(), size) };
                source.output_reports.borrow_mut().push(report.to_vec());
                if let Some(callback) = source.on_output_report.borrow_mut().as_mut() {
                    callback();
                }
                efi::Status::SUCCESS
            }
            let stub = crate::test_stubs::hid_io_stub();
            Self {
                protocol: HidIoProtocol {
                    get_report_descriptor: descriptor,
                    get_report: stub.get_report,
                    set_report,
                    register_report_callback: register,
                    unregister_report_callback: unregister,
                },
                descriptor: POINTER_DESCRIPTOR.to_vec(),
                callback: core::cell::Cell::new(None),
                context: core::cell::Cell::new(core::ptr::null_mut()),
                fail_unregister: core::cell::Cell::new(false),
                fail_register: core::cell::Cell::new(false),
                unsupported_descriptor: core::cell::Cell::new(false),
                descriptor_reads: core::cell::Cell::new(0),
                unregisters: core::cell::Cell::new(0),
                initial_report,
                output_reports: core::cell::RefCell::new(Vec::new()),
                on_output_report: core::cell::RefCell::new(None),
            }
        }

        fn send(&self, value: u8) {
            let mut report = [value];
            self.send_report(&mut report);
        }

        fn send_report(&self, report: &mut [u8]) {
            // SAFETY: the live driver registered this callback and retains its queue until unregister succeeds.
            unsafe {
                self.callback.get().unwrap()(report.len() as u16, report.as_mut_ptr().cast(), self.context.get())
            };
        }
    }

    pub(crate) struct ManagedHarness {
        pub(crate) driver:
            patina::component::service::uefi_services::driver_model::controller_driver::ControllerDriverRef<
                crate::hid::HidDriver,
            >,
        pub(crate) binding: alloc::rc::Rc<core::cell::Cell<*mut Binding>>,
        pointer: alloc::rc::Rc<core::cell::Cell<*mut efi::protocols::absolute_pointer::Protocol>>,
        drain_event: alloc::rc::Rc<core::cell::RefCell<Option<Notify>>>,
        wait: alloc::rc::Rc<core::cell::RefCell<Option<Notify>>>,
        closes: alloc::rc::Rc<core::cell::Cell<usize>>,
        reenter: alloc::rc::Rc<core::cell::Cell<bool>>,
        dispatch: alloc::rc::Rc<core::cell::Cell<bool>>,
        signals: alloc::rc::Rc<core::cell::Cell<usize>>,
        on_signal: SignalHook,
    }

    impl ManagedHarness {
        fn supported(&self) -> efi::Status {
            let binding = self.binding.get();
            // SAFETY: the ControllerDriver-installed binding remains valid throughout the test.
            unsafe { ((*binding).supported)(binding, test_handle(2).as_raw(), core::ptr::null_mut()) }
        }
        pub(crate) fn start(&self) -> efi::Status {
            let binding = self.binding.get();
            // SAFETY: the ControllerDriver-installed binding remains valid throughout the test.
            unsafe { ((*binding).start)(binding, test_handle(2).as_raw(), core::ptr::null_mut()) }
        }
        pub(crate) fn stop(&self) -> efi::Status {
            let binding = self.binding.get();
            // SAFETY: the ControllerDriver-installed binding remains valid throughout the test.
            unsafe { ((*binding).stop)(binding, test_handle(2).as_raw(), 0, core::ptr::null_mut()) }
        }
        fn drain(&self) {
            self.drain_event.borrow_mut().as_mut().unwrap()(crate::test_stubs::test_event(0x42));
        }

        pub(crate) fn replace_receivers(&self, receivers: Vec<Box<dyn HidReportReceiver>>) {
            let previous = self
                .driver
                .with_state(test_handle(2), |state| core::mem::replace(&mut state.report_queue.receivers, receivers))
                .unwrap();
            for receiver in previous {
                receiver.shutdown(test_handle(2)).unwrap();
            }
        }

        pub(crate) fn begin_shutdown(&self) {
            self.driver
                .with_shared_state(test_handle(2), |state| {
                    state.report_queue.state.checked_lock().expect("test state lock must be available").shutting_down =
                        true
                })
                .unwrap();
        }
    }

    pub(crate) fn managed(source: &Source, fail_event_close: bool, fail_pointer_install: bool) -> ManagedHarness {
        managed_with(source, fail_event_close, fail_pointer_install, |_, _, _| {})
    }

    fn managed_with(
        source: &Source,
        fail_event_close: bool,
        fail_pointer_install: bool,
        configure: impl FnOnce(
            &mut patina::component::service::uefi_services::protocol::MockProtocolServicesBackend,
            &mut patina::component::service::uefi_services::event::MockEventServicesBackend,
            &mut patina::component::service::uefi_services::timer_event::MockTimerEventServicesBackend,
        ),
    ) -> ManagedHarness {
        use alloc::rc::Rc;
        use core::cell::{Cell, RefCell};
        let binding = Rc::new(Cell::new(core::ptr::null_mut::<Binding>()));
        let pointer = Rc::new(Cell::new(core::ptr::null_mut::<efi::protocols::absolute_pointer::Protocol>()));
        let drain_event: Rc<RefCell<Option<Notify>>> = Rc::new(RefCell::new(None));
        let wait: Rc<RefCell<Option<Notify>>> = Rc::new(RefCell::new(None));
        let closes = Rc::new(Cell::new(0));
        let reenter = Rc::new(Cell::new(false));
        let dispatch = Rc::new(Cell::new(true));
        let signals = Rc::new(Cell::new(0));
        let on_signal: SignalHook = Rc::new(RefCell::new(None));
        let captured_binding = binding.clone();
        let captured_pointer = pointer.clone();
        let captured_drain = drain_event.clone();
        let captured_wait = wait.clone();
        let close_drain = drain_event.clone();
        let close_wait = wait.clone();
        let observed_closes = closes.clone();
        let signal_binding = binding.clone();
        let signal_drain = drain_event.clone();
        let signal_reentry = reenter.clone();
        let signal_dispatch = dispatch.clone();
        let signal_count = signals.clone();
        let signal_hook = on_signal.clone();
        let source = &source.protocol as *const HidIoProtocol;
        let services = mock_services(|protocols, events, timers| {
            protocols.expect_register_agent().returning(|| Ok(test_handle(1)));
            protocols.expect_image_handle().returning(|| test_handle(3));
            protocols.expect_install_interface().returning_st(move |handle, guid, interface| {
                if guid == efi::protocols::driver_binding::PROTOCOL_GUID {
                    captured_binding.set(interface.as_raw().cast());
                } else {
                    assert_eq!(guid, efi::protocols::absolute_pointer::PROTOCOL_GUID);
                    if fail_pointer_install {
                        return Err(ProtocolError::OutOfResources);
                    }
                    captured_pointer.set(interface.as_raw().cast());
                }
                Ok(handle.unwrap())
            });
            configure(protocols, events, timers);
            protocols.expect_interface_on_handle().returning_st(move |_, guid| {
                assert_eq!(guid, HID_IO_PROTOCOL_GUID);
                Ok(ProtocolPtr::from_raw(source.cast_mut().cast()).unwrap())
            });
            protocols.expect_open_interface().returning_st(move |handle, guid, agent, attributes| {
                assert_eq!(handle, test_handle(2));
                assert_eq!(guid, HID_IO_PROTOCOL_GUID);
                assert_eq!(agent, test_handle(1));
                assert_eq!(
                    attributes,
                    patina::component::service::uefi_services::protocol::OpenAttributes::ByDriver { controller: None }
                );
                Ok(ProtocolPtr::from_raw(source.cast_mut().cast()).unwrap())
            });
            protocols.expect_close_interface().returning_st(move |handle, guid, agent, _| {
                assert_eq!(handle, test_handle(2));
                assert_eq!(guid, HID_IO_PROTOCOL_GUID);
                assert_eq!(agent, test_handle(1));
                observed_closes.set(observed_closes.get() + 1);
                Ok(())
            });
            let mut uninstalled = false;
            protocols.expect_uninstall_interface().returning_st(move |_, _, _| {
                if uninstalled {
                    Err(ProtocolError::NotFound)
                } else {
                    uninstalled = true;
                    Ok(())
                }
            });
            events.expect_create_wait_event().returning_st(move |_, notify| {
                *captured_wait.borrow_mut() = Some(notify);
                Ok(crate::test_stubs::test_event(0x43))
            });
            events.expect_create_event().returning_st(move |_, notify| {
                *captured_drain.borrow_mut() = Some(notify);
                Ok(crate::test_stubs::test_event(0x42))
            });
            timers.expect_create_timer_event().times(0);
            timers.expect_set_timer().times(0);
            events.expect_signal_event().returning_st(move |event| {
                signal_count.set(signal_count.get() + 1);
                if let Some(hook) = signal_hook.borrow_mut().as_mut() {
                    hook();
                }
                if signal_reentry.get() {
                    let binding = signal_binding.get();
                    assert_eq!(
                        // SAFETY: this is the ControllerDriver-installed binding for the currently executing
                        // callback.
                        unsafe { ((*binding).stop)(binding, test_handle(2).as_raw(), 0, core::ptr::null_mut()) },
                        efi::Status::ACCESS_DENIED
                    );
                }
                if event == crate::test_stubs::test_event(0x42) && signal_dispatch.get() {
                    signal_drain.borrow_mut().as_mut().unwrap()(event);
                }
                Ok(())
            });
            let mut failed = false;
            events.expect_close_event().returning_st(move |event| {
                if fail_event_close && !failed {
                    failed = true;
                    return Err(EventError::InvalidParameter);
                }
                if event == crate::test_stubs::test_event(0x42) {
                    close_drain.borrow_mut().take();
                } else if event == crate::test_stubs::test_event(0x43) {
                    close_wait.borrow_mut().take();
                }
                Ok(())
            });
        });
        let driver =
            patina::component::service::uefi_services::driver_model::controller_driver::install_controller_driver(
                services.protocols.clone(),
                services.tpl.clone(),
                crate::hid::HidDriver::new(services),
            )
            .unwrap();
        ManagedHarness { driver, binding, pointer, drain_event, wait, closes, reenter, dispatch, signals, on_signal }
    }

    #[test]
    fn managed_start_discards_synchronous_reports_before_state_publication() {
        let source = Source::new(true);
        let harness = managed(&source, false, false);
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        assert_eq!(harness.signals.get(), 0);
        harness
            .driver
            .with_shared_state(test_handle(2), |state| {
                assert!(
                    state
                        .report_queue
                        .state
                        .checked_lock()
                        .expect("test state lock must be available")
                        .queue
                        .is_empty()
                );
            })
            .unwrap();
        let pointer = harness.pointer.get();
        let mut state = efi::protocols::absolute_pointer::State::default();
        // SAFETY: the installed pointer interface and output state are live until Stop.
        assert_eq!(unsafe { ((*pointer).get_state)(pointer, &mut state) }, efi::Status::NOT_READY);
        source.send(42);
        // SAFETY: the installed pointer interface and output state are live until Stop.
        assert_eq!(unsafe { ((*pointer).get_state)(pointer, &mut state) }, efi::Status::SUCCESS);
        harness
            .driver
            .with_shared_state(test_handle(2), |state| {
                assert!(
                    state
                        .report_queue
                        .state
                        .checked_lock()
                        .expect("test state lock must be available")
                        .queue
                        .is_empty()
                );
            })
            .unwrap();
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
        assert!(harness.driver.controllers().is_empty());
        assert_eq!(harness.closes.get(), 1);
    }

    #[test]
    fn report_and_pointer_wait_callbacks_refuse_reentrant_stop() {
        let source = Source::new(false);
        let harness = managed(&source, false, false);
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        harness.reenter.set(true);
        source.send(42);
        harness.wait.borrow_mut().as_mut().unwrap()(crate::test_stubs::test_event(0x43));
        harness.reenter.set(false);
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
    }

    #[test]
    fn managed_cleanup_failures_retain_receivers_and_open_usage_for_retry() {
        for event_failure in [true, false] {
            let source = Source::new(false);
            let harness = managed(&source, event_failure, false);
            assert_eq!(harness.start(), efi::Status::SUCCESS);
            source.fail_unregister.set(!event_failure);
            assert!(harness.stop().is_error());
            assert_eq!(harness.driver.controllers(), vec![test_handle(2)]);
            assert_eq!(harness.closes.get(), 0);
            assert!(harness.wait.borrow().is_some());
            harness
                .driver
                .with_shared_state(test_handle(2), |state| {
                    let queue = state.report_queue.state.checked_lock().expect("test state lock must be available");
                    assert!(queue.shutting_down);
                    assert!(!state.report_queue.receivers.is_empty());
                    assert!(queue.process_queue_event.is_some());
                })
                .unwrap();
            assert_eq!(harness.stop(), efi::Status::SUCCESS);
            assert_eq!(source.unregisters.get(), if event_failure { 1 } else { 2 });
            assert_eq!(harness.closes.get(), 1);
        }
    }

    #[test]
    fn receiver_cleanup_failure_retries_after_drain_event_is_closed() {
        let source = Source::new(false);
        let harness = managed_with(&source, false, false, |_, events, _| {
            events
                .expect_close_event()
                .withf(|event| *event == crate::test_stubs::test_event(0x43))
                .times(1)
                .returning(|_| Err(EventError::InvalidParameter));
        });
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        assert!(harness.stop().is_error());
        assert!(harness.drain_event.borrow().is_none());
        assert!(harness.wait.borrow().is_some());
        assert_eq!(harness.closes.get(), 0);
        harness
            .driver
            .with_shared_state(test_handle(2), |state| {
                let queue = state.report_queue.state.checked_lock().expect("test state lock must be available");
                assert!(queue.shutting_down);
                assert!(queue.process_queue_event.is_none());
                assert!(!state.report_queue.receivers.is_empty());
                assert!(!queue.shutdown_complete);
            })
            .unwrap();
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
        assert!(harness.wait.borrow().is_none());
        assert!(harness.driver.controllers().is_empty());
        assert_eq!(source.unregisters.get(), 1);
        assert_eq!(harness.closes.get(), 1);
    }

    #[test]
    fn failed_receiver_start_callbacks_do_not_dereference_reclaimed_handlers() {
        let source = Source::new(false);
        let harness = managed_with(&source, false, true, |_, events, _| {
            events
                .expect_close_event()
                .withf(|event| *event == crate::test_stubs::test_event(0x43))
                .times(2)
                .returning(|_| Err(EventError::InvalidParameter));
        });
        assert_eq!(harness.start(), efi::Status::UNSUPPORTED);
        assert!(harness.driver.controllers().is_empty());
        assert_eq!(harness.closes.get(), 1);
        harness.wait.borrow_mut().as_mut().unwrap()(crate::test_stubs::test_event(0x43));
        assert_eq!(source.unregisters.get(), 0);
    }

    #[test]
    fn unfinished_state_drop_retains_callback_context_without_firmware_calls() {
        let source = Source::new(false);
        let harness = managed(&source, false, false);
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        let services = mock_services(|protocols, events, _| {
            protocols.expect_close_interface().never();
            events.expect_close_event().never();
        });
        let device = UefiHidIo {
            report_queue: ManuallyDrop::new(Box::new(ReportQueue::new(
                services,
                harness.driver.state_ref(test_handle(2)),
            ))),
        };
        let queue = &**device.report_queue as *const ReportQueue;
        drop(device);
        // SAFETY: managed Drop deliberately retained the allocation because callbacks were not revoked.
        assert!(unsafe { &*queue }.state.checked_lock().expect("test state lock must be available").shutting_down);
        // SAFETY: no real producer or event holds this fixture; reclaim the deliberately retained Box.
        drop(unsafe { Box::from_raw(queue.cast_mut()) });
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
    }
}
