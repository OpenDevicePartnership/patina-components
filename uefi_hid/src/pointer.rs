//! Provides Pointer HID support.
//!
//! This module handles the core logic for processing pointer input from HID
//! devices.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
pub(crate) mod absolute_pointer;

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use core::ptr::NonNull;

use r_efi::protocols;

use hidparser::{
    ReportDescriptor, ReportField, VariableField,
    report_data_types::{ReportId, Usage},
};

use patina::{
    component::service::{
        Service,
        uefi_services::{controller_driver::ControllerStateRef, handle::Handle, tpl::TplServices},
    },
    error::EfiError,
    uefi::{boot_services::tpl::Tpl, tpl_mutex::TplMutex},
};

use crate::{
    HidServices,
    hid_io::{HidIo, HidReportReceiver},
};

use self::absolute_pointer::AbsolutePointerFfi;
use crate::descriptor::{CollectionKind, DescriptorRouting};

// Usages supported by this module.
const GENERIC_DESKTOP_X: u32 = 0x00010030;
const GENERIC_DESKTOP_Y: u32 = 0x00010031;
const GENERIC_DESKTOP_Z: u32 = 0x00010032;
const GENERIC_DESKTOP_WHEEL: u32 = 0x00010038;
const BUTTON_MIN: u32 = 0x00090001;
const BUTTON_MAX: u32 = 0x00090020;
const DIGITIZER_SWITCH_MIN: u32 = 0x000d0042;
const DIGITIZER_SWITCH_MAX: u32 = 0x000d0046;
const DIGITIZER_CONTACT_COUNT: u32 = 0x000d0054;

// Number of points on the X/Y axis for this implementation.
const AXIS_RESOLUTION: u64 = 1024;
const CENTER: u64 = AXIS_RESOLUTION / 2;

/// Pointer processing and protocol state protected by the handler's single TPL_NOTIFY mutex.
pub(crate) struct PointerState {
    processor: PointerProcessor,
    absolute_pointer: Option<NonNull<AbsolutePointerFfi>>,
}

impl PointerState {
    fn new(processor: PointerProcessor) -> Self {
        Self { processor, absolute_pointer: None }
    }

    pub(crate) fn reset(&mut self) {
        self.processor.reset();
    }
}

// Defines a report and the fields of interest within it.
#[derive(Default)]
struct PointerInputReportSpec {
    report_id: Option<ReportId>,
    report_size: usize,
    relevant_fields: Vec<VariableField>,
}

// Defines counters for determining how many contact points need to be handled
#[derive(Default, Clone)]
struct UsageUpdateCounter {
    x: usize,
    y: usize,
    z: usize,
    button: usize,
    switch: usize,
}

// Core pointer data processing logic, independent of UEFI boot services.
pub(crate) struct PointerProcessor {
    input_reports: BTreeMap<Option<ReportId>, PointerInputReportSpec>,
    pub(crate) supported_usages: BTreeSet<Usage>,
    report_id_present: bool,
    pub(crate) state_changed: bool,
    pub(crate) current_state: protocols::absolute_pointer::State,
    contact_count: Option<usize>,
}

impl PointerProcessor {
    // Creates a new processor with empty report maps and centered input state.
    fn new() -> Self {
        let mut processor = Self {
            input_reports: BTreeMap::new(),
            supported_usages: BTreeSet::new(),
            report_id_present: false,
            state_changed: false,
            current_state: Default::default(),
            contact_count: None,
        };
        processor.reset();
        processor
    }

    /// Resets input state without discarding descriptor configuration.
    fn reset(&mut self) {
        self.current_state = Default::default();
        self.current_state.current_x = CENTER;
        self.current_state.current_y = CENTER;
        self.state_changed = false;
        self.contact_count = None;
    }

    // Helper routine that handles projecting relative and absolute axis reports onto the fixed
    // absolute report axis that this driver produces.
    fn resolve_axis(current_value: u64, field: &VariableField, report: &[u8]) -> Option<u64> {
        if field.attributes.relative {
            let new_value = current_value as i64 + field.field_value(report)?;
            Some(new_value.clamp(0, AXIS_RESOLUTION as i64) as u64)
        } else {
            let mut new_value = field.field_value(report)?;
            new_value = new_value.checked_sub(i32::from(field.logical_minimum) as i64)?;
            new_value = (new_value * AXIS_RESOLUTION as i64 * 1000) / (field.field_range()? as i64 * 1000);
            Some(new_value.clamp(0, AXIS_RESOLUTION as i64) as u64)
        }
    }

    // Updates the axis value from the given report field and returns whether it changed.
    fn axis_handler(state: &mut protocols::absolute_pointer::State, field: &VariableField, report: &[u8]) -> bool {
        let current_value = match field.usage.into() {
            GENERIC_DESKTOP_X => &mut state.current_x,
            GENERIC_DESKTOP_Y => &mut state.current_y,
            GENERIC_DESKTOP_Z | GENERIC_DESKTOP_WHEEL => &mut state.current_z,
            _ => return false,
        };
        if let Some(new_value) = Self::resolve_axis(*current_value, field, report)
            && *current_value != new_value
        {
            *current_value = new_value;
            return true;
        }
        false
    }

