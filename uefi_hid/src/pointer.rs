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
mod fallback;
mod finger;
mod input_mode;
mod mouse;
mod touchpad;
mod touchscreen;

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use core::ptr::NonNull;

use r_efi::protocols;

use hidparser::{
    CollectionId, FieldAccessError, ReportField, VariableField,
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
    HidServices, UefiHidConfig,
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
const DIGITIZER_TIP_SWITCH: u32 = DIGITIZER_SWITCH_MIN;
const DIGITIZER_FINGER: u32 = 0x000d0022;
const DIGITIZER_CONTACT_IDENTIFIER: u32 = 0x000d0051;
const DIGITIZER_CONTACT_COUNT: u32 = 0x000d0054;
const DIGITIZER_SCAN_TIME: u32 = 0x000d0056;

// Number of points on the Z axis; X/Y resolution is configured through `UefiHidConfig`.
const Z_AXIS_RESOLUTION: u64 = 1024;

#[cfg(test)]
const DEFAULT_AXIS_RESOLUTION: u64 = UefiHidConfig::DEFAULT_POINTER_AXIS_RESOLUTION as u64;
#[cfg(test)]
const CENTER: u64 = DEFAULT_AXIS_RESOLUTION / 2;

// Maximum X/Y coordinates produced by this implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AxisResolution {
    pub(crate) x: u64,
    pub(crate) y: u64,
}

impl From<&UefiHidConfig> for AxisResolution {
    fn from(config: &UefiHidConfig) -> Self {
        Self { x: config.pointer_x_resolution.into(), y: config.pointer_y_resolution.into() }
    }
}

impl Default for AxisResolution {
    fn default() -> Self {
        Self::from(&UefiHidConfig::default())
    }
}

/// Mutable pointer state updated during report processing.
#[derive(Debug)]
pub(crate) struct CursorState {
    pub(crate) state_changed: bool,
    pub(crate) current_state: protocols::absolute_pointer::State,
    pub(crate) resolution: AxisResolution,
}

impl CursorState {
    // Creates a new CursorState with the default resolution.
    #[cfg(test)]
    fn new() -> Self {
        Self::with_resolution(AxisResolution::default())
    }

    // Creates a new CursorState centered within the given resolution.
    fn with_resolution(resolution: AxisResolution) -> Self {
        let mut state = Self { state_changed: false, current_state: Default::default(), resolution };
        state.reset();
        state
    }

    /// Resets the pointer state to the default values.
    pub(crate) fn reset(&mut self) {
        self.current_state = Default::default();
        self.current_state.current_x = self.resolution.x / 2;
        self.current_state.current_y = self.resolution.y / 2;
        self.state_changed = false;
    }

    // Helper routine that handles projecting relative and absolute axis reports onto the absolute axis range
    // `0..=max` that this driver produces.
    fn resolve_axis(current_value: u64, field: &VariableField, value: i64, max: u64) -> Option<u64> {
        let max = i128::from(max);
        let new_value = if field.attributes.relative {
            i128::from(current_value) + i128::from(value)
        } else {
            let offset = i128::from(value) - i128::from(i32::from(field.logical_minimum));
            offset * max / i128::from(field.field_range()?)
        };
        Some(new_value.clamp(0, max) as u64)
    }

    // Updates the axis value from the given report field.
    fn axis_handler(&mut self, field: &VariableField, value: i64) {
        let (current_value, max) = match field.usage.into() {
            GENERIC_DESKTOP_X => (&mut self.current_state.current_x, self.resolution.x),
            GENERIC_DESKTOP_Y => (&mut self.current_state.current_y, self.resolution.y),
            GENERIC_DESKTOP_Z | GENERIC_DESKTOP_WHEEL => (&mut self.current_state.current_z, Z_AXIS_RESOLUTION),
            _ => return,
        };
        if let Some(new_value) = Self::resolve_axis(*current_value, field, value, max)
            && *current_value != new_value
        {
            *current_value = new_value;
            self.state_changed = true;
        }
    }

    fn apply_buttons(&mut self, buttons: u32) {
        if buttons != self.current_state.active_buttons {
            self.current_state.active_buttons = buttons;
            self.state_changed = true;
        }
    }
}

/// Pointer processing and protocol state protected by the handler's single TPL_NOTIFY mutex.
pub(crate) struct PointerContext {
    pub(crate) processor: PointerProcessor,
    pub(crate) cursor_state: CursorState,
    absolute_pointer: Option<NonNull<AbsolutePointerFfi>>,
}

impl PointerContext {
    fn new(processor: PointerProcessor, resolution: AxisResolution) -> Self {
        Self { processor, cursor_state: CursorState::with_resolution(resolution), absolute_pointer: None }
    }

    fn process_report(&mut self, report: &[u8]) {
        self.processor.process_report(report, &mut self.cursor_state);
    }

    pub(crate) fn reset(&mut self) {
        self.processor.reset(&mut self.cursor_state);
    }
}

enum ReportHandler {
    Axis,
    Button,
    ContactCount,
    ContactIdentifier,
    ScanTime,
}

// Maps a given HID report field to a routine that handles input from it.
struct PointerInputFieldHandler {
    field: VariableField,
    report_handler: ReportHandler,
}

struct PointerInputSource {
    fields: Vec<PointerInputFieldHandler>,
    fingers: Vec<finger::FingerInputCollection>,
}

enum PointerTlcHandler {
    Fallback(fallback::FallbackHandler),
    Mouse(mouse::MouseHandler),
    Touchscreen(touchscreen::TouchscreenHandler),
    Touchpad(touchpad::TouchpadHandler),
}

impl PointerTlcHandler {
    fn merge(&mut self, other: Self) {
        match (self, other) {
            (Self::Fallback(handler), Self::Fallback(other)) => handler.merge(other),
            (Self::Mouse(handler), Self::Mouse(other)) => handler.merge(other),
            (Self::Touchscreen(handler), Self::Touchscreen(other)) => handler.merge(other),
            (Self::Touchpad(handler), Self::Touchpad(other)) => handler.merge(other),
            _ => unreachable!("a collection has one top-level application kind"),
        }
    }

    #[cfg(test)]
    fn source_mut(&mut self, report_id: Option<ReportId>) -> Option<&mut PointerInputSource> {
        match self {
            Self::Touchscreen(handler) => handler.source_mut(report_id),
            Self::Touchpad(handler) => handler.source_mut(report_id),
            Self::Fallback(_) | Self::Mouse(_) => None,
        }
    }

    fn process(
        &mut self,
        report_id: Option<ReportId>,
        report: &[u8],
        state: &mut CursorState,
    ) -> Result<(), FieldAccessError> {
        match self {
            Self::Mouse(handler) => handler.process(report_id, report, state),
            Self::Touchscreen(handler) => handler.process(report_id, report, state),
            Self::Touchpad(handler) => handler.process(report_id, report, state),
            Self::Fallback(handler) => handler.process(report_id, report, state),
        }
    }

    fn active_buttons(&self) -> u32 {
        match self {
            Self::Mouse(handler) => handler.active_buttons(),
            Self::Touchscreen(handler) => handler.active_buttons(),
            Self::Touchpad(handler) => handler.active_buttons(),
            Self::Fallback(handler) => handler.active_buttons(),
        }
    }

    fn reset(&mut self) {
        match self {
            Self::Mouse(handler) => handler.reset(),
            Self::Touchscreen(handler) => handler.reset(),
            Self::Touchpad(handler) => handler.reset(),
            Self::Fallback(handler) => handler.reset(),
        }
    }
}

// Core pointer data processing logic, independent of UEFI boot services.
pub(crate) struct PointerProcessor {
    input_reports: BTreeMap<Option<ReportId>, BTreeSet<Option<CollectionId>>>,
    handlers: BTreeMap<Option<CollectionId>, PointerTlcHandler>,
    pub(crate) advertised_usages: BTreeSet<Usage>,
    report_id_present: bool,
}

impl PointerProcessor {
    // Creates a new processor with empty report maps.
    fn new() -> Self {
        Self {
            input_reports: BTreeMap::new(),
            handlers: BTreeMap::new(),
            advertised_usages: BTreeSet::new(),
            report_id_present: false,
        }
    }