    // Updates button state from the given report field and returns whether it changed.
    fn button_handler(state: &mut protocols::absolute_pointer::State, field: &VariableField, report: &[u8]) -> bool {
        let shift = match field.usage.into() {
            x @ BUTTON_MIN..=BUTTON_MAX => x - BUTTON_MIN,
            x @ DIGITIZER_SWITCH_MIN..=DIGITIZER_SWITCH_MAX => x - DIGITIZER_SWITCH_MIN,
            _ => return false,
        };

        if let Some(button_value) = field.field_value(report) {
            let button_value = button_value as u32;

            if shift > u32::BITS {
                return false;
            }
            let button_value = button_value << shift;

            let new_buttons = state.active_buttons
                & !(1 << shift) // zero the relevant bit in the button state field.
                | button_value; // or in the current button state into that bit position.

            if new_buttons != state.active_buttons {
                state.active_buttons = new_buttons;
                return true;
            }
        }
        false
    }

    // Updates the contact count from the given report field.
    fn contact_count_handler(contact_count: &mut Option<usize>, field: &VariableField, report: &[u8]) {
        if let Some(value) = field.field_value(report) {
            if let Ok(value) = usize::try_from(value) {
                *contact_count = Some(value);
            } else {
                log::debug!("Ignoring negative contact_count: {}", value);
            }
        }
    }

    // Parses a report descriptor and registers relevant fields.
    fn process_descriptor(&mut self, descriptor: ReportDescriptor) -> Result<(), EfiError> {
        let multiple_reports = descriptor.input_reports.len() > 1;
        log::trace!("pointer::process_descriptor: {:?} input report(s) in descriptor", descriptor.input_reports.len(),);

        for report in &descriptor.input_reports {
            let mut report_data = PointerInputReportSpec { report_id: report.report_id, ..Default::default() };

            self.report_id_present = report.report_id.is_some();

            if multiple_reports && !self.report_id_present {
                return Err(EfiError::DeviceError);
            }

            report_data.report_size = report.size_in_bits.div_ceil(8);

            for field in &report.fields {
                if let ReportField::Variable(field) = field {
                    let insert_first = match field.usage.into() {
                        // Contact count is processed first to ensure that if counters are present, we can enforce
                        // them when processing the rest of the fields in the report.
                        DIGITIZER_CONTACT_COUNT => true,
                        GENERIC_DESKTOP_X
                        | GENERIC_DESKTOP_Y
                        | GENERIC_DESKTOP_Z
                        | GENERIC_DESKTOP_WHEEL
                        | BUTTON_MIN..=BUTTON_MAX
                        | DIGITIZER_SWITCH_MIN..=DIGITIZER_SWITCH_MAX => false,
                        _ => continue,
                    };
                    if insert_first {
                        report_data.relevant_fields.insert(0, field.clone());
                    } else {
                        report_data.relevant_fields.push(field.clone());
                    }
                    self.supported_usages.insert(field.usage);
                }
            }

            if !report_data.relevant_fields.is_empty() {
                self.input_reports.insert(report_data.report_id, report_data);
            }
        }
        if !self.input_reports.is_empty() {
            log::trace!(
                "pointer::process_descriptor: {:?} usable report(s) with {:?} supported usage(s)",
                self.input_reports.len(),
                self.supported_usages.len(),
            );
            Ok(())
        } else {
            Err(EfiError::Unsupported)
        }
    }

    // Processes an incoming HID report and updates pointer state.
    fn process_report(&mut self, report: &[u8]) {
        if report.is_empty() {
            return;
        }

        log::trace!("pointer::process_report: {:?} bytes", report.len());

        let (report_id, report) = match self.report_id_present {
            true => (Some(ReportId::from(&report[0..1])), &report[1..]),
            false => (None, &report[0..]),
        };

        if report.is_empty() {
            return;
        }

        if let Some(report_data) = self.input_reports.get(&report_id) {
            self.contact_count = None;
            let mut counters = UsageUpdateCounter::default();

            if report.len() != report_data.report_size {
                log::trace!(
                    "receive_report: unexpected report length for report_id: {:?}. expected {:?}, actual {:?}",
                    report_id,
                    report_data.report_size,
                    report.len()
                );
            }

            for field in &report_data.relevant_fields {
                let counter = match field.usage.into() {
                    DIGITIZER_CONTACT_COUNT => None,
                    GENERIC_DESKTOP_X => Some(&mut counters.x),
                    GENERIC_DESKTOP_Y => Some(&mut counters.y),
                    GENERIC_DESKTOP_Z | GENERIC_DESKTOP_WHEEL => Some(&mut counters.z),
                    BUTTON_MIN..=BUTTON_MAX => Some(&mut counters.button),
                    DIGITIZER_SWITCH_MIN..=DIGITIZER_SWITCH_MAX => Some(&mut counters.switch),
                    _ => continue,
                };

                if let Some(counter) = counter {
                    if self.contact_count.is_some_and(|c| *counter >= c) {
                        continue;
                    }
                    *counter += 1;
                }

                match field.usage.into() {
                    DIGITIZER_CONTACT_COUNT => Self::contact_count_handler(&mut self.contact_count, field, report),
                    GENERIC_DESKTOP_X | GENERIC_DESKTOP_Y | GENERIC_DESKTOP_Z | GENERIC_DESKTOP_WHEEL => {
                        self.state_changed |= Self::axis_handler(&mut self.current_state, field, report);
                    }
                    BUTTON_MIN..=BUTTON_MAX | DIGITIZER_SWITCH_MIN..=DIGITIZER_SWITCH_MAX => {
                        self.state_changed |= Self::button_handler(&mut self.current_state, field, report);
                    }
                    _ => continue,
                }
            }
        }
    }
}

/// Pointer HID handler that processes reports and produces UEFI AbsolutePointer state.
///
/// Protocol entry points and report delivery borrow the ControllerDriver-owned handler through controller state.
/// The processor, input data, and protocol state are protected together at TPL_NOTIFY.
/// Only shared references are formed after publication, and the mutex is released before protocol or event services.
pub struct PointerHidHandler {
    services: HidServices,
    pub(crate) state: TplMutex<PointerState, Service<dyn TplServices>>,
}

fn with_pointer<R>(
    controller: ControllerStateRef<crate::hid::HidDriver>,
    operation: impl FnOnce(&PointerHidHandler) -> R,
) -> Result<R, EfiError> {
    controller.with_shared(|state| state.receiver::<PointerHidHandler>().map(operation))?.ok_or(EfiError::DeviceError)
}

impl PointerHidHandler {
    /// Creates a fully initialized Pointer HID handler for the given controller.
    ///
    /// The returned Box is stored in controller state; callbacks resolve it through that state.
    pub(crate) fn new(
        services: HidServices,
        controller: Handle,
        routing: &DescriptorRouting<'_>,
        controller_ref: ControllerStateRef<crate::hid::HidDriver>,
    ) -> Result<Box<Self>, EfiError> {
        let mut processor = PointerProcessor::new();
        let descriptor =
            routing.descriptor_for(&[CollectionKind::Mouse, CollectionKind::Touchscreen, CollectionKind::Touchpad]);
        processor.process_descriptor(descriptor)?;

        let handler =
            Box::new(Self { state: TplMutex::new(services.tpl, Tpl::NOTIFY, PointerState::new(processor)), services });
        if let Err(status) = handler.install_protocol_interface(controller_ref) {
            if let Err(error) = handler.uninstall_protocol_interface(controller) {
                log::error!("PointerHidHandler::new: failed initialization cleanup: {error:x?}");
            }
            return Err(status);
        }
        Ok(handler)
    }

    fn install_protocol_interface(
        &self,
        controller: ControllerStateRef<crate::hid::HidDriver>,
    ) -> Result<(), EfiError> {
        let mode = self.initialize_mode()?;
        let context = AbsolutePointerFfi::install(self.services, controller, self, mode)?;
        match self.state.checked_lock() {
            Ok(mut state) => state.absolute_pointer = Some(context),
            Err(error) => {
                if let Err(status) = AbsolutePointerFfi::uninstall(self.services, controller.controller(), context) {
                    log::error!("Failed to roll back absolute_pointer after state lock failure: {status:?}");
                }
                return Err(EfiError::from(error));
            }
        }
        Ok(())
    }

    fn initialize_mode(&self) -> Result<protocols::absolute_pointer::Mode, EfiError> {
        Ok(AbsolutePointerFfi::initialize_mode(&self.state.checked_lock()?.processor))
    }

    fn uninstall_protocol_interface(&self, controller: Handle) -> Result<(), EfiError> {
        let context = self.state.checked_lock()?.absolute_pointer.take();
        if let Some(context) = context
            && let Err(status) = AbsolutePointerFfi::uninstall(self.services, controller, context)
        {
            self.state.checked_lock()?.absolute_pointer = Some(context);
            return Err(status);
        }
        Ok(())
    }
}

impl HidReportReceiver for PointerHidHandler {
    fn receive_report(&self, report: &[u8], _hid_io: &dyn HidIo) {
        log::trace!("pointer::receive_report: {:?} bytes", report.len());
        match self.state.checked_lock() {
            Ok(mut state) => state.processor.process_report(report),
            Err(error) => log::error!("pointer::receive_report: cannot lock pointer state: {error}"),
        }
    }
    fn shutdown(&self, controller: Handle) -> Result<(), EfiError> {
        self.uninstall_protocol_interface(controller)
    }
}

#[cfg(test)]
pub(crate) mod test {
    use core::ptr::NonNull;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use hidparser::{
        ReportDescriptor, ReportField, VariableField,
        report_data_types::{ReportAttributes, Usage},
    };
    use r_efi::efi;

    use super::*;

    pub(crate) struct TestPointer {
        harness: crate::hid_io::test::ManagedHarness,
        root: NonNull<PointerHidHandler>,
        source: Option<Box<crate::hid_io::test::Source>>,
    }

    impl TestPointer {
        pub(crate) fn new(services: HidServices) -> Self {
            Self::with_processor(services, PointerProcessor::new())
        }