    fn register_source<'a>(
        &mut self,
        kind: CollectionKind,
        collection_id: Option<CollectionId>,
        report_id: Option<ReportId>,
        fields: impl IntoIterator<Item = &'a ReportField>,
    ) {
        let handler = match kind {
            CollectionKind::Mouse => mouse::MouseHandler::register(report_id, fields, &mut self.advertised_usages)
                .map(PointerTlcHandler::Mouse),
            CollectionKind::Touchscreen => {
                touchscreen::TouchscreenHandler::register(report_id, fields, &mut self.advertised_usages)
                    .map(PointerTlcHandler::Touchscreen)
            }
            CollectionKind::Touchpad => {
                touchpad::TouchpadHandler::register(report_id, fields, &mut self.advertised_usages)
                    .map(PointerTlcHandler::Touchpad)
            }
            CollectionKind::Keyboard | CollectionKind::Other => {
                fallback::FallbackHandler::register(report_id, fields, &mut self.advertised_usages)
                    .map(PointerTlcHandler::Fallback)
            }
        };
        if let Some(handler) = handler {
            self.input_reports.entry(report_id).or_default().insert(collection_id);
            if let Some(existing) = self.handlers.get_mut(&collection_id) {
                existing.merge(handler);
            } else {
                self.handlers.insert(collection_id, handler);
            }
            if matches!(kind, CollectionKind::Keyboard | CollectionKind::Other) {
                log::info!(
                    "Using fallback pointer handler for collection {:?}, report ID {:?}",
                    collection_id,
                    report_id
                );
            }
        }
    }

    // Compiles borrowed collection plans into owned pointer-specific decoding metadata.
    fn process_routing(&mut self, routing: &DescriptorRouting<'_>) -> Result<(), EfiError> {
        self.report_id_present = routing.application_input_reports.keys().any(|(_, id)| id.is_some());
        if self.report_id_present && routing.application_input_reports.keys().any(|(_, id)| id.is_none()) {
            return Err(EfiError::DeviceError);
        }
        for (&(collection_id, report_id), plan) in &routing.application_input_reports {
            self.register_source(plan.kind, Some(collection_id), report_id, plan.fields.iter().copied());
        }
        if self.input_reports.is_empty() {
            return Err(EfiError::Unsupported);
        }
        log::trace!(
            "pointer::process_routing: {:?} usable report(s) with {:?} advertised usage(s)",
            self.input_reports.len(),
            self.advertised_usages.len(),
        );
        Ok(())
    }

    // Processes an incoming HID report and updates pointer state.
    fn process_report(&mut self, report: &[u8], state: &mut CursorState) {
        if report.is_empty() {
            return;
        }

        log::trace!("pointer::process_report: {:?} bytes", report.len());

        let (report_id, report) = match self.report_id_present {
            true => (Some(ReportId::from(&report[0..1])), &report[1..]),
            false => (None, &report[0..]),
        };

        let Some(collections) = self.input_reports.get(&report_id) else {
            return;
        };
        for &collection_id in collections {
            let Some(handler) = self.handlers.get_mut(&collection_id) else { continue };
            if let Err(error) = handler.process(report_id, report, state) {
                log::trace!(
                    "receive_report: discarding collection {:?} from report_id {:?} with invalid field: {:?}",
                    collection_id,
                    report_id,
                    error
                );
            }
        }
        let buttons = self.handlers.values().fold(0, |buttons, handler| buttons | handler.active_buttons());
        state.apply_buttons(buttons);
    }

    fn reset(&mut self, state: &mut CursorState) {
        for handler in self.handlers.values_mut() {
            handler.reset();
        }
        state.reset();
    }
}

fn button_field_value(field: &VariableField, value: Option<i64>) -> Option<(u32, u32)> {
    let usage = u32::from(field.usage);
    let shift = match usage {
        BUTTON_MIN..=BUTTON_MAX => usage - BUTTON_MIN,
        DIGITIZER_SWITCH_MIN..=DIGITIZER_SWITCH_MAX => usage - DIGITIZER_SWITCH_MIN,
        _ => return None,
    };
    if shift >= u32::BITS {
        return None;
    }
    let value = value?;
    let mask = 1u32 << shift;
    Some((mask, if value != 0 { mask } else { 0 }))
}

/// Pointer HID handler that processes reports and produces UEFI AbsolutePointer state.
///
/// Protocol entry points and report delivery borrow the ControllerDriver-owned handler through controller state.
/// The processor, input data, and protocol state are protected together at TPL_NOTIFY.
/// Only shared references are formed after publication, and the mutex is released before protocol or event services.
pub struct PointerHidHandler {
    services: HidServices,
    pub(crate) state: TplMutex<PointerContext, Service<dyn TplServices>>,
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
        hid_io: &dyn HidIo,
        routing: &DescriptorRouting<'_>,
        controller_ref: ControllerStateRef<crate::hid::HidDriver>,
        config: &UefiHidConfig,
    ) -> Result<Box<Self>, EfiError> {
        let resolution = AxisResolution::from(config);
        let mut processor = PointerProcessor::new();
        processor.process_routing(routing)?;
        input_mode::apply(routing, hid_io, config.touchpad_mode);

        let handler = Box::new(Self {
            state: TplMutex::new(services.tpl, Tpl::NOTIFY, PointerContext::new(processor, resolution)),
            services,
        });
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
        let state = self.state.checked_lock()?;
        Ok(AbsolutePointerFfi::initialize_mode(&state.processor, state.cursor_state.resolution))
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
            Ok(mut state) => state.process_report(report),
            Err(error) => log::error!("pointer::receive_report: cannot lock pointer state: {error}"),
        }
    }
    fn shutdown(&self, controller: Handle) -> Result<(), EfiError> {
        self.uninstall_protocol_interface(controller)
    }
}

#[cfg(test)]
mod test {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use hidparser::{
        VariableField,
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
                state: TplMutex::new(
                    services.tpl,
                    Tpl::NOTIFY,
                    PointerContext::new(processor, AxisResolution::default()),
                ),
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

    fn processor_from_descriptor(bytes: &[u8]) -> Result<PointerProcessor, efi::Status> {
        let descriptor = hidparser::parse_report_descriptor(bytes).map_err(|_| efi::Status::DEVICE_ERROR)?;
        let routing = DescriptorRouting::new(&descriptor);
        let mut processor = PointerProcessor::new();
        processor.process_routing(&routing)?;
        Ok(processor)
    }

    fn fallback_only_processor(
        application: &[u8],
        field_page: u8,
        field_usage: u8,
        logical_minimum: u8,
        logical_maximum: u8,
        input_flags: u8,
    ) -> PointerProcessor {
        let mut descriptor = application.to_vec();
        descriptor.extend_from_slice(&[
            0xa1,
            0x01, // COLLECTION (Application)
            0x85,
            0x01, //   REPORT_ID (1)
            0x75,
            0x08, //   REPORT_SIZE (8)
            0x95,
            0x01, //   REPORT_COUNT (1)
            0x15,
            logical_minimum,
            0x25,
            logical_maximum,
            0x05,
            field_page,
            0x09,
            field_usage,
            0x81,
            input_flags,
            0xc0, // END_COLLECTION
        ]);
        processor_from_descriptor(&descriptor).unwrap()
    }

    fn composite_processor() -> PointerProcessor {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x75, 0x08,       // REPORT_SIZE (8)
            0x95, 0x01,       // REPORT_COUNT (1)
            0x15, 0x00,       // LOGICAL_MINIMUM (0)
            0x26, 0xff, 0x00, // LOGICAL_MAXIMUM (255)
            0x05, 0x01,       // USAGE_PAGE (Generic Desktop)
            0x09, 0x02,       // USAGE (Mouse)
            0xa1, 0x01,       // COLLECTION (Application)
            0x85, 0x01,       //   REPORT_ID (1)
            0x15, 0x81,       //   LOGICAL_MINIMUM (-127)
            0x25, 0x7f,       //   LOGICAL_MAXIMUM (127)
            0x09, 0x30,       //   USAGE (X)
            0x81, 0x06,       //   INPUT (Data,Var,Rel)
            0x15, 0x00,       //   LOGICAL_MINIMUM (0)
            0x25, 0x01,       //   LOGICAL_MAXIMUM (1)
            0x05, 0x09,       //   USAGE_PAGE (Button)
            0x09, 0x01,       //   USAGE (Button 1)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x85, 0x03,       //   REPORT_ID (3)
            0x09, 0x02,       //   USAGE (Button 2)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
            0x05, 0x0d,       // USAGE_PAGE (Digitizers)
            0x09, 0x04,       // USAGE (Touch Screen)
            0xa1, 0x01,       // COLLECTION (Application)
            0x85, 0x01,       //   REPORT_ID (1)
            0x26, 0xff, 0x00, //   LOGICAL_MAXIMUM (255)
            0x09, 0x54,       //   USAGE (Contact Count)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x05, 0x01,       //   USAGE_PAGE (Generic Desktop)
            0x09, 0x30,       //   USAGE (X)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x05, 0x0d,       //   USAGE_PAGE (Digitizers)
            0x25, 0x01,       //   LOGICAL_MAXIMUM (1)
            0x09, 0x42,       //   USAGE (Tip Switch)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
            0x05, 0x0d,       // USAGE_PAGE (Digitizers)
            0x09, 0x05,       // USAGE (Touch Pad)
            0xa1, 0x01,       // COLLECTION (Application)
            0x85, 0x02,       //   REPORT_ID (2)
            0x26, 0xff, 0x00, //   LOGICAL_MAXIMUM (255)
            0x05, 0x01,       //   USAGE_PAGE (Generic Desktop)
            0x09, 0x30,       //   USAGE (X)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x05, 0x09,       //   USAGE_PAGE (Button)
            0x25, 0x01,       //   LOGICAL_MAXIMUM (1)
            0x09, 0x01,       //   USAGE (Button 1)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
        ];
        let descriptor = hidparser::parse_report_descriptor(DESCRIPTOR).unwrap();
        let routing = DescriptorRouting::new(&descriptor);
        let mut processor = PointerProcessor::new();
        processor.process_routing(&routing).unwrap();
        processor
    }

    #[test]
    fn fallback_handles_pointer_fields_in_keyboard_and_unclassified_collections() {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x05, 0x01,       // USAGE_PAGE (Generic Desktop)
            0x09, 0x06,       // USAGE (Keyboard)
            0xa1, 0x01,       // COLLECTION (Application)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x01,       //   REPORT_COUNT (1)
            0x15, 0x81,       //   LOGICAL_MINIMUM (-127)
            0x25, 0x7f,       //   LOGICAL_MAXIMUM (127)
            0x09, 0x30,       //   USAGE (X)
            0x81, 0x06,       //   INPUT (Data,Var,Rel)
            0x05, 0x09,       //   USAGE_PAGE (Button)
            0x15, 0x00,       //   LOGICAL_MINIMUM (0)
            0x25, 0x01,       //   LOGICAL_MAXIMUM (1)
            0x09, 0x01,       //   USAGE (Button 1)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
            0x06, 0x00, 0xff, // USAGE_PAGE (Vendor Defined 0xff00)
            0x09, 0x01,       // USAGE (Vendor Usage 1)
            0xa1, 0x01,       // COLLECTION (Application)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x01,       //   REPORT_COUNT (1)
            0x15, 0x81,       //   LOGICAL_MINIMUM (-127)
            0x25, 0x7f,       //   LOGICAL_MAXIMUM (127)
            0x05, 0x01,       //   USAGE_PAGE (Generic Desktop)
            0x09, 0x31,       //   USAGE (Y)
            0x81, 0x06,       //   INPUT (Data,Var,Rel)
            0x05, 0x0d,       //   USAGE_PAGE (Digitizers)
            0x15, 0x00,       //   LOGICAL_MINIMUM (0)
            0x25, 0x01,       //   LOGICAL_MAXIMUM (1)
            0x09, 0x42,       //   USAGE (Tip Switch)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
        ];
        let mut processor = processor_from_descriptor(DESCRIPTOR).unwrap();
        assert!(processor.advertised_usages.contains(&Usage::from(GENERIC_DESKTOP_X)));
        assert!(processor.advertised_usages.contains(&Usage::from(GENERIC_DESKTOP_Y)));
        assert!(processor.advertised_usages.contains(&Usage::from(BUTTON_MIN)));
        assert!(!processor.advertised_usages.contains(&Usage::from(DIGITIZER_TIP_SWITCH)));