        fn with_processor(services: HidServices, processor: PointerProcessor) -> Self {
            let source = Box::new(crate::hid_io::test::Source::new(false));
            let harness = crate::hid_io::test::managed(&source, false, false);
            assert_eq!(harness.start(), efi::Status::SUCCESS);
            let handler = Box::new(PointerHidHandler {
                services,
                state: TplMutex::new(services.tpl, Tpl::NOTIFY, PointerState::new(processor)),
            });
            let root = NonNull::from(handler.as_ref());
            harness.replace_receivers(alloc::vec![handler]);
            Self { harness, root, source: Some(source) }
        }

        pub(crate) fn begin_shutdown(&self) {
            self.harness.begin_shutdown();
        }

        pub(crate) fn controller_ref(&self) -> ControllerStateRef<crate::hid::HidDriver> {
            self.harness.driver.state_ref(crate::test_stubs::test_handle(2))
        }
    }

    impl core::ops::Deref for TestPointer {
        type Target = PointerHidHandler;

        fn deref(&self) -> &Self::Target {
            // SAFETY: ControllerDriver retains the handler until fixture teardown; the fixture exposes only
            // shared access.
            unsafe { self.root.as_ref() }
        }
    }

    impl Drop for TestPointer {
        fn drop(&mut self) {
            if !self.harness.driver.controllers().is_empty() && self.harness.stop() != efi::Status::SUCCESS {
                Box::leak(self.source.take().unwrap());
            }
        }
    }

    // Creates an absolute VariableField at the given bit range with the given usage.
    fn absolute_field(usage: u32, bits: core::ops::Range<u32>, logical_max: i32) -> VariableField {
        VariableField {
            bits,
            usage: Usage::from(usage),
            logical_minimum: 0.into(),
            logical_maximum: logical_max.into(),
            attributes: ReportAttributes { relative: false, ..Default::default() },
            ..Default::default()
        }
    }

    // Creates a relative VariableField at the given bit range with the given usage.
    fn relative_field(usage: u32, bits: core::ops::Range<u32>, logical_min: i32, logical_max: i32) -> VariableField {
        VariableField {
            bits,
            usage: Usage::from(usage),
            logical_minimum: logical_min.into(),
            logical_maximum: logical_max.into(),
            attributes: ReportAttributes { relative: true, ..Default::default() },
            ..Default::default()
        }
    }

    // Builds a minimal ReportDescriptor with the given fields, no report ID.
    fn descriptor_with_fields(fields: Vec<ReportField>, size_in_bits: usize) -> ReportDescriptor {
        ReportDescriptor {
            input_reports: alloc::vec![hidparser::Report { report_id: None, size_in_bits, fields }],
            output_reports: alloc::vec![],
            bad_input_reports: alloc::vec![],
            bad_output_reports: alloc::vec![],
            features: alloc::vec![],
            bad_features: alloc::vec![],
            collections: alloc::vec![],
        }
    }

    fn receiver_for_test(services: HidServices) -> TestPointer {
        let mut processor = PointerProcessor::new();
        processor
            .process_descriptor(descriptor_with_fields(
                alloc::vec![ReportField::Variable(absolute_field(GENERIC_DESKTOP_X, 0..8, 255))],
                8,
            ))
            .unwrap();
        let receiver = TestPointer::with_processor(services, processor);
        receiver.install_protocol_interface(receiver.controller_ref()).unwrap();
        receiver
    }

    #[test]
    fn receiver_delivers_reports_and_releases_protocol() {
        let closed = alloc::sync::Arc::new(AtomicUsize::new(0));
        let closed_for_mock = closed.clone();
        let services = crate::test_stubs::mock_services(|protocols, events, timers| {
            protocols.expect_install_interface().returning(|handle, _, _| Ok(handle.unwrap()));
            protocols.expect_uninstall_interface().returning(|_, _, _| Ok(()));
            timers.expect_create_timer_event_no_notify().never();
            events.expect_close_event().returning(move |_| {
                closed_for_mock.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        });
        let receiver = receiver_for_test(services);
        receiver.receive_report(&[128], &crate::hid_io::MockHidIo::new());
        assert!(receiver.state.checked_lock().expect("test state lock must be available").processor.state_changed);
        let context =
            receiver.state.checked_lock().expect("test state lock must be available").absolute_pointer.unwrap();
        let protocol = context.cast::<protocols::absolute_pointer::Protocol>().as_ptr();
        // SAFETY: the installed protocol is the first field of the live, ControllerDriver-owned context.
        assert_eq!(unsafe { ((*protocol).reset)(protocol, false) }, efi::Status::SUCCESS);
        assert!(!receiver.state.checked_lock().expect("test state lock must be available").processor.state_changed);
        assert_eq!(
            receiver.state.checked_lock().expect("test state lock must be available").absolute_pointer,
            Some(context)
        );
        receiver.receive_report(&[0], &crate::hid_io::MockHidIo::new());
        assert_eq!(
            receiver.state.checked_lock().expect("test state lock must be available").processor.current_state.current_x,
            0
        );
        drop(receiver);
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn receiver_retains_handler_on_protocol_uninstall_failure() {
        let failed = alloc::rc::Rc::new(core::cell::Cell::new(false));
        let failure = failed.clone();
        let root = alloc::rc::Rc::new(core::cell::Cell::new(None::<NonNull<PointerHidHandler>>));
        let observed_root = root.clone();
        let services = crate::test_stubs::mock_services(|protocols, _, timers| {
            protocols.expect_install_interface().returning(|handle, _, _| Ok(handle.unwrap()));
            protocols.expect_uninstall_interface().returning_st(move |_, _, _| {
                // SAFETY: ControllerDriver retains the fixture's handler throughout this uninstall attempt.
                let handler = unsafe { observed_root.get().unwrap().as_ref() };
                let state = handler.state.try_lock().expect("uninstall must run without the state lock");
                assert!(state.absolute_pointer.is_none());
                if !failure.replace(true) {
                    Err(patina::component::service::uefi_services::protocol::ProtocolError::AccessDenied)
                } else {
                    Ok(())
                }
            });
            timers.expect_create_timer_event_no_notify().never();
        });
        let receiver = receiver_for_test(services);
        root.set(Some(receiver.root));
        assert_eq!(receiver.harness.stop(), efi::Status::ACCESS_DENIED);
        assert_eq!(receiver.harness.driver.controllers(), alloc::vec![crate::test_stubs::test_handle(2)]);
        assert!(receiver.state.checked_lock().expect("test state lock must be available").absolute_pointer.is_some());
        assert_eq!(receiver.harness.stop(), efi::Status::SUCCESS);
    }

    #[test]
    fn constructor_rolls_back_a_failed_install_with_pending_wait_event_cleanup() {
        let fixture = TestPointer::new(crate::test_stubs::mock_services(|_, _, _| {}));
        let closes = alloc::rc::Rc::new(core::cell::Cell::new(0));
        let counted = closes.clone();
        let services = crate::test_stubs::mock_services(|protocols, events, _| {
            protocols.expect_install_interface().returning(|_, _, _| {
                Err(patina::component::service::uefi_services::protocol::ProtocolError::AccessDenied)
            });
            protocols
                .expect_uninstall_interface()
                .times(1)
                .returning(|_, _, _| Err(patina::component::service::uefi_services::protocol::ProtocolError::NotFound));
            events.expect_close_event().returning_st(move |_| {
                counted.set(counted.get() + 1);
                if counted.get() == 1 {
                    Err(patina::component::service::uefi_services::event::EventError::InvalidParameter)
                } else {
                    Ok(())
                }
            });
        });
        // Mouse application collection with one absolute 8-bit X field.
        const MOUSE_X_DESCRIPTOR: [u8; 20] =
            [0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x09, 0x30, 0x15, 0, 0x26, 0xff, 0, 0x75, 8, 0x95, 1, 0x81, 2, 0xc0];
        let descriptor = hidparser::parse_report_descriptor(&MOUSE_X_DESCRIPTOR).unwrap();
        let routing = DescriptorRouting::new(&descriptor);
        let result =
            PointerHidHandler::new(services, crate::test_stubs::test_handle(2), &routing, fixture.controller_ref());
        assert!(matches!(result, Err(EfiError::AccessDenied)));
        assert_eq!(closes.get(), 2);
    }

    #[test]
    fn receiver_retains_handler_on_event_close_failure() {
        let failed = alloc::rc::Rc::new(core::cell::Cell::new(false));
        let failure = failed.clone();
        let services = crate::test_stubs::mock_services(|protocols, events, timers| {
            protocols.expect_install_interface().returning(|handle, _, _| Ok(handle.unwrap()));
            protocols.expect_uninstall_interface().returning(|_, _, _| Ok(()));
            timers.expect_create_timer_event_no_notify().never();
            events.expect_close_event().returning_st(move |_| {
                if !failure.replace(true) {
                    Err(patina::component::service::uefi_services::event::EventError::InvalidParameter)
                } else {
                    Ok(())
                }
            });
        });
        let receiver = receiver_for_test(services);
        assert_eq!(receiver.harness.stop(), efi::Status::INVALID_PARAMETER);
        assert_eq!(receiver.harness.driver.controllers(), alloc::vec![crate::test_stubs::test_handle(2)]);
        assert!(receiver.state.checked_lock().expect("test state lock must be available").absolute_pointer.is_some());
        assert_eq!(receiver.harness.stop(), efi::Status::SUCCESS);
    }

    // --- PointerProcessor handler tests ---

    #[test]
    fn reset_sets_center_and_clears_state() {
        let mut state = PointerProcessor::new();
        state.current_state.current_x = 100;
        state.state_changed = true;
        state.contact_count = Some(5);

        state.reset();

        assert_eq!(state.current_state.current_x, CENTER);
        assert_eq!(state.current_state.current_y, CENTER);
        assert!(!state.state_changed);
        assert_eq!(state.contact_count, None);
    }

    #[test]
    fn axis_handler_updates_absolute_x() {
        let mut state = PointerProcessor::new();
        // 8-bit field at bits 0..8, logical range 0..255
        let field = absolute_field(GENERIC_DESKTOP_X, 0..8, 255);
        // Report value 128 → projects to 514 on 0..1024 axis (128/255 * 1024 ≈ 514)
        let report = [128u8];

        assert!(PointerProcessor::axis_handler(&mut state.current_state, &field, &report));
        assert_eq!(state.current_state.current_x, 514);
    }

    #[test]
    fn axis_handler_updates_absolute_y() {
        let mut state = PointerProcessor::new();
        let field = absolute_field(GENERIC_DESKTOP_Y, 0..8, 255);
        let report = [0u8];

        assert!(PointerProcessor::axis_handler(&mut state.current_state, &field, &report));
        assert_eq!(state.current_state.current_y, 0);
    }

    #[test]
    fn axis_handler_updates_relative_z() {
        let mut state = PointerProcessor::new();
        // 8-bit signed relative field, range -127..127
        let field = relative_field(GENERIC_DESKTOP_Z, 0..8, -127, 127);
        // Report value 10 (relative)
        let report = [10u8];

        assert!(PointerProcessor::axis_handler(&mut state.current_state, &field, &report));
        assert_eq!(state.current_state.current_z, 10);
    }

    #[test]
    fn same_value_does_not_set_state_changed() {
        let mut state = PointerProcessor::new();
        let field = absolute_field(GENERIC_DESKTOP_X, 0..8, 255);
        // Value that maps to CENTER (512)
        let report = [128u8];
        assert!(PointerProcessor::axis_handler(&mut state.current_state, &field, &report));

        // Send the same value again.
        assert!(!PointerProcessor::axis_handler(&mut state.current_state, &field, &report));
    }

    #[test]
    fn button_handler_sets_button_bit() {
        let mut state = PointerProcessor::new();
        // Button 1 (usage 0x00090001): 1-bit field at bit 0
        let field = absolute_field(BUTTON_MIN, 0..1, 1);
        let report = [0x01u8];

        assert!(PointerProcessor::button_handler(&mut state.current_state, &field, &report));
        assert_eq!(state.current_state.active_buttons, 1);
    }

    #[test]
    fn button_handler_clears_button_bit() {
        let mut state = PointerProcessor::new();
        state.current_state.active_buttons = 1;
        let field = absolute_field(BUTTON_MIN, 0..1, 1);
        let report = [0x00u8];

        assert!(PointerProcessor::button_handler(&mut state.current_state, &field, &report));
        assert_eq!(state.current_state.active_buttons, 0);
    }

    #[test]
    fn contact_count_handler_sets_contact_count() {
        let mut state = PointerProcessor::new();
        let field = absolute_field(DIGITIZER_CONTACT_COUNT, 0..8, 255);
        let report = [3u8];

        PointerProcessor::contact_count_handler(&mut state.contact_count, &field, &report);

        assert_eq!(state.contact_count, Some(3));
    }

    // --- process_descriptor tests ---

    #[test]
    fn process_descriptor_with_x_and_y_succeeds() {
        let mut processor = PointerProcessor::new();

        let fields = alloc::vec![
            ReportField::Variable(absolute_field(GENERIC_DESKTOP_X, 0..8, 255)),
            ReportField::Variable(absolute_field(GENERIC_DESKTOP_Y, 8..16, 255)),
        ];
        let descriptor = descriptor_with_fields(fields, 16);

        assert_eq!(processor.process_descriptor(descriptor), Ok(()));
        assert!(processor.supported_usages.contains(&Usage::from(GENERIC_DESKTOP_X)));
        assert!(processor.supported_usages.contains(&Usage::from(GENERIC_DESKTOP_Y)));
        assert_eq!(processor.input_reports.len(), 1);
    }

    #[test]
    fn process_descriptor_with_no_relevant_fields_returns_unsupported() {
        let mut processor = PointerProcessor::new();

        let descriptor = descriptor_with_fields(alloc::vec![], 0);

        assert_eq!(processor.process_descriptor(descriptor), Err(EfiError::Unsupported));
    }

    #[test]
    fn process_descriptor_places_contact_count_first() {
        let mut processor = PointerProcessor::new();

        let fields = alloc::vec![
            ReportField::Variable(absolute_field(GENERIC_DESKTOP_X, 0..8, 255)),
            ReportField::Variable(absolute_field(DIGITIZER_CONTACT_COUNT, 8..16, 255)),
        ];
        let descriptor = descriptor_with_fields(fields, 16);

        processor.process_descriptor(descriptor).unwrap();

        let report_data = processor.input_reports.values().next().unwrap();
        let first_usage: u32 = report_data.relevant_fields[0].usage.into();
        assert_eq!(first_usage, DIGITIZER_CONTACT_COUNT);
    }

    #[test]
    fn process_descriptor_multiple_reports_without_ids_returns_error() {
        let mut processor = PointerProcessor::new();
        let descriptor = ReportDescriptor {
            input_reports: alloc::vec![
                hidparser::Report {
                    report_id: None,
                    size_in_bits: 8,
                    fields: alloc::vec![ReportField::Variable(absolute_field(GENERIC_DESKTOP_X, 0..8, 255))],
                },
                hidparser::Report {
                    report_id: None,
                    size_in_bits: 8,
                    fields: alloc::vec![ReportField::Variable(absolute_field(GENERIC_DESKTOP_Y, 0..8, 255))],
                },
            ],
            output_reports: alloc::vec![],
            bad_input_reports: alloc::vec![],
            bad_output_reports: alloc::vec![],
            features: alloc::vec![],
            bad_features: alloc::vec![],
            collections: alloc::vec![],
        };
        assert_eq!(processor.process_descriptor(descriptor), Err(EfiError::DeviceError));
    }

    #[test]
    fn process_descriptor_ignores_array_fields() {
        let mut processor = PointerProcessor::new();
        let descriptor = ReportDescriptor {
            input_reports: alloc::vec![hidparser::Report {
                report_id: None,
                size_in_bits: 8,
                fields: alloc::vec![ReportField::Array(hidparser::ArrayField { bits: 0..8, ..Default::default() })],
            }],
            output_reports: alloc::vec![],
            bad_input_reports: alloc::vec![],
            bad_output_reports: alloc::vec![],
            features: alloc::vec![],
            bad_features: alloc::vec![],
            collections: alloc::vec![],
        };
        // No relevant variable fields → UNSUPPORTED
        assert_eq!(processor.process_descriptor(descriptor), Err(EfiError::Unsupported));
    }

    #[test]
    fn process_descriptor_with_button_and_switch_fields() {
        let mut processor = PointerProcessor::new();
        let fields = alloc::vec![
            ReportField::Variable(absolute_field(GENERIC_DESKTOP_X, 0..8, 255)),
            ReportField::Variable(absolute_field(BUTTON_MIN, 8..9, 1)),
            ReportField::Variable(absolute_field(DIGITIZER_SWITCH_MIN, 9..10, 1)),
        ];
        let descriptor = descriptor_with_fields(fields, 10);
        assert_eq!(processor.process_descriptor(descriptor), Ok(()));
        assert!(processor.supported_usages.contains(&Usage::from(BUTTON_MIN)));
        assert!(processor.supported_usages.contains(&Usage::from(DIGITIZER_SWITCH_MIN)));
    }

    // --- process_report tests ---

    #[test]
    fn process_report_empty_report_is_no_op() {
        let mut processor = PointerProcessor::new();
        let fields = alloc::vec![ReportField::Variable(absolute_field(GENERIC_DESKTOP_X, 0..8, 255))];
        let descriptor = descriptor_with_fields(fields, 8);
        processor.process_descriptor(descriptor).unwrap();

        processor.process_report(&[]);
        assert!(!processor.state_changed);
    }

    #[test]
    fn process_report_updates_pointer_state() {
        let mut processor = PointerProcessor::new();
        let fields = alloc::vec![
            ReportField::Variable(absolute_field(GENERIC_DESKTOP_X, 0..8, 255)),
            ReportField::Variable(absolute_field(GENERIC_DESKTOP_Y, 8..16, 255)),
            ReportField::Variable(absolute_field(BUTTON_MIN, 16..17, 1)),
            ReportField::Variable(absolute_field(DIGITIZER_SWITCH_MIN + 1, 17..18, 1)),
        ];
        let descriptor = descriptor_with_fields(fields, 18);
        processor.process_descriptor(descriptor).unwrap();

        processor.process_report(&[128, 64, 3]);
        assert!(processor.state_changed);
        assert_ne!(processor.current_state.current_x, CENTER);
        assert_eq!(processor.current_state.active_buttons, 3);

        processor.state_changed = false;
        processor.process_report(&[128, 64, 0]);
        assert_eq!(processor.current_state.active_buttons, 0);
        assert!(processor.state_changed);
    }

    #[test]
    fn process_report_latches_changes_across_fields_and_reports() {
        let mut processor = PointerProcessor::new();
        processor
            .process_descriptor(descriptor_with_fields(
                alloc::vec![
                    ReportField::Variable(absolute_field(GENERIC_DESKTOP_X, 0..8, 255)),
                    ReportField::Variable(absolute_field(GENERIC_DESKTOP_X, 8..16, 255)),
                ],
                16,
            ))
            .unwrap();
        processor.current_state.current_x = 0;

        processor.process_report(&[255, 0]);
        assert_eq!(processor.current_state.current_x, 0);
        assert!(processor.state_changed);

        processor.process_report(&[0, 0]);
        assert!(processor.state_changed);
    }

    #[test]
    fn process_report_unregistered_report_id_is_ignored() {
        let report_id = hidparser::report_data_types::ReportId::from(&[0x01][..]);
        let mut processor = PointerProcessor::new();
        let descriptor = ReportDescriptor {
            input_reports: alloc::vec![hidparser::Report {
                report_id: Some(report_id),
                size_in_bits: 8,
                fields: alloc::vec![ReportField::Variable(absolute_field(GENERIC_DESKTOP_X, 0..8, 255))],
            }],
            output_reports: alloc::vec![],
            bad_input_reports: alloc::vec![],
            bad_output_reports: alloc::vec![],
            features: alloc::vec![],
            bad_features: alloc::vec![],
            collections: alloc::vec![],
        };
        processor.process_descriptor(descriptor).unwrap();

        // Report with wrong report ID (0x02)
        processor.process_report(&[0x02, 128]);
        assert!(!processor.state_changed);
    }

    #[test]
    fn process_report_report_length_mismatch_still_processes() {
        let mut processor = PointerProcessor::new();
        let fields = alloc::vec![ReportField::Variable(absolute_field(GENERIC_DESKTOP_X, 0..8, 255))];
        let descriptor = descriptor_with_fields(fields, 8);
        processor.process_descriptor(descriptor).unwrap();

        // Send 2 bytes when only 1 expected — should still process
        processor.process_report(&[128, 0]);
        assert!(processor.state_changed);
    }

    #[test]
    fn process_report_contact_count_limits_axis_updates() {
        let mut processor = PointerProcessor::new();
        // Two X fields and a contact count field
        let fields = alloc::vec![
            ReportField::Variable(absolute_field(DIGITIZER_CONTACT_COUNT, 0..8, 255)),
            ReportField::Variable(absolute_field(GENERIC_DESKTOP_X, 8..16, 255)),
            ReportField::Variable(absolute_field(GENERIC_DESKTOP_X, 16..24, 255)),
        ];
        let descriptor = descriptor_with_fields(fields, 24);
        processor.process_descriptor(descriptor).unwrap();

        // Contact count = 1 → only first X field should be processed
        processor.process_report(&[1, 200, 50]);
        assert!(processor.state_changed);
        assert_eq!(processor.current_state.current_x, AXIS_RESOLUTION * 200 / 255);

        processor.process_report(&[0, 50, 250]);
        assert_eq!(processor.current_state.current_x, AXIS_RESOLUTION * 200 / 255);

        processor.process_report(&[2, 50, 250]);
        assert_eq!(processor.current_state.current_x, AXIS_RESOLUTION * 250 / 255);
    }

    #[test]
    fn process_report_with_report_id_strips_id_byte() {
        let report_id = hidparser::report_data_types::ReportId::from(&[0x01][..]);
        let mut processor = PointerProcessor::new();
        let descriptor = ReportDescriptor {
            input_reports: alloc::vec![hidparser::Report {
                report_id: Some(report_id),
                size_in_bits: 8,
                fields: alloc::vec![ReportField::Variable(absolute_field(GENERIC_DESKTOP_X, 0..8, 255))],
            }],
            output_reports: alloc::vec![],
            bad_input_reports: alloc::vec![],
            bad_output_reports: alloc::vec![],
            features: alloc::vec![],
            bad_features: alloc::vec![],
            collections: alloc::vec![],
        };
        processor.process_descriptor(descriptor).unwrap();

        // Report with correct report ID (0x01) + data
        processor.process_report(&[0x01, 200]);
        assert!(processor.state_changed);
    }

    #[test]
    fn process_report_with_report_id_and_empty_data_is_no_op() {
        let report_id = hidparser::report_data_types::ReportId::from(&[0x01][..]);
        let mut processor = PointerProcessor::new();
        let descriptor = ReportDescriptor {
            input_reports: alloc::vec![hidparser::Report {
                report_id: Some(report_id),
                size_in_bits: 8,
                fields: alloc::vec![ReportField::Variable(absolute_field(GENERIC_DESKTOP_X, 0..8, 255))],
            }],
            output_reports: alloc::vec![],
            bad_input_reports: alloc::vec![],
            bad_output_reports: alloc::vec![],
            features: alloc::vec![],
            bad_features: alloc::vec![],
            collections: alloc::vec![],
        };
        processor.process_descriptor(descriptor).unwrap();

        // Only report ID byte, no data
        processor.process_report(&[0x01]);
        assert!(!processor.state_changed);
    }

    #[test]
    fn axis_handler_ignores_unknown_usage() {
        let mut state = PointerProcessor::new();
        // Usage that's not X, Y, Z, or Wheel
        let field = absolute_field(0x00010099, 0..8, 255);
        assert!(!PointerProcessor::axis_handler(&mut state.current_state, &field, &[128]));
    }

    #[test]
    fn axis_handler_wheel_updates_z() {
        let mut state = PointerProcessor::new();
        let field = relative_field(GENERIC_DESKTOP_WHEEL, 0..8, -127, 127);
        assert!(PointerProcessor::axis_handler(&mut state.current_state, &field, &[5]));
        assert_eq!(state.current_state.current_z, 5);
    }

    #[test]
    fn button_handler_digitizer_switch_sets_bit() {
        let mut state = PointerProcessor::new();
        let field = absolute_field(DIGITIZER_SWITCH_MIN, 0..1, 1);
        assert!(PointerProcessor::button_handler(&mut state.current_state, &field, &[0x01]));
        assert_eq!(state.current_state.active_buttons, 1);
    }

    #[test]
    fn button_handler_ignores_unknown_usage() {
        let mut state = PointerProcessor::new();
        let field = absolute_field(0x00990001, 0..1, 1);
        assert!(!PointerProcessor::button_handler(&mut state.current_state, &field, &[0x01]));
    }

    #[test]
    fn button_handler_shift_exceeding_u32_bits_is_ignored() {
        let mut state = PointerProcessor::new();
        // BUTTON_MAX has a shift of BUTTON_MAX - BUTTON_MIN which could be large
        let field = absolute_field(BUTTON_MIN + 33, 0..1, 1);
        assert!(!PointerProcessor::button_handler(&mut state.current_state, &field, &[0x01]));
    }
}