        let mut state = CursorState::new();
        processor.process_report(&[5, 1, 253, 1], &mut state);
        assert_eq!(state.current_state.current_x, CENTER + 5);
        assert_eq!(state.current_state.current_y, CENTER - 3);
        assert_eq!(state.current_state.active_buttons, 1);
    }

    #[test]
    fn fallback_handles_z_only_wheel_only_and_button_only_descriptors() {
        const KEYBOARD_APPLICATION: &[u8] = &[0x05, 0x01, 0x09, 0x06]; // Keyboard
        const VENDOR_APPLICATION: &[u8] = &[0x06, 0x00, 0xff, 0x09, 0x01]; // Vendor-defined

        let cases = [
            (fallback_only_processor(KEYBOARD_APPLICATION, 0x01, 0x32, 0x00, 0x7f, 0x02), GENERIC_DESKTOP_Z, [1, 127]),
            (fallback_only_processor(VENDOR_APPLICATION, 0x01, 0x38, 0x81, 0x7f, 0x06), GENERIC_DESKTOP_WHEEL, [1, 5]),
            (fallback_only_processor(VENDOR_APPLICATION, 0x09, 0x01, 0x00, 0x01, 0x02), BUTTON_MIN, [1, 1]),
        ];

        for (mut processor, usage, report) in cases {
            assert_eq!(processor.advertised_usages, BTreeSet::from([Usage::from(usage)]));
            assert!(matches!(processor.handlers.values().next(), Some(PointerTlcHandler::Fallback(_))));
            assert_eq!(processor.handlers.len(), 1);

            let mut state = CursorState::new();
            processor.process_report(&report, &mut state);
            match usage {
                GENERIC_DESKTOP_Z => assert_eq!(state.current_state.current_z, Z_AXIS_RESOLUTION),
                GENERIC_DESKTOP_WHEEL => assert_eq!(state.current_state.current_z, 5),
                BUTTON_MIN => assert_eq!(state.current_state.active_buttons, 1),
                _ => unreachable!(),
            }
            assert!(state.state_changed);
        }
    }

    fn touchscreen_processor() -> PointerProcessor {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x05, 0x0d,       // USAGE_PAGE (Digitizers)
            0x09, 0x04,       // USAGE (Touch Screen)
            0xa1, 0x01,       // COLLECTION (Application)
            0x85, 0x01,       //   REPORT_ID (1)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x01,       //   REPORT_COUNT (1)
            0x15, 0x00,       //   LOGICAL_MINIMUM (0)
            0x26, 0xff, 0x00, //   LOGICAL_MAXIMUM (255)
            0x09, 0x54,       //   USAGE (Contact Count)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x09, 0x22,       //   USAGE (Finger)
            0xa1, 0x02,       //   COLLECTION (Logical)
            0x25, 0x01,       //     LOGICAL_MAXIMUM (1)
            0x09, 0x42,       //     USAGE (Tip Switch)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x26, 0xff, 0x00, //     LOGICAL_MAXIMUM (255)
            0x09, 0x51,       //     USAGE (Contact Identifier)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x05, 0x01,       //     USAGE_PAGE (Generic Desktop)
            0x09, 0x30,       //     USAGE (X)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x09, 0x31,       //     USAGE (Y)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0xc0,             //   END_COLLECTION
            0x05, 0x0d,       //   USAGE_PAGE (Digitizers)
            0x09, 0x22,       //   USAGE (Finger)
            0xa1, 0x02,       //   COLLECTION (Logical)
            0x25, 0x01,       //     LOGICAL_MAXIMUM (1)
            0x09, 0x42,       //     USAGE (Tip Switch)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x26, 0xff, 0x00, //     LOGICAL_MAXIMUM (255)
            0x09, 0x51,       //     USAGE (Contact Identifier)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x05, 0x01,       //     USAGE_PAGE (Generic Desktop)
            0x09, 0x30,       //     USAGE (X)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x09, 0x31,       //     USAGE (Y)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0xc0,             //   END_COLLECTION
            0xc0,             // END_COLLECTION
        ];
        processor_from_descriptor(DESCRIPTOR).unwrap()
    }

    fn touchpad_processor() -> PointerProcessor {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x05, 0x0d,       // USAGE_PAGE (Digitizers)
            0x09, 0x05,       // USAGE (Touch Pad)
            0xa1, 0x01,       // COLLECTION (Application)
            0x85, 0x01,       //   REPORT_ID (1)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x01,       //   REPORT_COUNT (1)
            0x15, 0x00,       //   LOGICAL_MINIMUM (0)
            0x26, 0xff, 0x00, //   LOGICAL_MAXIMUM (255)
            0x09, 0x54,       //   USAGE (Contact Count)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x09, 0x22,       //   USAGE (Finger)
            0xa1, 0x02,       //   COLLECTION (Logical)
            0x25, 0x01,       //     LOGICAL_MAXIMUM (1)
            0x09, 0x42,       //     USAGE (Tip Switch)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x25, 0x0a,       //     LOGICAL_MAXIMUM (10)
            0x09, 0x51,       //     USAGE (Contact Identifier)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x05, 0x01,       //     USAGE_PAGE (Generic Desktop)
            0x26, 0xff, 0x07, //     LOGICAL_MAXIMUM (2047)
            0x75, 0x10,       //     REPORT_SIZE (16)
            0x09, 0x30,       //     USAGE (X)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x09, 0x31,       //     USAGE (Y)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0xc0,             //   END_COLLECTION
            0x09, 0x30,       //   USAGE (X), outside Finger
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x05, 0x09,       //   USAGE_PAGE (Button)
            0x25, 0x01,       //   LOGICAL_MAXIMUM (1)
            0x75, 0x01,       //   REPORT_SIZE (1)
            0x09, 0x01,       //   USAGE (Button 1)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
        ];
        processor_from_descriptor(DESCRIPTOR).unwrap()
    }

    fn hybrid_descriptor(application_usage: u8, report_id: u8) -> Vec<u8> {
        #[rustfmt::skip]
        let descriptor = [
            0x05, 0x0d,       // USAGE_PAGE (Digitizers)
            0x09, application_usage,
            0xa1, 0x01,       // COLLECTION (Application)
            0x85, report_id,
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x01,       //   REPORT_COUNT (1)
            0x15, 0x00,       //   LOGICAL_MINIMUM (0)
            0x25, 0x0a,       //   LOGICAL_MAXIMUM (10)
            0x09, 0x54,       //   USAGE (Contact Count)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x09, 0x22,       //   USAGE (Finger)
            0xa1, 0x02,       //   COLLECTION (Logical)
            0x25, 0x01,       //     LOGICAL_MAXIMUM (1)
            0x09, 0x42,       //     USAGE (Tip Switch)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x25, 0x0a,       //     LOGICAL_MAXIMUM (10)
            0x09, 0x51,       //     USAGE (Contact Identifier)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x05, 0x01,       //     USAGE_PAGE (Generic Desktop)
            0x26, 0xff, 0x00, //     LOGICAL_MAXIMUM (255)
            0x09, 0x30,       //     USAGE (X)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x09, 0x31,       //     USAGE (Y)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0xc0,             //   END_COLLECTION
            0x05, 0x0d,       //   USAGE_PAGE (Digitizers)
            0x09, 0x56,       //   USAGE (Scan Time)
            0x75, 0x10,       //   REPORT_SIZE (16)
            0x27, 0xff, 0xff, 0x00, 0x00, // LOGICAL_MAXIMUM (65535)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x05, 0x09,       //   USAGE_PAGE (Button)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x25, 0x01,       //   LOGICAL_MAXIMUM (1)
            0x09, 0x01,       //   USAGE (Button 1)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x85, report_id + 1,
            0x09, 0x02,       //   USAGE (Button 2), separate report
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
        ];
        descriptor.to_vec()
    }

    #[test]
    fn hybrid_frames_keep_primary_contact_in_continuations() {
        for (application, expected_x, expected_y) in [(0x04, 265, 136), (0x05, CENTER + 8, CENTER + 8)] {
            let mut processor = processor_from_descriptor(&hybrid_descriptor(application, 1)).unwrap();
            assert!(!processor.advertised_usages.contains(&Usage::from(DIGITIZER_SCAN_TIME)));
            let mut state = CursorState::new();
            processor.process_report(&[1, 1, 1, 7, 64, 32, 1, 0, 0], &mut state);
            let prior_x = state.current_state.current_x;
            let prior_y = state.current_state.current_y;
            let prior_buttons = state.current_state.active_buttons;
            state.state_changed = false;

            // Contact 7, the primary, is now in the second packet of a three-contact frame.
            processor.process_report(&[1, 3, 1, 9, 180, 90, 2, 0, 1], &mut state);
            processor.process_report(&[1, 0, 1, 7, 66, 34, 2, 0, 1], &mut state);
            assert_eq!(state.current_state.current_x, prior_x);
            assert_eq!(state.current_state.current_y, prior_y);
            assert_eq!(state.current_state.active_buttons, prior_buttons);
            assert!(!state.state_changed);

            // A separate button report can update output without breaking frame assembly or tracking.
            processor.process_report(&[2, 1], &mut state);
            assert_eq!(state.current_state.active_buttons, prior_buttons | 2);
            state.state_changed = false;
            processor.process_report(&[1, 0, 1, 5, 200, 210, 2, 0, 1], &mut state);
            assert_eq!(state.current_state.current_x, expected_x);
            assert_eq!(state.current_state.current_y, expected_y);
            assert_eq!(state.current_state.active_buttons, 3);
            assert!(state.state_changed);
        }
    }

    #[test]
    fn touchscreen_hybrid_frames_switch_primary_only_after_complete_release_frame() {
        let mut processor = processor_from_descriptor(&hybrid_descriptor(0x04, 1)).unwrap();
        let mut state = CursorState::new();
        processor.process_report(&[1, 1, 1, 7, 64, 32, 1, 0, 0], &mut state);
        state.state_changed = false;
        processor.process_report(&[1, 2, 0, 7, 64, 32, 2, 0, 0], &mut state);
        assert_eq!(state.current_state.active_buttons, 1);
        assert!(!state.state_changed);
        processor.process_report(&[1, 0, 1, 9, 180, 90, 2, 0, 0], &mut state);
        assert_eq!(state.current_state.current_x, 722);
        assert_eq!(state.current_state.current_y, 361);
        assert_eq!(state.current_state.active_buttons, 1);

        state.state_changed = false;
        processor.process_report(&[1, 2, 0, 7, 64, 32, 3, 0, 0], &mut state);
        assert!(!state.state_changed);
        processor.process_report(&[1, 0, 0, 9, 180, 90, 3, 0, 0], &mut state);
        assert_eq!(state.current_state.active_buttons, 0);
        assert!(state.state_changed);
    }

    #[test]
    fn hybrid_frames_discard_pending_contacts_on_new_frame_scan_mismatch_and_reset() {
        for application in [0x04, 0x05] {
            let mut processor = processor_from_descriptor(&hybrid_descriptor(application, 1)).unwrap();
            let mut state = CursorState::new();
            processor.process_report(&[1, 2, 1, 7, 64, 32, 1, 0, 1], &mut state);
            processor.process_report(&[1, 1, 0, 9, 180, 90, 2, 0, 0], &mut state);
            assert_eq!(state.current_state.current_x, CENTER);
            assert_eq!(state.current_state.active_buttons, 0);
            assert!(!state.state_changed);

            processor.process_report(&[1, 2, 1, 7, 64, 32, 3, 0, 1], &mut state);
            processor.process_report(&[1, 0, 1, 9, 180, 90, 4, 0, 0], &mut state);
            assert_eq!(state.current_state.current_x, CENTER);
            assert_eq!(state.current_state.active_buttons, 0);
            assert!(!state.state_changed);

            // Even a later matching scan time cannot complete the discarded frame.
            processor.process_report(&[1, 0, 1, 9, 180, 90, 3, 0, 0], &mut state);
            assert!(!state.state_changed);
            processor.process_report(&[1, 2, 1, 7, 64, 32, 5, 0, 1], &mut state);
            processor.reset(&mut state);
            processor.process_report(&[1, 0, 1, 9, 180, 90, 5, 0, 0], &mut state);
            assert_eq!(state.current_state.current_x, CENTER);
            assert_eq!(state.current_state.active_buttons, 0);
            assert!(!state.state_changed);
            processor.process_report(&[1, 1, 1, 7, 66, 34, 6, 0, 1], &mut state);
            assert_eq!(state.current_state.current_x, if application == 0x04 { 265 } else { CENTER });
            assert_eq!(state.current_state.current_y, if application == 0x04 { 136 } else { CENTER });
        }
    }

    #[test]
    fn hybrid_frames_reject_invalid_continuations_without_output_changes() {
        for application in [0x04, 0x05] {
            for invalid in [&[1, 0, 1, 11, 66, 34, 2, 0, 0][..], &[1, 0, 1, 7, 66][..]] {
                let mut processor = processor_from_descriptor(&hybrid_descriptor(application, 1)).unwrap();
                let mut state = CursorState::new();
                processor.process_report(&[1, 1, 1, 7, 64, 32, 1, 0, 1], &mut state);
                let prior_x = state.current_state.current_x;
                let prior_y = state.current_state.current_y;
                state.state_changed = false;
                processor.process_report(&[1, 2, 1, 9, 180, 90, 2, 0, 0], &mut state);
                processor.process_report(invalid, &mut state);
                assert_eq!(state.current_state.current_x, prior_x);
                assert_eq!(state.current_state.current_y, prior_y);
                assert_eq!(state.current_state.active_buttons, 1);
                assert!(!state.state_changed);

                // The invalid packet discards only assembly, not the last applied primary/baseline.
                processor.process_report(&[1, 1, 1, 7, 66, 34, 3, 0, 1], &mut state);
                assert_eq!(state.current_state.current_x, if application == 0x04 { 265 } else { CENTER + 8 });
                assert_eq!(state.current_state.current_y, if application == 0x04 { 136 } else { CENTER + 8 });

                let prior_x = state.current_state.current_x;
                let prior_y = state.current_state.current_y;
                state.state_changed = false;
                processor.process_report(&[1, 2, 1, 9, 180, 90, 4, 0, 0], &mut state);
                processor.process_report(invalid, &mut state);
                processor.process_report(&[1, 0, 1, 7, 68, 36, 4, 0, 1], &mut state);
                assert_eq!(state.current_state.current_x, prior_x);
                assert_eq!(state.current_state.current_y, prior_y);
                assert!(!state.state_changed);
            }
        }
    }

    #[test]
    fn touchscreen_hybrid_final_packet_ignores_padding_without_scan_time() {
        let mut processor = touchscreen_processor();
        let mut state = CursorState::new();
        processor.process_report(&[1, 3, 0, 7, 64, 32, 0, 9, 180, 90], &mut state);
        assert!(!state.state_changed);
        // Only the first slot completes this three-contact frame; the second slot is padding.
        processor.process_report(&[1, 0, 0, 5, 100, 110, 1, 8, 200, 210], &mut state);
        assert_eq!(state.current_state.current_x, CENTER);
        assert_eq!(state.current_state.active_buttons, 0);
        assert!(!state.state_changed);
    }

    #[test]
    fn hybrid_frames_are_collection_local() {
        let mut descriptor = hybrid_descriptor(0x05, 1);
        descriptor.extend_from_slice(&hybrid_descriptor(0x04, 3));
        let mut processor = processor_from_descriptor(&descriptor).unwrap();
        let mut state = CursorState::new();
        processor.process_report(&[1, 2, 1, 9, 180, 90, 1, 0, 0], &mut state);
        processor.process_report(&[3, 2, 1, 7, 64, 32, 5, 0, 0], &mut state);
        assert!(!state.state_changed);
        processor.process_report(&[3, 0, 0, 9, 100, 110, 5, 0, 0], &mut state);
        assert_eq!(state.current_state.current_x, 257);
        assert_eq!(state.current_state.current_y, 128);
        assert_eq!(state.current_state.active_buttons, 1);

        state.state_changed = false;
        processor.process_report(&[1, 0, 1, 7, 64, 32, 1, 0, 0], &mut state);
        assert!(!state.state_changed);
        processor.process_report(&[1, 2, 1, 7, 200, 210, 2, 0, 0], &mut state);
        assert!(!state.state_changed);
        processor.process_report(&[1, 0, 1, 9, 182, 92, 2, 0, 0], &mut state);
        assert_eq!(state.current_state.current_x, 265);
        assert_eq!(state.current_state.current_y, 136);
        assert_eq!(state.current_state.active_buttons, 1);
    }

    #[test]
    fn routing_with_only_scan_time_returns_unsupported() {
        for application in [0x04, 0x05] {
            let descriptor = [
                0x05,
                0x0d,
                0x09,
                application,
                0xa1,
                0x01,
                0x75,
                0x10,
                0x95,
                0x01,
                0x15,
                0x00,
                0x26,
                0xff,
                0x7f,
                0x09,
                0x56,
                0x81,
                0x02,
                0xc0,
            ];
            assert_eq!(processor_from_descriptor(&descriptor).err(), Some(efi::Status::UNSUPPORTED));
        }
    }

    #[test]
    fn shared_report_keeps_contact_counts_and_buttons_collection_local() {
        let mut processor = composite_processor();
        let mut state = CursorState::new();

        // An idle touchscreen must not suppress the mouse fields in the same payload.
        processor.process_report(&[1, 6, 1, 0, 255, 0], &mut state);
        assert_eq!(state.current_state.current_x, CENTER + 6);
        assert_eq!(state.current_state.active_buttons, 1);

        // Mouse release and touchscreen press hand off the same output button without an output change.
        state.state_changed = false;
        processor.process_report(&[1, 0, 0, 1, 129, 1], &mut state);
        assert_eq!(state.current_state.current_x, 518);
        assert_eq!(state.current_state.active_buttons, 1);
        assert!(!state.state_changed);
        state.state_changed = false;
        processor.process_report(&[1, 0, 0, 1, 129, 1], &mut state);
        assert!(!state.state_changed);
    }

    #[test]
    fn touchscreen_keeps_primary_contact_by_identifier_across_slots() {
        let mut processor = touchscreen_processor();
        let mut state = CursorState::new();

        processor.process_report(&[1, 2, 1, 7, 64, 32, 1, 9, 192, 160], &mut state);
        assert_eq!(state.current_state.current_x, 257);
        assert_eq!(state.current_state.current_y, 128);
        state.state_changed = false;

        // Contact 7 moved from the first Finger collection to the second.
        processor.process_report(&[1, 2, 1, 9, 10, 20, 1, 7, 200, 210], &mut state);
        assert_eq!(state.current_state.current_x, 803);
        assert_eq!(state.current_state.current_y, 843);
        assert_eq!(state.current_state.active_buttons, 1);
        assert!(state.state_changed);

        // When the primary is released, choose the remaining active contact.
        processor.process_report(&[1, 1, 1, 9, 50, 60, 0, 7, 0, 0], &mut state);
        assert_eq!(state.current_state.current_x, 200);
        assert_eq!(state.current_state.current_y, 240);
        assert_eq!(state.current_state.active_buttons, 1);
    }

    #[test]
    fn touchscreen_without_contact_identifier_selects_first_active_contact() {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x05, 0x0d,       // USAGE_PAGE (Digitizers)
            0x09, 0x04,       // USAGE (Touch Screen)
            0xa1, 0x01,       // COLLECTION (Application)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x01,       //   REPORT_COUNT (1)
            0x15, 0x00,       //   LOGICAL_MINIMUM (0)
            0x09, 0x22,       //   USAGE (Finger)
            0xa1, 0x02,       //   COLLECTION (Logical)
            0x25, 0x01,       //     LOGICAL_MAXIMUM (1)
            0x09, 0x42,       //     USAGE (Tip Switch)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x26, 0xff, 0x00, //     LOGICAL_MAXIMUM (255)
            0x05, 0x01,       //     USAGE_PAGE (Generic Desktop)
            0x09, 0x30,       //     USAGE (X)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0xc0,             //   END_COLLECTION
            0x05, 0x0d,       //   USAGE_PAGE (Digitizers)
            0x09, 0x22,       //   USAGE (Finger)
            0xa1, 0x02,       //   COLLECTION (Logical)
            0x25, 0x01,       //     LOGICAL_MAXIMUM (1)
            0x09, 0x42,       //     USAGE (Tip Switch)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x26, 0xff, 0x00, //     LOGICAL_MAXIMUM (255)
            0x05, 0x01,       //     USAGE_PAGE (Generic Desktop)
            0x09, 0x30,       //     USAGE (X)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0xc0,             //   END_COLLECTION
            0xc0,             // END_COLLECTION
        ];
        let mut processor = processor_from_descriptor(DESCRIPTOR).unwrap();
        let mut state = CursorState::new();

        processor.process_report(&[0, 0, 1, 180], &mut state);
        assert_eq!(state.current_state.current_x, 722);

        // Without an identifier, the previously selected slot is not retained.
        processor.process_report(&[1, 64, 1, 180], &mut state);
        assert_eq!(state.current_state.current_x, 257);
    }

    #[test]
    fn touchscreen_uses_first_position_when_contact_reports_touch_and_center() {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x05, 0x0d,       // USAGE_PAGE (Digitizers)
            0x09, 0x04,       // USAGE (Touch Screen)
            0xa1, 0x01,       // COLLECTION (Application)
            0x85, 0x01,       //   REPORT_ID (1)
            0x09, 0x22,       //   USAGE (Finger)
            0xa1, 0x02,       //   COLLECTION (Logical)
            0x75, 0x08,       //     REPORT_SIZE (8)
            0x95, 0x01,       //     REPORT_COUNT (1)
            0x15, 0x00,       //     LOGICAL_MINIMUM (0)
            0x25, 0x01,       //     LOGICAL_MAXIMUM (1)
            0x09, 0x42,       //     USAGE (Tip Switch)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x26, 0xff, 0x00, //     LOGICAL_MAXIMUM (255)
            0x09, 0x51,       //     USAGE (Contact Identifier)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x05, 0x01,       //     USAGE_PAGE (Generic Desktop)
            0x95, 0x02,       //     REPORT_COUNT (2)
            0x09, 0x30,       //     USAGE (X)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x09, 0x31,       //     USAGE (Y)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x05, 0x0d,       //     USAGE_PAGE (Digitizers)
            0x09, 0x48,       //     USAGE (Width)
            0x09, 0x49,       //     USAGE (Height)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0xc0,             //   END_COLLECTION
            0x95, 0x01,       //   REPORT_COUNT (1)
            0x09, 0x54,       //   USAGE (Contact Count)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
        ];
        let mut processor = processor_from_descriptor(DESCRIPTOR).unwrap();
        let mut state = CursorState::new();

        processor.process_report(&[1, 1, 7, 64, 200, 32, 220, 8, 9, 1], &mut state);
        assert_eq!(state.current_state.current_x, 257);
        assert_eq!(state.current_state.current_y, 128);

        state.state_changed = false;
        processor.process_report(&[1, 1, 7, 64, 180, 32, 210, 8, 9, 1], &mut state);
        assert!(!state.state_changed);

        processor.process_report(&[1, 1, 7, 120, 180, 100, 210, 8, 9, 1], &mut state);
        assert_eq!(state.current_state.current_x, 481);
        assert_eq!(state.current_state.current_y, 401);
        assert!(state.state_changed);
    }

    #[test]
    fn touchpad_converts_primary_contact_motion_and_preserves_physical_buttons() {
        let mut processor = touchpad_processor();
        assert!(processor.advertised_usages.contains(&Usage::from(BUTTON_MIN)));
        assert!(!processor.advertised_usages.contains(&Usage::from(DIGITIZER_TIP_SWITCH)));
        assert!(!processor.advertised_usages.contains(&Usage::from(DIGITIZER_CONTACT_IDENTIFIER)));
        assert!(!processor.advertised_usages.contains(&Usage::from(DIGITIZER_CONTACT_COUNT)));
        let mut state = CursorState::new();

        // Establish a baseline; the tip switch alone is not a mouse button.
        processor.process_report(&[1, 1, 1, 7, 0xe8, 0x03, 0xe8, 0x03, 0xff, 0x07, 0], &mut state);
        assert_eq!(state.current_state.current_x, CENTER);
        assert_eq!(state.current_state.current_y, CENTER);
        assert_eq!(state.current_state.active_buttons, 0);
        assert!(!state.state_changed);

        // Scaling positions before subtracting allows small raw movements to cross output units.
        processor.process_report(&[1, 1, 1, 7, 0xe9, 0x03, 0xe9, 0x03, 0xff, 0x07, 0], &mut state);
        assert_eq!(state.current_state.current_x, CENTER);
        assert_eq!(state.current_state.current_y, CENTER);
        assert!(!state.state_changed);
        processor.process_report(&[1, 1, 1, 7, 0xea, 0x03, 0xea, 0x03, 0xff, 0x07, 1], &mut state);
        assert_eq!(state.current_state.current_x, CENTER + 1);
        assert_eq!(state.current_state.current_y, CENTER + 1);
        assert_eq!(state.current_state.active_buttons, 1);
        assert!(state.state_changed);

        // Reversing across a scaled position boundary immediately reverses the output movement.
        state.state_changed = false;
        processor.process_report(&[1, 1, 1, 7, 0xe9, 0x03, 0xe9, 0x03, 0xff, 0x07, 1], &mut state);
        assert_eq!(state.current_state.current_x, CENTER);
        assert!(state.state_changed);
        processor.process_report(&[1, 1, 1, 7, 0xe8, 0x03, 0xe8, 0x03, 0xff, 0x07, 1], &mut state);
        assert_eq!(state.current_state.current_x, CENTER);

        // A replacement contact establishes a fresh baseline rather than jumping to its position.
        state.state_changed = false;
        processor.process_report(&[1, 1, 1, 8, 0xdc, 0x05, 0xdc, 0x05, 0xff, 0x07, 1], &mut state);
        assert_eq!(state.current_state.current_x, CENTER);
        assert!(!state.state_changed);
        processor.process_report(&[1, 1, 1, 8, 0xde, 0x05, 0xde, 0x05, 0xff, 0x07, 1], &mut state);
        assert_eq!(state.current_state.current_x, CENTER + 1);

        // Lifting the finger clears its baseline and does not leave a button held.
        processor.process_report(&[1, 1, 0, 8, 0xde, 0x05, 0xde, 0x05, 0xff, 0x07, 0], &mut state);
        assert_eq!(state.current_state.active_buttons, 0);
        assert_eq!(state.current_state.current_x, CENTER + 1);
        state.state_changed = false;
        processor.process_report(&[1, 1, 1, 8, 0, 0, 0, 0, 0xff, 0x07, 0], &mut state);
        assert_eq!(state.current_state.current_x, CENTER + 1);
        assert!(!state.state_changed);
        processor.process_report(&[1, 0, 1, 8, 0xff, 0x07, 0xff, 0x07, 0xff, 0x07, 0], &mut state);
        processor.process_report(&[1, 1, 1, 8, 0, 0, 0, 0, 0xff, 0x07, 0], &mut state);
        assert_eq!(state.current_state.current_x, CENTER + 1);
        assert!(!state.state_changed);
    }

    #[test]
    fn touchpad_motion_uses_independent_xy_resolution() {
        let mut processor = touchpad_processor();
        let mut state = CursorState::with_resolution(AxisResolution { x: 2048, y: 512 });
        assert_eq!(state.current_state.current_x, 1024);
        assert_eq!(state.current_state.current_y, 256);

        // A two-unit raw movement on both 2047-unit axes moves X by two output units and Y by none.
        processor.process_report(&[1, 1, 1, 7, 0xe8, 0x03, 0xe8, 0x03, 0xff, 0x07, 0], &mut state);
        processor.process_report(&[1, 1, 1, 7, 0xea, 0x03, 0xea, 0x03, 0xff, 0x07, 0], &mut state);
        assert_eq!(state.current_state.current_x, 1026);
        assert_eq!(state.current_state.current_y, 256);

        // Motion clamps to each configured axis maximum.
        processor.process_report(&[1, 1, 1, 7, 0, 0, 0, 0, 0xff, 0x07, 0], &mut state);
        processor.process_report(&[1, 1, 1, 7, 0xff, 0x07, 0xff, 0x07, 0xff, 0x07, 0], &mut state);
        assert_eq!(state.current_state.current_x, 2048);
        assert_eq!(state.current_state.current_y, 512);

        processor.reset(&mut state);
        assert_eq!(state.current_state.current_x, 1024);
        assert_eq!(state.current_state.current_y, 256);
    }

    #[test]
    fn touchpad_rejects_invalid_and_short_reports_without_state_changes() {
        let mut processor = touchpad_processor();
        let mut state = CursorState::new();
        processor.process_report(&[1, 1, 1, 7, 0xe8, 0x03, 0xe8, 0x03, 0xff, 0x07, 0], &mut state);
        state.state_changed = false;

        // Contact ID 200 exceeds this field's logical maximum; the whole report, including its button, is rejected.
        processor.process_report(&[1, 1, 1, 200, 0xdc, 0x05, 0xdc, 0x05, 0xff, 0x07, 1], &mut state);
        assert_eq!(state.current_state.active_buttons, 0);
        assert!(!state.state_changed);

        // A truncated report is rejected without touching the baseline.
        processor.process_report(&[1, 1, 1, 7], &mut state);
        assert!(!state.state_changed);

        // Trailing bytes beyond the descriptor are ignored; motion continues from the last accepted frame.
        processor.process_report(&[1, 1, 1, 7, 0xea, 0x03, 0xea, 0x03, 0xff, 0x07, 0, 0xaa, 0xbb], &mut state);
        assert_eq!(state.current_state.current_x, CENTER + 1);
        assert_eq!(state.current_state.current_y, CENTER + 1);

        processor.reset(&mut state);
        processor.process_report(&[1, 1, 1, 7, 0xe8, 0x03, 0xe8, 0x03, 0xff, 0x07, 0], &mut state);
        assert_eq!(state.current_state.current_x, CENTER);
        assert_eq!(state.current_state.current_y, CENTER);
        assert!(!state.state_changed);
    }

    #[test]
    fn touchpad_null_tip_switch_resets_baseline_without_releasing_null_button() {
        let mut processor = touchpad_processor();
        let mut state = CursorState::new();
        processor.process_report(&[1, 1, 1, 7, 0xe8, 0x03, 0xe8, 0x03, 0xff, 0x07, 1], &mut state);
        assert_eq!(state.current_state.active_buttons, 1);

        for source in
            processor.handlers.values_mut().filter_map(|handler| handler.source_mut(Some(ReportId::from(1u32))))
        {
            for field in &mut source.fields {
                if u32::from(field.field.usage) == BUTTON_MIN {
                    field.field.logical_maximum = 0.into();
                    field.field.attributes.null_state = true;
                }
            }
            for finger in &mut source.fingers {
                for field in &mut finger.fields {
                    if u32::from(field.field.usage) == DIGITIZER_TIP_SWITCH {
                        field.field.logical_maximum = 0.into();
                        field.field.attributes.null_state = true;
                    }
                }
            }
        }

        state.state_changed = false;
        processor.process_report(&[1, 1, 1, 7, 0xea, 0x03, 0xea, 0x03, 0xff, 0x07, 1], &mut state);
        assert_eq!(state.current_state.current_x, CENTER);
        assert_eq!(state.current_state.current_y, CENTER);
        assert_eq!(state.current_state.active_buttons, 1);
        assert!(!state.state_changed);
    }

    #[test]
    fn invalid_later_tlc_does_not_discard_earlier_tlc_update() {
        let mut processor = composite_processor();
        let mut state = CursorState::new();
        processor.process_report(&[1, 5, 0, 0, 0, 0], &mut state);
        assert_eq!(state.current_state.current_x, CENTER + 5);
        assert_eq!(state.current_state.active_buttons, 0);
        state.state_changed = false;

        // The mouse is valid, but the touchscreen Tip Switch exceeds its logical maximum.
        processor.process_report(&[1, 7, 0, 0, 0, 2], &mut state);
        assert_eq!(state.current_state.current_x, CENTER + 12);
        assert_eq!(state.current_state.active_buttons, 0);
        assert!(state.state_changed);
    }

    #[test]
    fn invalid_earlier_tlc_does_not_block_later_tlc_update() {
        let mut processor = composite_processor();
        let mut state = CursorState::new();
        processor.process_report(&[1, 5, 0, 0, 0, 0], &mut state);
        assert_eq!(state.current_state.current_x, CENTER + 5);
        state.state_changed = false;

        let collections = processor.input_reports.get(&Some(ReportId::from(1u32))).unwrap();
        assert!(collections.iter().any(|id| matches!(processor.handlers.get(id), Some(PointerTlcHandler::Mouse(_)))));
        assert!(
            collections.iter().any(|id| matches!(processor.handlers.get(id), Some(PointerTlcHandler::Touchscreen(_))))
        );
        // The mouse button is invalid, so its valid X field must not apply; the touchscreen is valid.
        processor.process_report(&[1, 7, 2, 0, 0, 1], &mut state);
        assert_eq!(state.current_state.current_x, CENTER + 5);
        assert_eq!(state.current_state.active_buttons, 1);
        assert!(state.state_changed);
    }

    #[test]
    fn truncated_later_tlc_does_not_discard_earlier_tlc_update() {
        let mut processor = composite_processor();
        let mut state = CursorState::new();
        processor.process_report(&[1, 5, 0, 0, 0, 1], &mut state);
        assert_eq!(state.current_state.current_x, CENTER + 5);
        assert_eq!(state.current_state.active_buttons, 1);
        state.state_changed = false;

        // Only the mouse fields are present; the touchscreen retains its previous button state.
        processor.process_report(&[1, 7, 0], &mut state);
        assert_eq!(state.current_state.current_x, CENTER + 12);
        assert_eq!(state.current_state.active_buttons, 1);
        assert!(state.state_changed);
    }

    #[test]
    fn touchscreen_ignores_finger_slots_beyond_contact_count() {
        let mut processor = touchscreen_processor();
        let mut state = CursorState::new();

        // A contact in the second Finger slot is ignored when Contact Count is one.
        processor.process_report(&[1, 1, 0, 0, 0, 0, 1, 9, 180, 90], &mut state);
        assert_eq!(state.current_state.current_x, CENTER);
        assert_eq!(state.current_state.current_y, CENTER);
        assert_eq!(state.current_state.active_buttons, 0);

        // With two valid slots, both contacts are processed.
        processor.process_report(&[1, 2, 1, 7, 64, 32, 1, 9, 180, 90], &mut state);
        assert_eq!(state.current_state.current_x, 257);
        assert_eq!(state.current_state.current_y, 128);
        assert_eq!(state.current_state.active_buttons, 1);

        state.state_changed = false;
        // A release in the valid first slot is applied; the still-active second slot is ignored.
        processor.process_report(&[1, 1, 0, 7, 64, 32, 1, 9, 180, 90], &mut state);
        assert_eq!(state.current_state.active_buttons, 0);
        assert!(state.state_changed);
    }

    #[test]
    fn touchscreen_discards_short_report_without_partial_updates() {
        let mut processor = touchscreen_processor();
        let mut state = CursorState::new();
        assert!(!processor.advertised_usages.contains(&Usage::from(DIGITIZER_CONTACT_IDENTIFIER)));
        assert!(!processor.advertised_usages.contains(&Usage::from(DIGITIZER_CONTACT_COUNT)));
        processor.process_report(&[1, 1, 1, 7, 64, 32, 0, 0, 0, 0], &mut state);
        let prior_x = state.current_state.current_x;
        let prior_y = state.current_state.current_y;
        assert_eq!(state.current_state.active_buttons, 1);
        state.state_changed = false;

        // Although the first Finger's Tip Switch and Contact Identifier fit, the report is too short.
        processor.process_report(&[1, 1, 0, 7, 200], &mut state);
        assert_eq!(state.current_state.current_x, prior_x);
        assert_eq!(state.current_state.current_y, prior_y);
        assert_eq!(state.current_state.active_buttons, 1);
        assert!(!state.state_changed);
    }

    #[test]
    fn touchscreen_keeps_primary_when_its_finger_is_truncated() {
        let mut processor = touchscreen_processor();
        let mut state = CursorState::new();
        processor.process_report(&[1, 2, 0, 0, 0, 0, 1, 9, 180, 90], &mut state);
        state.state_changed = false;

        // A short report that looks like a different primary contact is ignored entirely.
        processor.process_report(&[1, 2, 1, 5, 10, 20], &mut state);
        assert_eq!(state.current_state.current_x, 722);
        assert_eq!(state.current_state.current_y, 361);
        assert_eq!(state.current_state.active_buttons, 1);
        assert!(!state.state_changed);
    }

    #[test]
    fn separate_reports_share_position_and_combine_held_buttons() {
        let mut processor = composite_processor();
        let mut state = CursorState::new();
        processor.process_report(&[2, 128, 1], &mut state);
        assert_eq!(state.current_state.current_x, CENTER);
        assert_eq!(state.current_state.active_buttons, 1);

        processor.process_report(&[1, 5, 0, 0, 0, 0], &mut state);
        assert_eq!(state.current_state.current_x, CENTER + 5);
        assert_eq!(state.current_state.active_buttons, 1);

        processor.process_report(&[1, 0, 1, 0, 0, 0], &mut state);
        state.state_changed = false;
        processor.process_report(&[2, 129, 0], &mut state);
        assert_eq!(state.current_state.current_x, CENTER + 5);
        assert_eq!(state.current_state.active_buttons, 1);
        assert!(!state.state_changed);
        processor.process_report(&[2, 129, 0], &mut state);
        assert!(!state.state_changed);

        processor.process_report(&[3, 1], &mut state);
        assert_eq!(state.current_state.active_buttons, 3);
        processor.process_report(&[1, 0, 0, 0, 0, 0], &mut state);
        assert_eq!(state.current_state.active_buttons, 2);
        processor.process_report(&[3, 0], &mut state);
        assert_eq!(state.current_state.active_buttons, 0);
        assert!(state.state_changed);
    }

    #[test]
    fn reset_discards_all_source_state_before_reports_resume() {
        let mut processor = composite_processor();
        let mut state = CursorState::new();
        processor.process_report(&[1, 0, 1, 1, 255, 1], &mut state);
        processor.process_report(&[2, 128, 1], &mut state);
        processor.process_report(&[3, 1], &mut state);
        processor.reset(&mut state);
        assert_eq!(state.current_state.active_buttons, 0);
        assert_eq!(state.current_state.current_x, CENTER);
        assert!(!state.state_changed);

        processor.process_report(&[3, 0], &mut state);
        assert_eq!(state.current_state.active_buttons, 0);
        assert!(!state.state_changed);
    }

    fn receiver_for_test(services: HidServices) -> TestPointer {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x05, 0x01,       // USAGE_PAGE (Generic Desktop)
            0x09, 0x02,       // USAGE (Mouse)
            0xa1, 0x01,       // COLLECTION (Application)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x01,       //   REPORT_COUNT (1)
            0x15, 0x00,       //   LOGICAL_MINIMUM (0)
            0x26, 0xff, 0x00, //   LOGICAL_MAXIMUM (255)
            0x05, 0x01,       //   USAGE_PAGE (Generic Desktop)
            0x09, 0x30,       //   USAGE (X)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
        ];
        let receiver = TestPointer::with_processor(services, processor_from_descriptor(DESCRIPTOR).unwrap());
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
        assert!(receiver.state.checked_lock().expect("test state lock must be available").cursor_state.state_changed);
        let context =
            receiver.state.checked_lock().expect("test state lock must be available").absolute_pointer.unwrap();
        let protocol = context.cast::<protocols::absolute_pointer::Protocol>().as_ptr();
        // SAFETY: the installed protocol is the first field of the live, ControllerDriver-owned context.
        assert_eq!(unsafe { ((*protocol).reset)(protocol, false) }, efi::Status::SUCCESS);
        assert!(!receiver.state.checked_lock().expect("test state lock must be available").cursor_state.state_changed);
        assert_eq!(
            receiver.state.checked_lock().expect("test state lock must be available").absolute_pointer,
            Some(context)
        );
        receiver.receive_report(&[0], &crate::hid_io::MockHidIo::new());
        assert_eq!(
            receiver
                .state
                .checked_lock()
                .expect("test state lock must be available")
                .cursor_state
                .current_state
                .current_x,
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
        let result = PointerHidHandler::new(
            services,
            crate::test_stubs::test_handle(2),
            &crate::hid_io::MockHidIo::new(),
            &routing,
            fixture.controller_ref(),
            &UefiHidConfig::default(),
        );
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

    // --- CursorState handler tests ---

    #[test]
    fn reset_sets_center_and_clears_state() {
        let mut state = CursorState::new();
        state.current_state.current_x = 100;
        state.state_changed = true;
        state.reset();

        assert_eq!(state.current_state.current_x, CENTER);
        assert_eq!(state.current_state.current_y, CENTER);
        assert!(!state.state_changed);
        assert_eq!(state.current_state.active_buttons, 0);
    }

    #[test]
    fn axis_handler_updates_absolute_x() {
        let mut state = CursorState::new();
        // 8-bit field at bits 0..8, logical range 0..255
        let field = absolute_field(GENERIC_DESKTOP_X, 0..8, 255);
        // Report value 128 → projects to 514 on 0..1024 axis (128/255 * 1024 ≈ 514)

        state.axis_handler(&field, 128);

        assert!(state.state_changed);
        assert_eq!(state.current_state.current_x, 514);
    }

    #[test]
    fn axis_handler_updates_absolute_y() {
        let mut state = CursorState::new();
        let field = absolute_field(GENERIC_DESKTOP_Y, 0..8, 255);

        state.axis_handler(&field, 0);

        assert!(state.state_changed);
        assert_eq!(state.current_state.current_y, 0);
    }

    #[test]
    fn axis_handler_updates_relative_z() {
        let mut state = CursorState::new();
        // 8-bit signed relative field, range -127..127
        let field = relative_field(GENERIC_DESKTOP_Z, 0..8, -127, 127);
        // Report value 10 (relative)

        state.axis_handler(&field, 10);

        assert!(state.state_changed);
        assert_eq!(state.current_state.current_z, 10);
    }

    #[test]
    fn same_value_does_not_set_state_changed() {
        let mut state = CursorState::new();
        let field = absolute_field(GENERIC_DESKTOP_X, 0..8, 255);
        // Value that maps to CENTER (512)
        state.axis_handler(&field, 128);
        assert!(state.state_changed);

        // Reset flag and send same value again.
        state.state_changed = false;
        state.axis_handler(&field, 128);
        assert!(!state.state_changed);
    }

    #[test]
    fn axis_handler_uses_independent_xy_resolution() {
        let mut state = CursorState::with_resolution(AxisResolution { x: 1920, y: 1080 });
        assert_eq!(state.current_state.current_x, 960);
        assert_eq!(state.current_state.current_y, 540);

        state.axis_handler(&absolute_field(GENERIC_DESKTOP_X, 0..8, 255), 255);
        state.axis_handler(&absolute_field(GENERIC_DESKTOP_Y, 0..8, 255), 255);
        assert_eq!(state.current_state.current_x, 1920);
        assert_eq!(state.current_state.current_y, 1080);

        state.axis_handler(&relative_field(GENERIC_DESKTOP_X, 0..8, -127, 127), -2000);
        state.axis_handler(&relative_field(GENERIC_DESKTOP_Y, 0..8, -127, 127), -500);
        assert_eq!(state.current_state.current_x, 0);
        assert_eq!(state.current_state.current_y, 580);

        // Z is not affected by X/Y configuration.
        state.axis_handler(&relative_field(GENERIC_DESKTOP_Z, 0..8, -127, 127), 2000);
        assert_eq!(state.current_state.current_z, Z_AXIS_RESOLUTION);
    }

    // --- routing and report-processing tests ---

    #[test]
    fn routing_selects_xy_fields_from_finger_collection() {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x05, 0x0d,       // USAGE_PAGE (Digitizers)
            0x09, 0x04,       // USAGE (Touch Screen)
            0xa1, 0x01,       // COLLECTION (Application)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x04,       //   REPORT_COUNT (4)
            0x15, 0x00,       //   LOGICAL_MINIMUM (0)
            0x26, 0xff, 0x00, //   LOGICAL_MAXIMUM (255)
            0x09, 0x22,       //   USAGE (Finger)
            0xa1, 0x02,       //   COLLECTION (Logical)
            0x05, 0x01,       //   USAGE_PAGE (Generic Desktop)
            0x09, 0x30,       //   USAGE (X)
            0x09, 0x31,       //   USAGE (Y)
            0x09, 0x32,       //     USAGE (Z)
            0x09, 0x38,       //     USAGE (Wheel)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             //   END_COLLECTION
            0xc0,             // END_COLLECTION
        ];
        let processor = processor_from_descriptor(DESCRIPTOR).unwrap();
        assert!(processor.advertised_usages.contains(&Usage::from(GENERIC_DESKTOP_X)));
        assert!(processor.advertised_usages.contains(&Usage::from(GENERIC_DESKTOP_Y)));
        assert!(!processor.advertised_usages.contains(&Usage::from(GENERIC_DESKTOP_Z)));
        assert!(!processor.advertised_usages.contains(&Usage::from(GENERIC_DESKTOP_WHEEL)));
        assert_eq!(processor.input_reports.len(), 1);
    }

    #[test]
    fn mouse_ignores_digitizer_contact_fields() {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x05, 0x01,       // USAGE_PAGE (Generic Desktop)
            0x09, 0x02,       // USAGE (Mouse)
            0xa1, 0x01,       // COLLECTION (Application)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x01,       //   REPORT_COUNT (1)
            0x15, 0x00,       //   LOGICAL_MINIMUM (0)
            0x26, 0xff, 0x00, //   LOGICAL_MAXIMUM (255)
            0x09, 0x30,       //   USAGE (X)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x05, 0x0d,       //   USAGE_PAGE (Digitizers)
            0x09, 0x51,       //   USAGE (Contact Identifier)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x09, 0x54,       //   USAGE (Contact Count)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
        ];
        let mut processor = processor_from_descriptor(DESCRIPTOR).unwrap();
        let mut state = CursorState::new();

        assert!(!processor.advertised_usages.contains(&Usage::from(DIGITIZER_CONTACT_IDENTIFIER)));
        assert!(!processor.advertised_usages.contains(&Usage::from(DIGITIZER_CONTACT_COUNT)));
        processor.process_report(&[5], &mut state);
        assert!(state.state_changed);
        assert_ne!(state.current_state.current_x, CENTER);
    }

    #[test]
    fn touchscreen_ignores_contact_identifier_outside_finger_collection() {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x05, 0x0d,       // USAGE_PAGE (Digitizers)
            0x09, 0x04,       // USAGE (Touch Screen)
            0xa1, 0x01,       // COLLECTION (Application)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x01,       //   REPORT_COUNT (1)
            0x15, 0x00,       //   LOGICAL_MINIMUM (0)
            0x26, 0xff, 0x00, //   LOGICAL_MAXIMUM (255)
            0x09, 0x22,       //   USAGE (Finger)
            0xa1, 0x02,       //   COLLECTION (Logical)
            0x05, 0x0d,       //     USAGE_PAGE (Digitizers)
            0x25, 0x01,       //     LOGICAL_MAXIMUM (1)
            0x09, 0x42,       //     USAGE (Tip Switch)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x26, 0xff, 0x00, //     LOGICAL_MAXIMUM (255)
            0x05, 0x01,       //     USAGE_PAGE (Generic Desktop)
            0x09, 0x30,       //     USAGE (X)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0xc0,             //   END_COLLECTION
            0x05, 0x0d,       //   USAGE_PAGE (Digitizers)
            0x09, 0x51,       //   USAGE (Contact Identifier), outside Finger
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
        ];
        let mut processor = processor_from_descriptor(DESCRIPTOR).unwrap();
        let mut state = CursorState::new();

        assert!(!processor.advertised_usages.contains(&Usage::from(DIGITIZER_CONTACT_IDENTIFIER)));
        // The report omits the unused source-wide Contact Identifier field.
        processor.process_report(&[1, 64], &mut state);
        assert_ne!(state.current_state.current_x, CENTER);
    }

    #[test]
    fn touchscreen_finger_ignores_switches_other_than_tip_switch() {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x05, 0x0d,       // USAGE_PAGE (Digitizers)
            0x09, 0x04,       // USAGE (Touch Screen)
            0xa1, 0x01,       // COLLECTION (Application)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x01,       //   REPORT_COUNT (1)
            0x15, 0x00,       //   LOGICAL_MINIMUM (0)
            0x25, 0x01,       //   LOGICAL_MAXIMUM (1)
            0x09, 0x22,       //   USAGE (Finger)
            0xa1, 0x02,       //   COLLECTION (Logical)
            0x09, 0x42,       //     USAGE (Tip Switch)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0x09, 0x44,       //     USAGE (Barrel Switch)
            0x81, 0x02,       //     INPUT (Data,Var,Abs)
            0xc0,             //   END_COLLECTION
            0xc0,             // END_COLLECTION
        ];
        let mut processor = processor_from_descriptor(DESCRIPTOR).unwrap();
        let mut state = CursorState::new();

        assert!(!processor.advertised_usages.contains(&Usage::from(0x000d0044)));
        processor.process_report(&[0, 1], &mut state);
        assert_eq!(state.current_state.active_buttons, 0);
        processor.process_report(&[1, 0], &mut state);
        assert_eq!(state.current_state.active_buttons, 1);
    }

    #[test]
    fn routing_without_relevant_variable_fields_returns_unsupported() {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x05, 0x0d,       // USAGE_PAGE (Digitizers)
            0x09, 0x04,       // USAGE (Touch Screen)
            0xa1, 0x01,       // COLLECTION (Application)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x01,       //   REPORT_COUNT (1)
            0x05, 0xff,       //   USAGE_PAGE (Vendor Defined)
            0x09, 0x01,       //   USAGE (Vendor Usage 1)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
        ];
        assert_eq!(processor_from_descriptor(DESCRIPTOR).err(), Some(efi::Status::UNSUPPORTED));
    }

    #[test]
    fn routing_rejects_mixed_report_id_presence() {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x05, 0x01,       // USAGE_PAGE (Generic Desktop)
            0x09, 0x02,       // USAGE (Mouse)
            0xa1, 0x01,       // COLLECTION (Application)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x01,       //   REPORT_COUNT (1)
            0x15, 0x00,       //   LOGICAL_MINIMUM (0)
            0x26, 0xff, 0x00, //   LOGICAL_MAXIMUM (255)
            0x09, 0x30,       //   USAGE (X)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
            0x05, 0x0d,       // USAGE_PAGE (Digitizers)
            0x09, 0x04,       // USAGE (Touch Screen)
            0xa1, 0x01,       // COLLECTION (Application)
            0x85, 0x01,       //   REPORT_ID (1)
            0x05, 0x01,       //   USAGE_PAGE (Generic Desktop)
            0x09, 0x30,       //   USAGE (X)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
        ];
        assert_eq!(processor_from_descriptor(DESCRIPTOR).err(), Some(efi::Status::DEVICE_ERROR));
    }

    #[test]
    fn routing_ignores_array_fields() {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x05, 0x0d,       // USAGE_PAGE (Digitizers)
            0x09, 0x04,       // USAGE (Touch Screen)
            0xa1, 0x01,       // COLLECTION (Application)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x01,       //   REPORT_COUNT (1)
            0x05, 0x01,       //   USAGE_PAGE (Generic Desktop)
            0x09, 0x30,       //   USAGE (X)
            0x81, 0x00,       //   INPUT (Data,Array,Abs)
            0xc0,             // END_COLLECTION
        ];
        assert_eq!(processor_from_descriptor(DESCRIPTOR).err(), Some(efi::Status::UNSUPPORTED));
    }

    #[test]
    fn routing_registers_button_and_digitizer_switch_fields() {
        let processor = composite_processor();
        assert!(processor.advertised_usages.contains(&Usage::from(BUTTON_MIN)));
        assert!(processor.advertised_usages.contains(&Usage::from(DIGITIZER_SWITCH_MIN)));
    }

    #[test]
    fn process_report_empty_report_is_no_op() {
        let mut processor = composite_processor();
        let mut state = CursorState::new();
        processor.process_report(&[], &mut state);
        assert!(!state.state_changed);
    }

    #[test]
    fn process_report_updates_pointer_and_strips_report_id() {
        let mut processor = composite_processor();
        let mut state = CursorState::new();
        processor.process_report(&[1, 1, 0, 0, 0, 0], &mut state);
        assert!(state.state_changed);
        assert_eq!(state.current_state.current_x, CENTER + 1);
    }

    #[test]
    fn process_report_latches_changes_across_fields_and_reports() {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x05, 0x01,       // USAGE_PAGE (Generic Desktop)
            0x09, 0x02,       // USAGE (Mouse)
            0xa1, 0x01,       // COLLECTION (Application)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x02,       //   REPORT_COUNT (2)
            0x15, 0x00,       //   LOGICAL_MINIMUM (0)
            0x26, 0xff, 0x00, //   LOGICAL_MAXIMUM (255)
            0x09, 0x30,       //   USAGE (X)
            0x09, 0x30,       //   USAGE (X)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
        ];
        let mut processor = processor_from_descriptor(DESCRIPTOR).unwrap();
        let mut state = CursorState::new();
        state.current_state.current_x = 0;

        processor.process_report(&[255, 0], &mut state);
        assert_eq!(state.current_state.current_x, 0);
        assert!(state.state_changed);

        processor.process_report(&[0, 0], &mut state);
        assert!(state.state_changed);
    }

    #[test]
    fn process_report_ignores_unregistered_report_id() {
        let mut processor = composite_processor();
        let mut state = CursorState::new();
        processor.process_report(&[4, 128], &mut state);
        assert!(!state.state_changed);
    }

    #[test]
    fn process_report_discards_short_report() {
        let mut processor = composite_processor();
        let mut state = CursorState::new();
        processor.process_report(&[2, 1, 1], &mut state);
        let prior_x = state.current_state.current_x;
        assert_eq!(state.current_state.active_buttons, 1);
        state.state_changed = false;

        // X fits, but the report is shorter than the descriptor and is ignored.
        processor.process_report(&[2, 128], &mut state);
        assert!(!state.state_changed);
        assert_eq!(state.current_state.current_x, prior_x);
        assert_eq!(state.current_state.active_buttons, 1);
    }

    #[test]
    fn process_report_long_report_with_all_fields_is_processed() {
        let mut processor = composite_processor();
        let mut state = CursorState::new();
        processor.process_report(&[2, 0, 1, 0xaa, 0x55], &mut state);
        assert!(state.state_changed);
        assert_eq!(state.current_state.current_x, CENTER);
        assert_eq!(state.current_state.active_buttons, 1);
    }

    #[test]
    fn touchscreen_ignores_non_finger_axes() {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x05, 0x0d,       // USAGE_PAGE (Digitizers)
            0x09, 0x04,       // USAGE (Touch Screen)
            0xa1, 0x01,       // COLLECTION (Application)
            0x85, 0x01,       //   REPORT_ID (1)
            0x75, 0x08,       //   REPORT_SIZE (8)
            0x95, 0x01,       //   REPORT_COUNT (1)
            0x15, 0x00,       //   LOGICAL_MINIMUM (0)
            0x26, 0xff, 0x00, //   LOGICAL_MAXIMUM (255)
            0x09, 0x54,       //   USAGE (Contact Count)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x95, 0x02,       //   REPORT_COUNT (2)
            0x05, 0x01,       //   USAGE_PAGE (Generic Desktop)
            0x09, 0x30,       //   USAGE (X)
            0x09, 0x30,       //   USAGE (X)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
        ];
        let mut processor = processor_from_descriptor(DESCRIPTOR).unwrap();
        assert!(!processor.advertised_usages.contains(&Usage::from(GENERIC_DESKTOP_X)));
        let mut state = CursorState::new();
        processor.process_report(&[1, 1, 200, 50], &mut state);
        assert_eq!(state.current_state.current_x, CENTER);
        assert!(!state.state_changed);
    }

    #[test]
    fn process_report_with_report_id_and_no_data_is_no_op() {
        let mut processor = composite_processor();
        let mut state = CursorState::new();
        processor.process_report(&[2], &mut state);
        assert!(!state.state_changed);
    }

    #[test]
    fn axis_handler_ignores_unknown_usage() {
        let mut state = CursorState::new();
        // Usage that's not X, Y, Z, or Wheel
        let field = absolute_field(0x00010099, 0..8, 255);
        state.axis_handler(&field, 128);
        assert!(!state.state_changed);
    }

    #[test]
    fn axis_handler_wheel_updates_z() {
        let mut state = CursorState::new();
        let field = relative_field(GENERIC_DESKTOP_WHEEL, 0..8, -127, 127);
        state.axis_handler(&field, 5);
        assert!(state.state_changed);
        assert_eq!(state.current_state.current_z, 5);
    }

    #[test]
    fn button_field_value_handles_button_and_digitizer_switch() {
        let field = absolute_field(DIGITIZER_SWITCH_MIN, 0..1, 1);
        assert_eq!(button_field_value(&field, Some(1)), Some((1, 1)));

        let field = absolute_field(BUTTON_MIN + 1, 0..1, 1);
        assert_eq!(button_field_value(&field, Some(0)), Some((2, 0)));
    }

    #[test]
    fn button_field_value_ignores_unknown_usage() {
        let field = absolute_field(0x00990001, 0..1, 1);
        assert_eq!(button_field_value(&field, Some(1)), None);
    }

    #[test]
    fn button_field_value_ignores_usages_beyond_supported_buttons() {
        // BUTTON_MAX has a shift of BUTTON_MAX - BUTTON_MIN which could be large
        let field = absolute_field(BUTTON_MIN + 33, 0..1, 1);
        assert_eq!(button_field_value(&field, Some(1)), None);
    }
}
