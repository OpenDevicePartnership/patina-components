//! Provides Keyboard HID support.
//!
//! This module handles the core logic for processing keystrokes from HID
//! devices.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
//!
pub mod key_queue;
pub mod layout;
pub(crate) mod simple_text_in;
pub(crate) mod simple_text_in_ex;

use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    vec,
    vec::Vec,
};
use core::{
    ptr::{self, NonNull},
    time::Duration,
};

use r_efi::{efi, protocols};

use hidparser::{
    ArrayField, FieldAccessError, ReportDescriptor, ReportField, VariableField,
    report_data_types::{ReportId, Usage},
};

use patina::{
    component::service::{
        Service,
        uefi_services::{
            controller_driver::ControllerStateRef,
            event::{Event, EventServicesExt, Tpl as ServiceTpl},
            handle::Handle,
            timer_event::{TimerEventServicesExt, TimerType},
            tpl::TplServices,
        },
    },
    error::EfiError,
    uefi::{boot_services::tpl::Tpl, tpl_mutex::TplMutex},
};

use crate::{
    HidServices,
    hid_io::{HidIo, HidReportReceiver},
};

#[cfg(feature = "ctrl-alt-del")]
use r_efi::protocols::simple_text_input_ex::{
    LEFT_ALT_PRESSED, LEFT_CONTROL_PRESSED, RIGHT_ALT_PRESSED, RIGHT_CONTROL_PRESSED, SHIFT_STATE_VALID,
};

use self::key_queue::OrdKeyData;
use crate::descriptor::{CollectionKind, DescriptorRouting};

// Repeat key delay.
const REPEAT_KEY_DELAY: Duration = Duration::from_millis(500);
// Repeat key rate (~50 keys/sec).
const REPEAT_KEY_RATE: Duration = Duration::from_millis(20);

// usages supported by this module
const KEYBOARD_MODIFIER_USAGE_MIN: u32 = 0x000700E0;
const KEYBOARD_MODIFIER_USAGE_MAX: u32 = 0x000700E7;
const KEYBOARD_USAGE_MIN: u32 = 0x00070001;
const KEYBOARD_USAGE_MAX: u32 = 0x00070065;
const LED_USAGE_MIN: u32 = 0x00080001;
const LED_USAGE_MAX: u32 = 0x00080005;

// maps a given field to a routine that handles input from it.
type KeyInputFieldHandlerFn<F> =
    fn(current_keys: &mut BTreeSet<Usage>, field: &F, report: &[u8]) -> Result<(), FieldAccessError>;

struct KeyInputFieldHandler<F> {
    field: F,
    report_handler: KeyInputFieldHandlerFn<F>,
}

// maps a given field to a routine that builds output reports for it.
struct KeyOutputFieldBuilder {
    field: VariableField,
    field_builder: fn(led_state: &BTreeSet<Usage>, field: &VariableField, report: &mut [u8]),
}

// Defines an input report and the fields of interest in it.
#[derive(Default)]
struct KeyboardInputReportSpec {
    report_id: Option<ReportId>,
    report_size: usize,
    relevant_variable_fields: Vec<KeyInputFieldHandler<VariableField>>,
    relevant_array_fields: Vec<KeyInputFieldHandler<ArrayField>>,
}

// Defines an output report and the fields of interest in it.
#[derive(Default)]
struct KeyboardOutputReportSpec {
    report_id: Option<ReportId>,
    report_size: usize,
    relevant_variable_fields: Vec<KeyOutputFieldBuilder>,
}

// Result of processing a single HID report.
struct ProcessReportResult {
    should_signal_notify: bool,
    output_reports: Vec<(Option<ReportId>, Vec<u8>)>,
    pressed_keys: Vec<Usage>,
    released_keys: Vec<Usage>,
}

// Core keyboard data processing logic, independent of UEFI boot services.
struct KeyboardProcessor {
    input_reports: BTreeMap<Option<ReportId>, KeyboardInputReportSpec>,
    output_builders: Vec<KeyboardOutputReportSpec>,
    report_id_present: bool,
    report_keys: BTreeMap<Option<ReportId>, BTreeSet<Usage>>,
    last_keys: BTreeSet<Usage>,
    current_keys: BTreeSet<Usage>,
    led_state: BTreeSet<Usage>,
    notification_callbacks: BTreeMap<usize, (OrdKeyData, protocols::simple_text_input_ex::KeyNotifyFunction)>,
    next_notify_handle: usize,
    // Key currently being auto-repeated by the repeat timer, if any.
    repeat_key: Option<Usage>,
}

impl KeyboardProcessor {
    // Creates a new processor with default state.
    fn new() -> Self {
        Self {
            input_reports: BTreeMap::new(),
            output_builders: Vec::new(),
            report_id_present: false,
            report_keys: BTreeMap::new(),
            last_keys: BTreeSet::new(),
            current_keys: BTreeSet::new(),
            led_state: BTreeSet::new(),
            notification_callbacks: BTreeMap::new(),
            next_notify_handle: 0,
            repeat_key: None,
        }
    }

    // Parses a report descriptor and registers input/output field handlers.
    fn process_descriptor(&mut self, descriptor: ReportDescriptor) -> Result<(), EfiError> {
        let multiple_reports =
            descriptor.input_reports.len() > 1 || descriptor.output_reports.len() > 1 || descriptor.features.len() > 1;

        for report in &descriptor.input_reports {
            let mut report_data_spec = KeyboardInputReportSpec { report_id: report.report_id, ..Default::default() };

            self.report_id_present = report.report_id.is_some();

            if multiple_reports && !self.report_id_present {
                return Err(EfiError::DeviceError);
            }

            report_data_spec.report_size = report.size_in_bits.div_ceil(8);

            for field in &report.fields {
                match field {
                    ReportField::Variable(field) => {
                        if let KEYBOARD_MODIFIER_USAGE_MIN..=KEYBOARD_MODIFIER_USAGE_MAX = field.usage.into() {
                            report_data_spec.relevant_variable_fields.push(KeyInputFieldHandler {
                                field: field.clone(),
                                report_handler: handle_variable_key,
                            });
                        }
                    }
                    ReportField::Array(field) => {
                        for usage_list in &field.usage_list {
                            if usage_list.contains(Usage::from(KEYBOARD_USAGE_MIN))
                                || usage_list.contains(Usage::from(KEYBOARD_USAGE_MAX))
                            {
                                report_data_spec.relevant_array_fields.push(KeyInputFieldHandler {
                                    field: field.clone(),
                                    report_handler: handle_array_key,
                                });
                                break;
                            }
                        }
                    }
                    ReportField::Padding(_) => (),
                }
            }
            if !(report_data_spec.relevant_variable_fields.is_empty()
                && report_data_spec.relevant_array_fields.is_empty())
            {
                self.input_reports.insert(report_data_spec.report_id, report_data_spec);
            }
        }

        for report in &descriptor.output_reports {
            let mut report_builder = KeyboardOutputReportSpec { report_id: report.report_id, ..Default::default() };

            self.report_id_present = report.report_id.is_some();

            if multiple_reports && !self.report_id_present {
                return Err(EfiError::DeviceError);
            }

            report_builder.report_size = usize::div_ceil(report.size_in_bits, 8);

            for field in &report.fields {
                match field {
                    ReportField::Variable(field) => {
                        if let LED_USAGE_MIN..=LED_USAGE_MAX = field.usage.into() {
                            report_builder
                                .relevant_variable_fields
                                .push(KeyOutputFieldBuilder { field: field.clone(), field_builder: build_led_report })
                        }
                    }
                    ReportField::Array(_) | ReportField::Padding(_) => (),
                }
            }
            if !report_builder.relevant_variable_fields.is_empty() {
                self.output_builders.push(report_builder);
            }
        }

        if self.input_reports.is_empty() && self.output_builders.is_empty() {
            log::trace!("process_descriptor: no relevant keyboard fields found");
            Err(EfiError::Unsupported)
        } else {
            log::trace!(
                "process_descriptor: {:?} input report(s) with {:?} variable/{:?} array fields, {:?} output builder(s)",
                self.input_reports.len(),
                self.input_reports.values().map(|r| r.relevant_variable_fields.len()).sum::<usize>(),
                self.input_reports.values().map(|r| r.relevant_array_fields.len()).sum::<usize>(),
                self.output_builders.len(),
            );
            Ok(())
        }
    }

    // Resets key tracking state and the key queue.
    fn reset(&mut self, kq: &mut key_queue::KeyQueue, extended_verification: bool) {
        self.report_keys.clear();
        self.last_keys.clear();
        self.current_keys.clear();
        self.repeat_key = None;
        kq.reset(extended_verification);
        if extended_verification {
            self.led_state.clear();
        }
    }

    // Builds output reports reflecting the current LED state.
    fn build_led_output_reports(&self) -> Vec<(Option<ReportId>, Vec<u8>)> {
        let mut output_vec = Vec::new();
        for output_builder in &self.output_builders {
            let mut report_buffer = vec![0u8; output_builder.report_size];
            for field_builder in &output_builder.relevant_variable_fields {
                (field_builder.field_builder)(&self.led_state, &field_builder.field, report_buffer.as_mut_slice());
            }
            output_vec.push((output_builder.report_id, report_buffer));
        }
        output_vec
    }

    // Processes an incoming HID report, queuing keystrokes and building LED output.
    fn process_report(&mut self, report: &[u8], kq: &mut key_queue::KeyQueue) -> ProcessReportResult {
        let mut result = ProcessReportResult {
            should_signal_notify: false,
            output_reports: Vec::new(),
            pressed_keys: Vec::new(),
            released_keys: Vec::new(),
        };
        if report.is_empty() {
            return result;
        }
        let (report_id, report) = match self.report_id_present {
            true => (Some(ReportId::from(&report[0..1])), &report[1..]),
            false => (None, &report[0..]),
        };

        if report.is_empty() {
            return result;
        }

        if let Some(report_data) = self.input_reports.get(&report_id) {
            // Trailing bytes beyond the descriptor-defined report are ignored; anything else that does not
            // match the descriptor rejects the whole report without changing state.
            if report.len() < report_data.report_size {
                log::trace!(
                    "receive_report: discarding short report_id: {:?}. expected {:?}, actual {:?}",
                    report_id,
                    report_data.report_size,
                    report.len()
                );
                return result;
            }

            let mut report_keys = BTreeSet::new();
            for field in &report_data.relevant_variable_fields {
                if let Err(error) = (field.report_handler)(&mut report_keys, &field.field, report) {
                    log::trace!("receive_report: ignoring invalid variable field: {:?}", error);
                    return result;
                }
            }

            for field in &report_data.relevant_array_fields {
                if let Err(error) = (field.report_handler)(&mut report_keys, &field.field, report) {
                    log::trace!("receive_report: ignoring invalid array field: {:?}", error);
                    return result;
                }
            }
            self.report_keys.insert(report_id, report_keys);

            self.current_keys.clear();
            for report_keys in self.report_keys.values() {
                self.current_keys.extend(report_keys.iter().cloned());
            }

            if self.last_keys != self.current_keys {
                let mut released_keys = Vec::new();
                let mut pressed_keys = Vec::new();
                // XOR the key sets to find keys that changed state between reports.
                for changed_key in (&self.last_keys ^ &self.current_keys).into_iter().rev() {
                    if self.last_keys.contains(&changed_key) {
                        released_keys.push(changed_key);
                    } else {
                        pressed_keys.push(changed_key);
                    }
                }

                log::trace!(
                    "process_report: {:?} key(s) released, {:?} key(s) pressed",
                    released_keys.len(),
                    pressed_keys.len(),
                );

                for key in &released_keys {
                    kq.keystroke(*key, key_queue::KeyAction::KeyUp);
                }
                for key in &pressed_keys {
                    kq.keystroke(*key, key_queue::KeyAction::KeyDown);
                }

                if kq.peek_notify_key().is_some() {
                    result.should_signal_notify = true;
                }

                // Only send LED output reports when LED state actually changes.
                let current_leds: BTreeSet<Usage> = kq.active_leds().iter().cloned().collect();
                if current_leds != self.led_state {
                    log::trace!("process_report: LED state changed, generating output reports");
                    self.led_state = current_leds;
                    result.output_reports = self.build_led_output_reports();
                }

                result.pressed_keys = pressed_keys;
                result.released_keys = released_keys;
            }

            core::mem::swap(&mut self.last_keys, &mut self.current_keys);
        }
        result
    }

    // Returns a reference to the set of currently held keys (valid after process_report).
    fn held_keys(&self) -> &BTreeSet<Usage> {
        &self.last_keys
    }

    // Registers a key notification callback, returning its handle.
    fn insert_key_notify_callback(
        &mut self,
        key_data: protocols::simple_text_input_ex::KeyData,
        key_notification_function: protocols::simple_text_input_ex::KeyNotifyFunction,
        kq: &mut key_queue::KeyQueue,
    ) -> usize {
        let key_data = OrdKeyData(key_data);
        for (handle, entry) in &self.notification_callbacks {
            if entry.0 == key_data && ptr::fn_addr_eq(entry.1, key_notification_function) {
                return *handle;
            }
        }
        self.next_notify_handle += 1;
        self.notification_callbacks.insert(self.next_notify_handle, (key_data.clone(), key_notification_function));
        kq.add_notify_key(key_data);
        self.next_notify_handle
    }

    // Unregisters a key notification callback by handle.
    fn remove_key_notify_callback(
        &mut self,
        notification_handle: usize,
        kq: &mut key_queue::KeyQueue,
    ) -> Result<(), EfiError> {
        if let Some(entry) = self.notification_callbacks.remove(&notification_handle) {
            let removed_key = entry.0;
            if !self.notification_callbacks.values().any(|(key, _)| *key == removed_key) {
                kq.remove_notify_key(&removed_key);
            }
            Ok(())
        } else {
            Err(EfiError::InvalidParameter)
        }
    }

    // Returns the next pending notify key and its matching callbacks.
    fn pending_callbacks(
        &self,
        kq: &mut key_queue::KeyQueue,
    ) -> (Option<protocols::simple_text_input_ex::KeyData>, Vec<protocols::simple_text_input_ex::KeyNotifyFunction>)
    {
        if let Some(pending_notify_key) = kq.pop_notify_key() {
            let mut pending_callbacks = Vec::new();
            for (key, callback) in self.notification_callbacks.values() {
                if OrdKeyData(pending_notify_key).matches_registered_key(key) {
                    pending_callbacks.push(*callback);
                }
            }
            (Some(pending_notify_key), pending_callbacks)
        } else {
            (None, Vec::new())
        }
    }
}

// Mutable keyboard state. Report delivery, protocol entry points, and event callbacks all reach it through the
// handler's single `state` lock.
pub(crate) struct KeyboardState {
    processor: KeyboardProcessor,
    pub(crate) key_queue: key_queue::KeyQueue,
    simple_text_in: Option<NonNull<simple_text_in::SimpleTextInFfi>>,
    simple_text_in_ex: Option<NonNull<simple_text_in_ex::SimpleTextInExFfi>>,
    wait_for_key_ex_event: Option<Event>,
    key_notify_event: Option<Event>,
    layout_change_event: Option<Event>,
    repeat_timer_event: Option<Event>,
}

impl KeyboardState {
    fn new(processor: KeyboardProcessor) -> Self {
        Self {
            processor,
            key_queue: key_queue::KeyQueue::default(),
            simple_text_in: None,
            simple_text_in_ex: None,
            wait_for_key_ex_event: None,
            key_notify_event: None,
            layout_change_event: None,
            repeat_timer_event: None,
        }
    }
}

/// Keyboard HID handler that processes reports and produces UEFI SimpleTextIn keystrokes.
///
/// Once allocated, the handler is only ever accessed through shared references: event
/// callbacks, protocol entry points, and report delivery can preempt one another at different TPLs, so none of them
/// may hold `&mut`. All mutable state lives behind one `TplMutex` locked at TPL_NOTIFY, the highest TPL of any
/// callback here.
///
/// The lock is not re-entrant, so it must not be held across calls that can re-enter the handler or that require a
/// lower TPL: protocol uninstall, HII database calls, device I/O, and key notify functions.
pub struct KeyboardHidHandler {
    services: HidServices,
    pub(crate) state: TplMutex<KeyboardState, Service<dyn TplServices>>,
}

fn with_keyboard<R>(
    controller: ControllerStateRef<crate::hid::HidDriver>,
    operation: impl FnOnce(&KeyboardHidHandler) -> R,
) -> Result<R, EfiError> {
    controller.with_shared(|state| state.receiver::<KeyboardHidHandler>().map(operation))?.ok_or(EfiError::DeviceError)
}

impl KeyboardHidHandler {
    // Installs SimpleTextIn and SimpleTextInEx protocol interfaces. Each is recorded as soon as it is installed, so
    // a later failure leaves it for `teardown` to release.
    fn install_protocol_interfaces(
        &self,
        controller: ControllerStateRef<crate::hid::HidDriver>,
    ) -> Result<(), EfiError> {
        let sti = simple_text_in::SimpleTextInFfi::install(self.services, controller, self)?;
        match self.state.checked_lock() {
            Ok(mut state) => state.simple_text_in = Some(sti),
            Err(error) => {
                if let Err(status) =
                    simple_text_in::SimpleTextInFfi::uninstall(self.services, controller.controller(), sti)
                {
                    log::error!("Failed to roll back simple_text_in after state lock failure: {status:?}");
                }
                return Err(EfiError::from(error));
            }
        }
        let sti_ex = simple_text_in_ex::SimpleTextInExFfi::install(self.services, controller, self)?;
        match self.state.checked_lock() {
            Ok(mut state) => state.simple_text_in_ex = Some(sti_ex),
            Err(error) => {
                if let Err(status) =
                    simple_text_in_ex::SimpleTextInExFfi::uninstall(self.services, controller.controller(), sti_ex)
                {
                    log::error!("Failed to roll back simple_text_in_ex after state lock failure: {status:?}");
                }
                return Err(EfiError::from(error));
            }
        }
        Ok(())
    }

    // Uninstalls the SimpleTextIn and SimpleTextInEx protocol interfaces. Attempts both, returning the first error.
    // An interface that fails to uninstall stays recorded.
    //
    // Each interface is taken out of the state before uninstalling, since the lock cannot be held across the uninstall.
    fn uninstall_protocol_interfaces(&self, controller: Handle) -> Result<(), EfiError> {
        let mut result = Ok(());
        let sti = self.state.checked_lock()?.simple_text_in.take();
        if let Some(sti) = sti
            && let Err(status) = simple_text_in::SimpleTextInFfi::uninstall(self.services, controller, sti)
        {
            log::error!("Failed to uninstall simple_text_in: {:?}", status);
            self.state.checked_lock()?.simple_text_in = Some(sti);
            result = Err(status);
        }
        let sti_ex = self.state.checked_lock()?.simple_text_in_ex.take();
        if let Some(sti_ex) = sti_ex
            && let Err(status) = simple_text_in_ex::SimpleTextInExFfi::uninstall(self.services, controller, sti_ex)
        {
            log::error!("Failed to uninstall simple_text_in_ex: {:?}", status);
            self.state.checked_lock()?.simple_text_in_ex = Some(sti_ex);
            return result.and(Err(status));
        }
        result.and(self.uninstall_simple_text_in_ex_events())
    }

    // Event callbacks retain only the controller reference, so cleanup does not need a live FFI context.
    fn uninstall_simple_text_in_ex_events(&self) -> Result<(), EfiError> {
        let (wait_for_key_ex_event, key_notify_event) = {
            let mut state = self.state.checked_lock()?;
            (state.wait_for_key_ex_event.take(), state.key_notify_event.take())
        };
        let mut result = Ok(());
        if let Some(event) = wait_for_key_ex_event
            && let Err(error) = self.services.events.close_event(event)
        {
            log::error!("Failed to close wait_for_key_ex event: {:?}", error);
            self.state.checked_lock()?.wait_for_key_ex_event = Some(event);
            result = Err(EfiError::from(error));
        }
        if let Some(event) = key_notify_event
            && let Err(error) = self.services.events.close_event(event)
        {
            log::error!("Failed to close key_notify_event: {:?}", error);
            self.state.checked_lock()?.key_notify_event = Some(event);
            result = result.and(Err(EfiError::from(error)));
        }
        result
    }

    // Creates and registers the keyboard layout change event.
    fn install_layout_change_event(
        &self,
        controller: ControllerStateRef<crate::hid::HidDriver>,
    ) -> Result<(), EfiError> {
        let event = self.services.events.on_event_group(
            protocols::hii_database::SET_KEYBOARD_LAYOUT_EVENT_GUID.into(),
            ServiceTpl::Notify,
            move || {
                let _ = with_keyboard(controller, Self::on_layout_update);
            },
        )?;
        match self.state.checked_lock() {
            Ok(mut state) => state.layout_change_event = Some(event),
            Err(error) => {
                if let Err(cleanup_error) = self.services.events.close_event(event) {
                    log::error!("Failed to roll back layout_change_event after state lock failure: {cleanup_error:?}");
                }
                return Err(EfiError::from(error));
            }
        }
        Ok(())
    }

    // Closes the layout change event.
    fn uninstall_layout_change_event(&self) -> Result<(), EfiError> {
        let Some(layout_change_event) = self.state.checked_lock()?.layout_change_event.take() else {
            return Ok(());
        };
        if let Err(error) = self.services.events.close_event(layout_change_event) {
            log::error!("Failed to close layout_change_event event: {:?}", error);
            self.state.checked_lock()?.layout_change_event = Some(layout_change_event);
            return Err(EfiError::from(error));
        }
        Ok(())
    }

    // Creates the repeat key timer event used for keystroke repeat when a key is held.
    fn install_repeat_timer(&self, controller: ControllerStateRef<crate::hid::HidDriver>) -> Result<(), EfiError> {
        let event = self.services.timers.on_timer_event(ServiceTpl::Notify, move || {
            let _ = with_keyboard(controller, Self::on_repeat_timer);
        })?;
        match self.state.checked_lock() {
            Ok(mut state) => state.repeat_timer_event = Some(event),
            Err(error) => {
                if let Err(cleanup_error) = self.services.events.close_event(event) {
                    log::error!("Failed to roll back repeat_timer after state lock failure: {cleanup_error:?}");
                }
                return Err(EfiError::from(error));
            }
        }
        Ok(())
    }

    // Closing the repeat timer event also stops its timer.
    fn uninstall_repeat_timer(&self) -> Result<(), EfiError> {
        let repeat_timer_event = {
            let mut state = self.state.checked_lock()?;
            state.processor.repeat_key = None;
            state.repeat_timer_event.take()
        };
        if let Some(repeat_timer_event) = repeat_timer_event
            && let Err(error) = self.services.events.close_event(repeat_timer_event)
        {
            log::error!("Failed to close repeat_timer event: {:?}", error);
            self.state.checked_lock()?.repeat_timer_event = Some(repeat_timer_event);
            return Err(EfiError::from(error));
        }
        Ok(())
    }

    // Locates the HII database protocol.
    fn locate_hii_database(services: HidServices) -> Result<*mut protocols::hii_database::Protocol, EfiError> {
        services
            .protocols
            .locate_interface(protocols::hii_database::PROTOCOL_GUID.into())
            .map(|ptr| ptr.as_raw() as *mut protocols::hii_database::Protocol)
            .map_err(EfiError::from)
    }

    // Installs the default US keyboard layout via the HII database.
    //
    // Takes no `self` borrow: setting the layout signals the layout change event, whose callback accesses the handler.
    fn install_default_layout(services: HidServices) -> Result<(), EfiError> {
        let hii_database_protocol_ptr = match Self::locate_hii_database(services) {
            Ok(ptr) => ptr,
            Err(status) => {
                log::error!("keyboard::install_default_layout: Could not locate hii_database protocol: {:x?}", status);
                return Err(status);
            }
        };

        // SAFETY: Dereferencing the protocol pointer returned from locate_protocol; null handled by the else branch.
        let Some(hii_database_protocol) = (unsafe { hii_database_protocol_ptr.as_ref() }) else {
            log::error!("keyboard::install_default_layout: locate_protocol returned null pointer.");
            return Err(EfiError::NotFound);
        };

        let mut hii_handle: r_efi::hii::Handle = ptr::null_mut();
        // SAFETY: hii_database_protocol_ptr is a valid HII database protocol pointer and arguments follow the UEFI API.
        let status = unsafe {
            (hii_database_protocol.new_package_list)(
                hii_database_protocol_ptr,
                layout::get_default_keyboard_pkg_list_buffer().as_ptr() as *const r_efi::hii::PackageListHeader,
                ptr::null_mut(),
                &mut hii_handle as *mut r_efi::hii::Handle,
            )
        };

        if status.is_error() {
            log::error!("keyboard::install_default_layout: Failed to install keyboard layout package: {:x?}", status);
            return Err(status.into());
        }

        // SAFETY: hii_database_protocol_ptr is valid and the layout GUID pointer references a static GUID.
        let status = unsafe {
            (hii_database_protocol.set_keyboard_layout)(
                hii_database_protocol_ptr,
                &layout::DEFAULT_KEYBOARD_LAYOUT_GUID as *const efi::Guid as *mut efi::Guid,
            )
        };
        if status.is_error() {
            log::error!("keyboard::install_default_layout: Failed to set keyboard layout: {:x?}", status);
            return Err(status.into());
        }

        Ok(())
    }

    // Registers for layout changes and picks up any layout already in the HII database. Returns whether a default
    // layout still needs to be installed. That install signals the layout change event, so the caller must do it
    // without holding a borrow of the handler (see `install_default_layout`).
    fn initialize_keyboard_layout(
        &self,
        controller: ControllerStateRef<crate::hid::HidDriver>,
    ) -> Result<bool, EfiError> {
        log::trace!("initialize_keyboard_layout: setting up keyboard layout");
        self.install_layout_change_event(controller)?;

        // Fake signal event to pick up any existing layout.
        self.on_layout_update();

        Ok(self.state.checked_lock()?.key_queue.layout().is_none())
    }

    // Sends HID output reports to the device.
    pub(crate) fn send_output_reports(
        &self,
        hid_io: &dyn HidIo,
        output_reports: Vec<(Option<ReportId>, Vec<u8>)>,
    ) -> Result<(), EfiError> {
        if !output_reports.is_empty() {
            log::trace!("send_output_reports: sending {:?} report(s)", output_reports.len());
        }
        for (id, output_report) in output_reports {
            let result = hid_io.set_output_report(id.map(|x| u32::from(x) as u8), &output_report);
            if let Err(result) = result {
                log::error!("send_output_reports: unexpected error sending output report: {:?}", result);
                return Err(result);
            }
        }
        Ok(())
    }

    /// Resets the keyboard driver state.
    pub fn reset(&self, extended_verification: bool) -> Result<(), EfiError> {
        let state = &mut *self.state.checked_lock()?;
        state.processor.reset(&mut state.key_queue, extended_verification);
        // Cancel any active repeat timer (processor reset cleared the repeat key).
        if let Some(repeat_timer_event) = state.repeat_timer_event
            && let Err(error) = self.services.timers.set_timer(repeat_timer_event, TimerType::Cancel)
        {
            log::error!("Failed to cancel repeat_timer during reset: {:?}", error);
        }
        Ok(())
    }

    /// Returns a clone of the keystroke at the front of the keystroke queue.
    pub fn peek_key(&self) -> Result<Option<protocols::simple_text_input_ex::KeyData>, EfiError> {
        Ok(self.state.checked_lock()?.key_queue.peek_key())
    }

    /// Removes and returns the keystroke at the front of the keystroke queue.
    pub fn pop_key(&self) -> Result<Option<protocols::simple_text_input_ex::KeyData>, EfiError> {
        Ok(self.state.checked_lock()?.key_queue.pop_key())
    }

    /// Returns the current key state (i.e. the SHIFT and TOGGLE state).
    pub fn get_key_state(&self) -> Result<protocols::simple_text_input_ex::KeyState, EfiError> {
        Ok(self.state.checked_lock()?.key_queue.init_key_state())
    }

    /// Sets the keyboard toggle state and sends updated LED reports to the device.
    pub(crate) fn set_key_toggle_state(&self, toggle_state: u8, hid_io: &dyn HidIo) -> Result<(), EfiError> {
        let output_reports = {
            let state = &mut *self.state.checked_lock()?;
            state.key_queue.set_key_toggle_state(toggle_state);
            let current_leds: BTreeSet<Usage> = state.key_queue.active_leds().iter().cloned().collect();
            if current_leds == state.processor.led_state {
                return Ok(());
            }
            state.processor.led_state = current_leds;
            state.processor.build_led_output_reports()
        };
        if let Err(e) = self.send_output_reports(hid_io, output_reports) {
            log::error!("set_key_toggle_state: failed to send LED reports: {:?}", e);
        }
        Ok(())
    }

    /// Registers a new key notify callback function.
    pub fn insert_key_notify_callback(
        &self,
        key_data: protocols::simple_text_input_ex::KeyData,
        key_notification_function: protocols::simple_text_input_ex::KeyNotifyFunction,
    ) -> Result<usize, EfiError> {
        let state = &mut *self.state.checked_lock()?;
        Ok(state.processor.insert_key_notify_callback(key_data, key_notification_function, &mut state.key_queue))
    }

    /// Unregisters a previously registered key notify callback function.
    pub fn remove_key_notify_callback(&self, notification_handle: usize) -> Result<(), EfiError> {
        let state = &mut *self.state.checked_lock()?;
        state.processor.remove_key_notify_callback(notification_handle, &mut state.key_queue)
    }

    /// Returns the set of keys that have pending callbacks.
    pub fn pending_callbacks(
        &self,
    ) -> Result<
        (Option<protocols::simple_text_input_ex::KeyData>, Vec<protocols::simple_text_input_ex::KeyNotifyFunction>),
        EfiError,
    > {
        let state = &mut *self.state.checked_lock()?;
        Ok(state.processor.pending_callbacks(&mut state.key_queue))
    }

    #[cfg(test)]
    pub fn set_layout(&self, layout: Option<layout::HiiKeyboardLayout>) {
        self.state.checked_lock().expect("test state lock must be available").key_queue.set_layout(layout)
    }

    #[cfg(test)]
    pub fn set_notify_event(&self, event: Option<Event>) {
        self.state.checked_lock().expect("test state lock must be available").key_notify_event = event;
    }

    #[cfg(test)]
    pub fn process_descriptor(&self, descriptor: ReportDescriptor) -> Result<(), EfiError> {
        self.state.checked_lock()?.processor.process_descriptor(descriptor)
    }

    #[cfg(test)]
    pub fn repeat_key(&self) -> Option<Usage> {
        self.state.checked_lock().expect("test state lock must be available").processor.repeat_key
    }

    // Handles the repeat timer event. When a repeatable key is held, this fires after the initial
    // delay (and then at the repeat rate) to re-enqueue the held key into the key queue.
    fn on_repeat_timer(&self) {
        let (key_notify_event, repeat_timer_event) = {
            let mut state = match self.state.checked_lock() {
                Ok(state) => state,
                Err(error) => {
                    log::error!("on_repeat_timer: cannot lock keyboard state: {error}");
                    return;
                }
            };
            let Some(repeat_usage) = state.processor.repeat_key else {
                return;
            };
            state.key_queue.keystroke(repeat_usage, key_queue::KeyAction::KeyDown);
            (state.key_notify_event.filter(|_| state.key_queue.peek_notify_key().is_some()), state.repeat_timer_event)
        };
        if let Some(key_notify_event) = key_notify_event {
            let _ = self.services.events.signal_event(key_notify_event);
        }

        // Re-arm the timer at the repeat rate for the next repeat.
        if let Some(repeat_timer_event) = repeat_timer_event
            && let Err(error) = self.services.timers.set_timer(repeat_timer_event, TimerType::Relative(REPEAT_KEY_RATE))
        {
            log::error!("on_repeat_timer: failed to re-arm repeat timer: {:?}", error);
        }
    }

    // Handles keyboard layout change events from the HII database.
    fn on_layout_update(&self) {
        log::trace!("on_layout_update: keyboard layout change event received");
        let Ok(hii_database_protocol_ptr) = Self::locate_hii_database(self.services) else {
            return;
        };

        // SAFETY: Dereferencing the protocol pointer returned from locate_protocol; null handled by the else branch.
        let Some(hii_database_protocol) = (unsafe { hii_database_protocol_ptr.as_ref() }) else {
            log::error!("on_layout_update: locate_protocol returned null pointer.");
            return;
        };

        // retrieve keyboard layout size
        let mut layout_buffer_len: u16 = 0;
        // SAFETY: hii_database_protocol_ptr is valid; null buffer is permitted here to query the required size.
        match unsafe {
            (hii_database_protocol.get_keyboard_layout)(
                hii_database_protocol_ptr,
                ptr::null_mut(),
                &mut layout_buffer_len as *mut u16,
                ptr::null_mut(),
            )
        } {
            efi::Status::NOT_FOUND => return,
            status if status != efi::Status::BUFFER_TOO_SMALL => {
                log::error!(
                    "on_layout_update: unexpected return from get_keyboard_layout when determining length: {:x?}",
                    status
                );
                return;
            }
            _ => (),
        }

        let mut keyboard_layout_buffer = vec![0u8; layout_buffer_len as usize];
        // SAFETY: keyboard_layout_buffer has layout_buffer_len bytes and is passed as the UEFI keyboard layout buffer.
        let status = unsafe {
            (hii_database_protocol.get_keyboard_layout)(
                hii_database_protocol_ptr,
                ptr::null_mut(),
                &mut layout_buffer_len as *mut u16,
                keyboard_layout_buffer.as_mut_ptr() as *mut protocols::hii_database::KeyboardLayout<0>,
            )
        };

        if status.is_error() {
            log::error!("Unexpected return from get_keyboard_layout: {:x?}", status);
            return;
        }

        match layout::keyboard_layout_from_buffer(&keyboard_layout_buffer) {
            Ok(keyboard_layout) => {
                log::trace!("on_layout_update: successfully parsed layout with {:?} keys", keyboard_layout.keys.len());
                match self.state.checked_lock() {
                    Ok(mut state) => state.key_queue.set_layout(Some(keyboard_layout)),
                    Err(error) => log::error!("on_layout_update: cannot lock keyboard state: {error}"),
                }
            }
            Err(_) => {
                log::error!("keyboard::on_layout_update: Could not parse keyboard layout buffer.");
            }
        }
    }
}

// Inserts the field's usage into the active key set if the field value is nonzero.
fn handle_variable_key(
    current_keys: &mut BTreeSet<Usage>,
    field: &VariableField,
    report: &[u8],
) -> Result<(), FieldAccessError> {
    if field.value(report)?.is_some_and(|value| value != 0) {
        current_keys.insert(field.usage);
    }
    Ok(())
}

// Resolves an array field value to a usage and inserts it into the active key set.
fn handle_array_key(
    current_keys: &mut BTreeSet<Usage>,
    field: &ArrayField,
    report: &[u8],
) -> Result<(), FieldAccessError> {
    if let Some(index) = field.value(report)?
        && index != 0
    {
        let mut index = (index as u32 - u32::from(field.logical_minimum)) as usize;
        let usage = field.usage_list.iter().find_map(|x| {
            let range_size = (x.end() - x.start()) as usize;
            if index <= range_size {
                x.range().nth(index)
            } else {
                index -= range_size;
                None
            }
        });
        if let Some(usage) = usage {
            current_keys.insert(Usage::from(usage));
        }
    }
    Ok(())
}

// Sets a single LED field in the output report buffer.
fn build_led_report(led_state: &BTreeSet<Usage>, field: &VariableField, report: &mut [u8]) {
    let status = field.set_field_value(led_state.contains(&field.usage).into(), report);
    if status.is_err() {
        log::warn!("build_led_report: failed to set field value: {:?}", status);
    }
}

// Notification function called when Ctrl-Alt-Delete is pressed.
// Any DEL key press triggers this callback; CTRL-ALT qualification is checked here to handle
// arbitrary left/right modifier combinations without needing separate registrations.
#[cfg(feature = "ctrl-alt-del")]
extern "efiapi" fn reset_notification_function(key_data: *mut protocols::simple_text_input_ex::KeyData) -> efi::Status {
    if key_data.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    // SAFETY: null-checked above, using read_unaligned to avoid any alignment issues.
    let key_data = unsafe { key_data.read_unaligned() };
    if key_data.key.scan_code != key_queue::SCAN_DELETE {
        return efi::Status::SUCCESS;
    }

    // Check that DEL is qualified with valid CTRL-ALT state.
    if key_data.key_state.key_shift_state & SHIFT_STATE_VALID == 0
        || key_data.key_state.key_shift_state & (LEFT_CONTROL_PRESSED | RIGHT_CONTROL_PRESSED) == 0
        || key_data.key_state.key_shift_state & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED) == 0
    {
        return efi::Status::SUCCESS;
    }

    log::warn!("Ctrl-Alt-Del pressed, resetting system.");
    let rt_ptr = crate::RUNTIME_SERVICES.load(core::sync::atomic::Ordering::SeqCst);
    // SAFETY: rt_ptr is loaded from a global atomic; null is handled by the if-let.
    if let Some(runtime_services) = unsafe { rt_ptr.as_ref() } {
        // SAFETY: runtime_services points to the firmware runtime services table set during component initialization.
        unsafe {
            (runtime_services.reset_system)(efi::RESET_COLD, efi::Status::SUCCESS, 0, core::ptr::null_mut());
        }
    }
    // reset_system should not return; if it does, there is nothing useful to do.
    efi::Status::SUCCESS
}

impl KeyboardHidHandler {
    /// Processes an input report from the device.
    pub(crate) fn receive_report(&self, report: &[u8], hid_io: &dyn HidIo) {
        log::trace!("keyboard::receive_report: {:?} bytes", report.len());
        let output_reports = {
            let mut guard = match self.state.checked_lock() {
                Ok(state) => state,
                Err(error) => {
                    log::error!("keyboard::receive_report: cannot lock keyboard state: {error}");
                    return;
                }
            };
            let state = &mut *guard;
            let processor = &mut state.processor;
            let kq = &mut state.key_queue;
            let result = processor.process_report(report, kq);

            // Handle key repeat logic for released and pressed keys. This is done here rather than in process_report
            // to avoid exposing the processor to UEFI services. The repeat key and timer are updated together under the
            // lock so the repeat timer callback (which takes the same lock) sees a consistent state.
            if !result.released_keys.is_empty() || !result.pressed_keys.is_empty() {
                // Determine the new repeat candidate: prefer a newly pressed repeatable key, otherwise hand off to a
                // still-held repeatable key if the current repeat key was released.
                let new_repeat_key = result.pressed_keys.iter().rev().find(|k| kq.is_repeatable_key(**k)).copied();

                let repeat_key_released =
                    processor.repeat_key.is_some_and(|repeat_usage| result.released_keys.contains(&repeat_usage));

                let next_repeat = if let Some(usage) = new_repeat_key {
                    Some(usage)
                } else if repeat_key_released {
                    processor.held_keys().iter().rev().find(|k| kq.is_repeatable_key(**k)).copied()
                } else {
                    None
                };

                // Apply the repeat state change with a single timer operation.
                if next_repeat.is_some() || repeat_key_released {
                    processor.repeat_key = next_repeat;
                    let timer_type = match next_repeat {
                        Some(_) => TimerType::Relative(REPEAT_KEY_DELAY),
                        None => TimerType::Cancel,
                    };
                    if let Some(repeat_timer_event) = state.repeat_timer_event
                        && let Err(error) = self.services.timers.set_timer(repeat_timer_event, timer_type)
                    {
                        log::error!("receive_report: failed to set repeat timer: {:?}", error);
                    }
                }
            }

            if result.should_signal_notify
                && let Some(key_notify_event) = state.key_notify_event
            {
                let _ = self.services.events.signal_event(key_notify_event);
            }
            result.output_reports
        };

        // Device I/O happens after the lock is released.
        if let Err(e) = self.send_output_reports(hid_io, output_reports) {
            log::error!("unexpected error sending output report: {:?}", e);
        }
    }
}

impl KeyboardHidHandler {
    /// Creates a fully initialized Keyboard HID handler for the given controller.
    ///
    /// The returned Box is stored in controller state; callbacks resolve it through that state.
    pub(crate) fn new(
        services: HidServices,
        controller: Handle,
        routing: &DescriptorRouting<'_>,
        controller_ref: ControllerStateRef<crate::hid::HidDriver>,
    ) -> Result<Box<Self>, EfiError> {
        let mut processor = KeyboardProcessor::new();
        let descriptor = routing.descriptor_for(&[CollectionKind::Keyboard]);
        processor.process_descriptor(descriptor)?;

        let receiver =
            Box::new(Self { services, state: TplMutex::new(services.tpl, Tpl::NOTIFY, KeyboardState::new(processor)) });

        let initialize = (|| {
            let handler = receiver.as_ref();
            handler.reset(true)?;
            handler.install_protocol_interfaces(controller_ref)?;
            if handler.initialize_keyboard_layout(controller_ref)? {
                log::trace!("KeyboardHidHandler::new: no existing layout found, installing default");
                KeyboardHidHandler::install_default_layout(services)?;
                handler.on_layout_update();
            }
            handler.install_repeat_timer(controller_ref)?;

            // Register Ctrl-Alt-Delete handler to reset the system. Register only for DEL scan code;
            // CTRL-ALT shift state is validated in the callback to handle any left/right combination.
            #[cfg(feature = "ctrl-alt-del")]
            {
                let reset_key_data = protocols::simple_text_input_ex::KeyData {
                    key: protocols::simple_text_input::InputKey { scan_code: key_queue::SCAN_DELETE, unicode_char: 0 },
                    key_state: protocols::simple_text_input_ex::KeyState { key_toggle_state: 0, key_shift_state: 0 },
                };
                handler.insert_key_notify_callback(reset_key_data, reset_notification_function)?;
            }
            Ok(())
        })();
        if let Err(status) = initialize {
            if !receiver.as_ref().teardown(controller) {
                log::error!("KeyboardHidHandler::new: retaining protocol contexts after failed initialization cleanup");
            }
            return Err(status);
        }

        Ok(receiver)
    }

    // Closes events and uninstalls protocols. Failed cleanup retains contexts and events for retry.
    fn teardown(&self, controller: Handle) -> bool {
        let mut released = true;
        // Close repeat timer first — its callback may reference protocol events.
        if let Err(status) = self.uninstall_repeat_timer() {
            log::error!("KeyboardHidHandler::teardown: Failed to close repeat_timer: {:?}", status);
            released = false;
        }
        if let Err(status) = self.uninstall_protocol_interfaces(controller) {
            log::error!("KeyboardHidHandler::teardown: Failed to uninstall protocol interfaces: {:?}", status);
            released = false;
        }
        if let Err(status) = self.uninstall_layout_change_event() {
            log::error!("KeyboardHidHandler::teardown: Failed to close layout_change_event: {:?}", status);
            released = false;
        }
        released
    }
}

impl HidReportReceiver for KeyboardHidHandler {
    fn receive_report(&self, report: &[u8], hid_io: &dyn HidIo) {
        KeyboardHidHandler::receive_report(self, report, hid_io)
    }
    fn shutdown(&self, controller: Handle) -> Result<(), EfiError> {
        if self.teardown(controller) { Ok(()) } else { Err(EfiError::DeviceError) }
    }
}

#[cfg(test)]
pub(crate) mod test {
    use alloc::vec;
    use core::ptr::NonNull;

    use hidparser::{
        ReportDescriptor, ReportField, VariableField,
        report_data_types::{ReportAttributes, Usage},
    };
    use r_efi::{efi, protocols};

    use super::*;

    pub(crate) struct TestKeyboard {
        harness: crate::hid_io::test::ManagedHarness,
        root: NonNull<KeyboardHidHandler>,
        source: Option<Box<crate::hid_io::test::Source>>,
    }

    impl TestKeyboard {
        pub(crate) fn new(services: HidServices) -> Self {
            let source = Box::new(crate::hid_io::test::Source::new(false));
            let harness = crate::hid_io::test::managed(&source, false, false);
            assert_eq!(harness.start(), efi::Status::SUCCESS);
            let receiver = Box::new(KeyboardHidHandler {
                services,
                state: TplMutex::new(services.tpl, Tpl::NOTIFY, KeyboardState::new(KeyboardProcessor::new())),
            });
            let root = NonNull::from(receiver.as_ref());
            harness.replace_receivers(vec![receiver]);
            Self { harness, root, source: Some(source) }
        }

        fn handler(&self) -> &KeyboardHidHandler {
            self
        }

        pub(crate) fn controller_ref(&self) -> ControllerStateRef<crate::hid::HidDriver> {
            self.harness.driver.state_ref(crate::test_stubs::test_handle(2))
        }

        fn set_key_toggle_state(&self, toggle_state: u8) {
            let _ = simple_text_in_ex::test::set_toggle_state(self, toggle_state);
        }

        pub(crate) fn begin_shutdown(&self) {
            self.harness.begin_shutdown();
        }
    }

    impl core::ops::Deref for TestKeyboard {
        type Target = KeyboardHidHandler;

        fn deref(&self) -> &Self::Target {
            // SAFETY: the fixture owns the source and ControllerDriver state, which retains the receiver until
            // fixture teardown.
            unsafe { self.root.as_ref() }
        }
    }

    impl Drop for TestKeyboard {
        fn drop(&mut self) {
            if self.harness.stop() != efi::Status::SUCCESS {
                // A failed Stop retains ControllerDriver state and its source usage.
                Box::leak(self.source.take().unwrap());
            }
        }
    }

    fn modifier_field(usage: u32, bit: u32) -> VariableField {
        VariableField {
            bits: bit..bit + 1,
            usage: Usage::from(usage),
            logical_minimum: 0.into(),
            logical_maximum: 1.into(),
            attributes: ReportAttributes::default(),
            ..Default::default()
        }
    }

    fn led_field(usage: u32, bit: u32) -> VariableField {
        VariableField {
            bits: bit..bit + 1,
            usage: Usage::from(usage),
            logical_minimum: 0.into(),
            logical_maximum: 1.into(),
            attributes: ReportAttributes::default(),
            ..Default::default()
        }
    }

    fn modifier_only_descriptor() -> ReportDescriptor {
        ReportDescriptor {
            input_reports: vec![hidparser::Report {
                report_id: None,
                size_in_bits: 8,
                fields: vec![
                    ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN, 0)),
                    ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN + 1, 1)),
                ],
            }],
            output_reports: vec![],
            bad_input_reports: vec![],
            bad_output_reports: vec![],
            features: vec![],
            bad_features: vec![],
            collections: vec![],
        }
    }

    // Keyboard application collection with 8 modifier inputs and 3 LED outputs padded to one byte.
    const KEYBOARD_WITH_LEDS_REPORT_DESCRIPTOR: [u8; 37] = [
        0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01,
        0x95, 0x08, 0x81, 0x02, 0x05, 0x08, 0x19, 0x01, 0x29, 0x03, 0x95, 0x03, 0x91, 0x02, 0x95, 0x05, 0x91, 0x01,
        0xc0,
    ];

    fn keyboard_with_leds_descriptor() -> ReportDescriptor {
        ReportDescriptor {
            input_reports: vec![hidparser::Report {
                report_id: None,
                size_in_bits: 8,
                fields: vec![ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN, 0))],
            }],
            output_reports: vec![hidparser::Report {
                report_id: None,
                size_in_bits: 8,
                fields: vec![
                    ReportField::Variable(led_field(LED_USAGE_MIN, 0)),
                    ReportField::Variable(led_field(LED_USAGE_MIN + 1, 1)),
                    ReportField::Variable(led_field(LED_USAGE_MIN + 2, 2)),
                ],
            }],
            bad_input_reports: vec![],
            bad_output_reports: vec![],
            features: vec![],
            bad_features: vec![],
            collections: vec![],
        }
    }

    fn keyboard_and_mouse_descriptor() -> ReportDescriptor {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x75, 0x01,       // REPORT_SIZE (1)
            0x95, 0x01,       // REPORT_COUNT (1)
            0x15, 0x00,       // LOGICAL_MINIMUM (0)
            0x25, 0x01,       // LOGICAL_MAXIMUM (1)
            0x05, 0x01,       // USAGE_PAGE (Generic Desktop)
            0x09, 0x06,       // USAGE (Keyboard)
            0xa1, 0x01,       // COLLECTION (Application)
            0x85, 0x01,       //   REPORT_ID (1)
            0x05, 0x07,       //   USAGE_PAGE (Keyboard/Keypad)
            0x09, 0xe0,       //   USAGE (Keyboard Left Control)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x05, 0x08,       //   USAGE_PAGE (LEDs)
            0x09, 0x01,       //   USAGE (Num Lock)
            0x91, 0x02,       //   OUTPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
            0x05, 0x01,       // USAGE_PAGE (Generic Desktop)
            0x09, 0x06,       // USAGE (Keyboard)
            0xa1, 0x01,       // COLLECTION (Application; second Keyboard TLC)
            0x05, 0x07,       //   USAGE_PAGE (Keyboard/Keypad)
            0x09, 0xe1,       //   USAGE (Keyboard Left Shift)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x05, 0x08,       //   USAGE_PAGE (LEDs)
            0x09, 0x02,       //   USAGE (Caps Lock)
            0x91, 0x02,       //   OUTPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
            0x05, 0x01,       // USAGE_PAGE (Generic Desktop)
            0x09, 0x02,       // USAGE (Mouse)
            0xa1, 0x01,       // COLLECTION (Application)
            0x05, 0x07,       //   USAGE_PAGE (Keyboard/Keypad)
            0x09, 0xe2,       //   USAGE (Keyboard Left Alt)
            0x81, 0x02,       //   INPUT (Data,Var,Abs)
            0x05, 0x08,       //   USAGE_PAGE (LEDs)
            0x09, 0x02,       //   USAGE (Caps Lock)
            0x91, 0x02,       //   OUTPUT (Data,Var,Abs)
            0xc0,             // END_COLLECTION
        ];
        let descriptor = hidparser::parse_report_descriptor(DESCRIPTOR).unwrap();
        DescriptorRouting::new(&descriptor).descriptor_for(&[CollectionKind::Keyboard])
    }

    fn empty_descriptor() -> ReportDescriptor {
        ReportDescriptor {
            input_reports: vec![hidparser::Report { report_id: None, size_in_bits: 0, fields: vec![] }],
            output_reports: vec![],
            bad_input_reports: vec![],
            bad_output_reports: vec![],
            features: vec![],
            bad_features: vec![],
            collections: vec![],
        }
    }

    fn led_only_descriptor() -> ReportDescriptor {
        ReportDescriptor {
            input_reports: vec![],
            output_reports: vec![hidparser::Report {
                report_id: None,
                size_in_bits: 8,
                fields: vec![ReportField::Variable(led_field(LED_USAGE_MIN, 0))],
            }],
            bad_input_reports: vec![],
            bad_output_reports: vec![],
            features: vec![],
            bad_features: vec![],
            collections: vec![],
        }
    }

    #[test]
    fn toggle_state_sends_led_reports_with_shared_source_and_without_state_lock() {
        let keyboard = TestKeyboard::new(crate::test_stubs::mock_services(|_, _, _| {}));
        keyboard.process_descriptor(keyboard_with_leds_descriptor()).unwrap();
        let root = keyboard.root;
        let binding = keyboard.harness.binding.clone();
        *keyboard.source.as_ref().unwrap().on_output_report.borrow_mut() = Some(Box::new(move || {
            // SAFETY: the ControllerDriver shared source borrow retains this fixture's keyboard receiver
            // during output.
            let handler = unsafe { root.as_ref() };
            assert!(handler.state.try_lock().is_ok());
            let binding = binding.get();
            assert_eq!(
                // SAFETY: the binding is ControllerDriver-owned and remains installed throughout this callback.
                unsafe { ((*binding).stop)(binding, crate::test_stubs::test_handle(2).as_raw(), 0, ptr::null_mut(),) },
                efi::Status::ACCESS_DENIED
            );
        }));
        let toggle =
            protocols::simple_text_input_ex::TOGGLE_STATE_VALID | protocols::simple_text_input_ex::CAPS_LOCK_ACTIVE;
        keyboard.set_key_toggle_state(toggle);
        assert_eq!(*keyboard.source.as_ref().unwrap().output_reports.borrow(), vec![vec![2]]);
        keyboard.set_key_toggle_state(toggle);
        assert_eq!(keyboard.source.as_ref().unwrap().output_reports.borrow().len(), 1);
    }

    #[test]
    fn toggle_state_does_not_use_source_while_controller_is_exclusively_borrowed() {
        let keyboard = TestKeyboard::new(crate::test_stubs::mock_services(|_, _, _| {}));
        keyboard.process_descriptor(keyboard_with_leds_descriptor()).unwrap();
        let toggle =
            protocols::simple_text_input_ex::TOGGLE_STATE_VALID | protocols::simple_text_input_ex::NUM_LOCK_ACTIVE;
        keyboard
            .harness
            .driver
            .with_state(crate::test_stubs::test_handle(2), |_| {
                assert_eq!(simple_text_in_ex::test::set_toggle_state(&keyboard, toggle), efi::Status::ACCESS_DENIED);
            })
            .unwrap();
        assert!(keyboard.source.as_ref().unwrap().output_reports.borrow().is_empty());
        keyboard.set_key_toggle_state(toggle);
        assert_eq!(*keyboard.source.as_ref().unwrap().output_reports.borrow(), vec![vec![1]]);
    }

    // --- processor defaults ---

    #[test]
    fn new_processor_has_defaults() {
        let processor = KeyboardProcessor::new();
        assert!(processor.input_reports.is_empty());
        assert!(processor.output_builders.is_empty());
        assert!(processor.report_keys.is_empty());
        assert!(processor.last_keys.is_empty());
        assert!(processor.current_keys.is_empty());
        assert!(processor.led_state.is_empty());
        assert!(processor.notification_callbacks.is_empty());
        assert_eq!(processor.next_notify_handle, 0);
    }

    // --- process_descriptor ---

    #[test]
    fn process_descriptor_with_modifier_fields_succeeds() {
        let mut processor = KeyboardProcessor::new();
        assert_eq!(processor.process_descriptor(modifier_only_descriptor()), Ok(()));
        assert_eq!(processor.input_reports.len(), 1);
        let report_data = processor.input_reports.values().next().unwrap();
        assert_eq!(report_data.relevant_variable_fields.len(), 2);
        assert!(report_data.relevant_array_fields.is_empty());
    }

    #[test]
    fn process_descriptor_with_leds_creates_output_builders() {
        let mut processor = KeyboardProcessor::new();
        assert_eq!(processor.process_descriptor(keyboard_with_leds_descriptor()), Ok(()));
        assert_eq!(processor.input_reports.len(), 1);
        assert_eq!(processor.output_builders.len(), 1);
        assert_eq!(processor.output_builders[0].relevant_variable_fields.len(), 3);
    }

    #[test]
    fn process_descriptor_with_no_relevant_fields_returns_unsupported() {
        let mut processor = KeyboardProcessor::new();
        assert_eq!(processor.process_descriptor(empty_descriptor()), Err(EfiError::Unsupported));
    }

    #[test]
    fn process_descriptor_with_only_led_output_fields_succeeds() {
        let mut processor = KeyboardProcessor::new();
        assert_eq!(processor.process_descriptor(led_only_descriptor()), Ok(()));
        assert!(processor.input_reports.is_empty());
        assert_eq!(processor.output_builders.len(), 1);
    }

    // --- reset ---

    #[test]
    fn reset_clears_keys_and_state() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        processor.last_keys.insert(Usage::from(0x00070004));
        processor.current_keys.insert(Usage::from(0x00070005));
        processor.report_keys.insert(None, BTreeSet::from([Usage::from(0x00070006)]));
        processor.led_state.insert(Usage::from(LED_USAGE_MIN));

        processor.reset(&mut kq, true);

        assert!(processor.last_keys.is_empty());
        assert!(processor.current_keys.is_empty());
        assert!(processor.report_keys.is_empty());
        assert!(processor.led_state.is_empty());
    }

    #[test]
    fn reset_non_extended_preserves_led_state() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        processor.led_state.insert(Usage::from(LED_USAGE_MIN));

        processor.reset(&mut kq, false);

        assert!(!processor.led_state.is_empty());
    }

    // --- key queue ---

    #[test]
    fn peek_key_returns_none_on_empty_queue() {
        let kq = key_queue::KeyQueue::default();
        assert!(kq.peek_key().is_none());
    }

    #[test]
    fn pop_key_returns_none_on_empty_queue() {
        let mut kq = key_queue::KeyQueue::default();
        assert!(kq.pop_key().is_none());
    }

    #[test]
    fn get_key_state_returns_initial_state() {
        let kq = key_queue::KeyQueue::default();
        let state = kq.init_key_state();
        assert_eq!(state.key_shift_state, protocols::simple_text_input_ex::SHIFT_STATE_VALID);
        assert_eq!(state.key_toggle_state, protocols::simple_text_input_ex::TOGGLE_STATE_VALID);
    }

    #[test]
    fn set_key_toggle_state_updates_state() {
        let mut kq = key_queue::KeyQueue::default();
        let toggle =
            protocols::simple_text_input_ex::TOGGLE_STATE_VALID | protocols::simple_text_input_ex::CAPS_LOCK_ACTIVE;
        kq.set_key_toggle_state(toggle);
        let state = kq.init_key_state();
        assert_ne!(state.key_toggle_state & protocols::simple_text_input_ex::CAPS_LOCK_ACTIVE, 0);
    }

    // --- key notify callbacks ---

    extern "efiapi" fn dummy_callback(_key: *mut protocols::simple_text_input_ex::KeyData) -> efi::Status {
        efi::Status::SUCCESS
    }

    #[test]
    fn insert_key_notify_returns_handle() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        let key_data: protocols::simple_text_input_ex::KeyData = Default::default();
        let handle = processor.insert_key_notify_callback(key_data, dummy_callback, &mut kq);
        assert!(handle > 0);
        assert_eq!(processor.notification_callbacks.len(), 1);
    }

    #[test]
    fn insert_duplicate_notify_returns_same_handle() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        let key_data: protocols::simple_text_input_ex::KeyData = Default::default();
        let handle1 = processor.insert_key_notify_callback(key_data, dummy_callback, &mut kq);
        let handle2 = processor.insert_key_notify_callback(key_data, dummy_callback, &mut kq);
        assert_eq!(handle1, handle2);
        assert_eq!(processor.notification_callbacks.len(), 1);
    }

    #[test]
    fn remove_key_notify_succeeds() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        let key_data: protocols::simple_text_input_ex::KeyData = Default::default();
        let handle = processor.insert_key_notify_callback(key_data, dummy_callback, &mut kq);
        assert_eq!(processor.remove_key_notify_callback(handle, &mut kq), Ok(()));
        assert!(processor.notification_callbacks.is_empty());
    }

    #[test]
    fn remove_key_notify_invalid_returns_error() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        assert_eq!(processor.remove_key_notify_callback(42, &mut kq), Err(EfiError::InvalidParameter));
    }

    #[test]
    fn pending_callbacks_returns_none_when_empty() {
        let processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        let (key, callbacks) = processor.pending_callbacks(&mut kq);
        assert!(key.is_none());
        assert!(callbacks.is_empty());
    }

    // --- LED reports ---

    #[test]
    fn build_led_output_reports_reflects_led_state() {
        let mut processor = KeyboardProcessor::new();
        processor.process_descriptor(keyboard_with_leds_descriptor()).unwrap();

        // Set num_lock LED active
        processor.led_state.insert(Usage::from(LED_USAGE_MIN));

        let reports = processor.build_led_output_reports();
        assert_eq!(reports.len(), 1);
        let (id, report) = &reports[0];
        assert!(id.is_none());
        assert_eq!(report.len(), 1);
        assert_eq!(report[0] & 0x01, 0x01); // bit 0 = num lock
    }

    #[test]
    fn build_led_output_reports_empty_without_descriptor() {
        let processor = KeyboardProcessor::new();
        let reports = processor.build_led_output_reports();
        assert!(reports.is_empty());
    }

    #[test]
    fn process_report_skips_led_output_when_led_state_unchanged() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        processor.process_descriptor(keyboard_with_leds_descriptor()).unwrap();

        // Press modifier (key state changes, but LED state stays empty).
        let result = processor.process_report(&[0x01], &mut kq);
        assert!(result.output_reports.is_empty());

        // Release modifier (key state changes again, LED state still empty).
        let result = processor.process_report(&[0x00], &mut kq);
        assert!(result.output_reports.is_empty());
    }

    #[test]
    fn process_report_sends_led_output_when_led_state_changes() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        processor.process_descriptor(keyboard_with_leds_descriptor()).unwrap();

        // Simulate a prior LED state (e.g. num lock was on).
        processor.led_state.insert(Usage::from(LED_USAGE_MIN));

        // Press modifier — key state changes and kq reports no active LEDs,
        // which differs from the pre-set led_state, so output reports are sent.
        let result = processor.process_report(&[0x01], &mut kq);
        assert!(!result.output_reports.is_empty());

        // LED state is now synchronized; same key change should not resend.
        let result = processor.process_report(&[0x00], &mut kq);
        assert!(result.output_reports.is_empty());
    }

    // --- process_descriptor edge cases ---

    #[test]
    fn process_descriptor_multiple_input_reports_without_ids_returns_error() {
        let mut processor = KeyboardProcessor::new();
        let descriptor = ReportDescriptor {
            input_reports: vec![
                hidparser::Report {
                    report_id: None,
                    size_in_bits: 8,
                    fields: vec![ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN, 0))],
                },
                hidparser::Report {
                    report_id: None,
                    size_in_bits: 8,
                    fields: vec![ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN + 1, 0))],
                },
            ],
            output_reports: vec![],
            bad_input_reports: vec![],
            bad_output_reports: vec![],
            features: vec![],
            bad_features: vec![],
            collections: vec![],
        };
        assert_eq!(processor.process_descriptor(descriptor), Err(EfiError::DeviceError));
    }

    #[test]
    fn process_descriptor_multiple_output_reports_without_ids_returns_error() {
        let mut processor = KeyboardProcessor::new();
        let descriptor = ReportDescriptor {
            input_reports: vec![hidparser::Report {
                report_id: None,
                size_in_bits: 8,
                fields: vec![ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN, 0))],
            }],
            output_reports: vec![
                hidparser::Report {
                    report_id: None,
                    size_in_bits: 8,
                    fields: vec![ReportField::Variable(led_field(LED_USAGE_MIN, 0))],
                },
                hidparser::Report {
                    report_id: None,
                    size_in_bits: 8,
                    fields: vec![ReportField::Variable(led_field(LED_USAGE_MIN + 1, 0))],
                },
            ],
            bad_input_reports: vec![],
            bad_output_reports: vec![],
            features: vec![],
            bad_features: vec![],
            collections: vec![],
        };
        assert_eq!(processor.process_descriptor(descriptor), Err(EfiError::DeviceError));
    }

    #[test]
    fn process_descriptor_with_array_fields_succeeds() {
        let mut processor = KeyboardProcessor::new();
        let descriptor = ReportDescriptor {
            input_reports: vec![hidparser::Report {
                report_id: None,
                size_in_bits: 8,
                fields: vec![ReportField::Array(hidparser::ArrayField {
                    bits: 0..8,
                    usage_list: vec![hidparser::report_data_types::UsageRange::from(
                        KEYBOARD_USAGE_MIN..=KEYBOARD_USAGE_MAX,
                    )],
                    logical_minimum: 0.into(),
                    logical_maximum: 0x65.into(),
                    ..Default::default()
                })],
            }],
            output_reports: vec![],
            bad_input_reports: vec![],
            bad_output_reports: vec![],
            features: vec![],
            bad_features: vec![],
            collections: vec![],
        };
        assert_eq!(processor.process_descriptor(descriptor), Ok(()));
        assert_eq!(processor.input_reports.len(), 1);
        let report_data = processor.input_reports.values().next().unwrap();
        assert_eq!(report_data.relevant_array_fields.len(), 1);
    }

    // --- process_report edge cases ---

    #[test]
    fn process_report_empty_returns_no_output() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        processor.process_descriptor(modifier_only_descriptor()).unwrap();
        let result = processor.process_report(&[], &mut kq);
        assert!(result.output_reports.is_empty());
        assert!(!result.should_signal_notify);
    }

    #[test]
    fn process_report_unregistered_report_id_is_ignored() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        let report_id = hidparser::report_data_types::ReportId::from(&[0x01][..]);
        let descriptor = ReportDescriptor {
            input_reports: vec![hidparser::Report {
                report_id: Some(report_id),
                size_in_bits: 8,
                fields: vec![ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN, 0))],
            }],
            output_reports: vec![],
            bad_input_reports: vec![],
            bad_output_reports: vec![],
            features: vec![],
            bad_features: vec![],
            collections: vec![],
        };
        processor.process_descriptor(descriptor).unwrap();
        // Send a report with a different report ID (0x02)
        let result = processor.process_report(&[0x02, 0x00], &mut kq);
        assert!(result.output_reports.is_empty());
    }

    #[test]
    fn process_report_rejects_short_reports_and_ignores_trailing_bytes() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        let report_id = hidparser::report_data_types::ReportId::from(&[0x01][..]);
        let descriptor = ReportDescriptor {
            input_reports: vec![hidparser::Report {
                report_id: Some(report_id),
                size_in_bits: 8,
                fields: vec![ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN, 0))],
            }],
            output_reports: vec![],
            bad_input_reports: vec![],
            bad_output_reports: vec![],
            features: vec![],
            bad_features: vec![],
            collections: vec![],
        };
        processor.process_descriptor(descriptor).unwrap();

        processor.process_report(&[0x01, 0x01, 0xff], &mut kq);
        assert!(processor.held_keys().contains(&Usage::from(KEYBOARD_MODIFIER_USAGE_MIN)));

        let result = processor.process_report(&[0x01], &mut kq);
        assert!(result.released_keys.is_empty());
        assert!(processor.held_keys().contains(&Usage::from(KEYBOARD_MODIFIER_USAGE_MIN)));
    }

    #[test]
    fn process_report_key_press_and_release_queues_keystrokes() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        kq.set_layout(Some(crate::keyboard::layout::get_default_keyboard_layout()));
        processor.process_descriptor(modifier_only_descriptor()).unwrap();

        // Press left ctrl (bit 0)
        processor.process_report(&[0x01], &mut kq);
        // Release left ctrl
        processor.process_report(&[0x00], &mut kq);

        // Key state should reflect ctrl was pressed then released.
        let state = kq.init_key_state();
        assert_eq!(state.key_shift_state, protocols::simple_text_input_ex::SHIFT_STATE_VALID);
    }

    #[test]
    fn process_report_same_report_twice_does_not_re_queue() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        kq.set_layout(Some(crate::keyboard::layout::get_default_keyboard_layout()));
        processor.process_descriptor(modifier_only_descriptor()).unwrap();

        // Press key
        processor.process_report(&[0x01], &mut kq);
        // Same report again — no change in state
        let result = processor.process_report(&[0x01], &mut kq);
        assert!(result.output_reports.is_empty());
        assert!(!result.should_signal_notify);
    }

    #[test]
    fn processor_filters_keys_and_leds_to_keyboard_collections() {
        let descriptor = keyboard_and_mouse_descriptor();
        assert_eq!(descriptor.input_reports[0].size_in_bits, 3);
        assert_eq!(descriptor.input_reports[0].fields.len(), 2);
        assert_eq!(descriptor.output_reports[0].size_in_bits, 3);
        assert_eq!(descriptor.output_reports[0].fields.len(), 2);

        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        processor.process_descriptor(descriptor).unwrap();
        processor.process_report(&[1, 0x07], &mut kq);
        assert_eq!(
            processor.held_keys(),
            &BTreeSet::from([Usage::from(KEYBOARD_MODIFIER_USAGE_MIN), Usage::from(KEYBOARD_MODIFIER_USAGE_MIN + 1),])
        );
        assert!(!processor.held_keys().contains(&Usage::from(KEYBOARD_MODIFIER_USAGE_MIN + 2)));

        processor.process_report(&[1, 0x06], &mut kq);
        assert_eq!(processor.held_keys(), &BTreeSet::from([Usage::from(KEYBOARD_MODIFIER_USAGE_MIN + 1)]));

        processor.led_state.insert(Usage::from(LED_USAGE_MIN));
        processor.led_state.insert(Usage::from(LED_USAGE_MIN + 1));
        let reports = processor.build_led_output_reports();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].0, Some(ReportId::from(1u32)));
        assert_eq!(reports[0].1, [0x03]);
    }

    #[test]
    fn held_keys_are_aggregated_across_input_reports() {
        let key = modifier_field(KEYBOARD_MODIFIER_USAGE_MIN, 0);
        let descriptor = ReportDescriptor {
            input_reports: vec![
                hidparser::Report {
                    report_id: Some(ReportId::from(1u32)),
                    size_in_bits: 8,
                    fields: vec![ReportField::Variable(key.clone())],
                },
                hidparser::Report {
                    report_id: Some(ReportId::from(2u32)),
                    size_in_bits: 8,
                    fields: vec![ReportField::Variable(key)],
                },
            ],
            output_reports: vec![],
            bad_input_reports: vec![],
            bad_output_reports: vec![],
            features: vec![],
            bad_features: vec![],
            collections: vec![],
        };
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        processor.process_descriptor(descriptor).unwrap();

        let first_press = processor.process_report(&[1, 1], &mut kq);
        assert_eq!(first_press.pressed_keys, [Usage::from(KEYBOARD_MODIFIER_USAGE_MIN)]);

        let second_press = processor.process_report(&[2, 1], &mut kq);
        assert!(second_press.pressed_keys.is_empty());

        let first_release = processor.process_report(&[1, 0], &mut kq);
        assert!(first_release.released_keys.is_empty());
        assert!(processor.held_keys().contains(&Usage::from(KEYBOARD_MODIFIER_USAGE_MIN)));

        let second_release = processor.process_report(&[2, 0], &mut kq);
        assert_eq!(second_release.released_keys, [Usage::from(KEYBOARD_MODIFIER_USAGE_MIN)]);
        assert!(processor.held_keys().is_empty());
    }

    #[test]
    fn invalid_report_keeps_previous_keys_and_null_value_is_accepted() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        processor.process_descriptor(modifier_only_descriptor()).unwrap();

        let field = &mut processor.input_reports.get_mut(&None).unwrap().relevant_variable_fields[0].field;
        field.logical_maximum = 0.into();
        field.attributes.null_state = true;
        processor.process_report(&[1], &mut kq);
        assert!(processor.held_keys().is_empty());

        let field = &mut processor.input_reports.get_mut(&None).unwrap().relevant_variable_fields[0].field;
        field.logical_maximum = 1.into();
        field.attributes.null_state = false;
        processor.process_report(&[1], &mut kq);
        assert!(processor.held_keys().contains(&Usage::from(KEYBOARD_MODIFIER_USAGE_MIN)));

        let field = &mut processor.input_reports.get_mut(&None).unwrap().relevant_variable_fields[0].field;
        field.logical_maximum = 0.into();
        field.attributes.null_state = true;
        let result = processor.process_report(&[1], &mut kq);
        assert_eq!(result.released_keys, [Usage::from(KEYBOARD_MODIFIER_USAGE_MIN)]);
        assert!(processor.held_keys().is_empty());

        let field = &mut processor.input_reports.get_mut(&None).unwrap().relevant_variable_fields[0].field;
        field.logical_maximum = 1.into();
        field.attributes.null_state = false;
        processor.process_report(&[1], &mut kq);
        assert!(processor.held_keys().contains(&Usage::from(KEYBOARD_MODIFIER_USAGE_MIN)));

        let field = &mut processor.input_reports.get_mut(&None).unwrap().relevant_variable_fields[0].field;
        field.logical_maximum = 0.into();
        let result = processor.process_report(&[1], &mut kq);
        assert!(result.released_keys.is_empty());
        assert!(processor.held_keys().contains(&Usage::from(KEYBOARD_MODIFIER_USAGE_MIN)));
    }

    #[test]
    fn process_report_with_notify_key_sets_signal() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        kq.set_layout(Some(crate::keyboard::layout::get_default_keyboard_layout()));
        processor.process_descriptor(modifier_only_descriptor()).unwrap();

        // Enable partial key support so modifier-only keys get enqueued
        kq.set_key_toggle_state(
            protocols::simple_text_input_ex::TOGGLE_STATE_VALID | protocols::simple_text_input_ex::KEY_STATE_EXPOSED,
        );

        // Register a notification for left ctrl
        let mut reg_key: protocols::simple_text_input_ex::KeyData = Default::default();
        reg_key.key_state.key_shift_state =
            protocols::simple_text_input_ex::SHIFT_STATE_VALID | protocols::simple_text_input_ex::LEFT_CONTROL_PRESSED;
        processor.insert_key_notify_callback(reg_key, dummy_callback, &mut kq);

        // Press left ctrl
        let result = processor.process_report(&[0x01], &mut kq);
        assert!(result.should_signal_notify);
    }

    // --- pending_callbacks ---

    #[test]
    fn pending_callbacks_returns_matching_callbacks() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        kq.set_layout(Some(crate::keyboard::layout::get_default_keyboard_layout()));
        processor.process_descriptor(modifier_only_descriptor()).unwrap();

        kq.set_key_toggle_state(
            protocols::simple_text_input_ex::TOGGLE_STATE_VALID | protocols::simple_text_input_ex::KEY_STATE_EXPOSED,
        );

        let mut reg_key: protocols::simple_text_input_ex::KeyData = Default::default();
        reg_key.key_state.key_shift_state =
            protocols::simple_text_input_ex::SHIFT_STATE_VALID | protocols::simple_text_input_ex::LEFT_CONTROL_PRESSED;
        processor.insert_key_notify_callback(reg_key, dummy_callback, &mut kq);

        // Press left ctrl
        processor.process_report(&[0x01], &mut kq);

        let (key, callbacks) = processor.pending_callbacks(&mut kq);
        assert!(key.is_some());
        assert_eq!(callbacks.len(), 1);
    }

    // --- remove_key_notify with shared key ---

    #[test]
    fn remove_key_notify_keeps_key_if_other_callback_remains() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        let key_data: protocols::simple_text_input_ex::KeyData = Default::default();
        let handle1 = processor.insert_key_notify_callback(key_data, dummy_callback, &mut kq);
        let handle2 = processor.insert_key_notify_callback(key_data, dummy_callback2, &mut kq);
        assert_ne!(handle1, handle2);
        // Remove first callback — key should remain since second still exists
        assert_eq!(processor.remove_key_notify_callback(handle1, &mut kq), Ok(()));
        assert_eq!(processor.notification_callbacks.len(), 1);
    }

    extern "efiapi" fn dummy_callback2(_key: *mut protocols::simple_text_input_ex::KeyData) -> efi::Status {
        efi::Status::NOT_READY
    }

    // --- handle_variable_key tests ---

    #[test]
    fn handle_variable_key_inserts_usage_when_nonzero() {
        let mut keys = BTreeSet::new();
        let field = modifier_field(KEYBOARD_MODIFIER_USAGE_MIN, 0);
        // Byte 0 bit 0 set → nonzero → usage inserted
        handle_variable_key(&mut keys, &field, &[0x01]).unwrap();
        assert!(keys.contains(&Usage::from(KEYBOARD_MODIFIER_USAGE_MIN)));
    }

    #[test]
    fn handle_variable_key_does_nothing_when_zero() {
        let mut keys = BTreeSet::new();
        let field = modifier_field(KEYBOARD_MODIFIER_USAGE_MIN, 0);
        handle_variable_key(&mut keys, &field, &[0x00]).unwrap();
        assert!(keys.is_empty());
    }

    // --- handle_array_key tests ---

    #[test]
    fn handle_array_key_inserts_usage_for_valid_index() {
        let mut keys = BTreeSet::new();
        let field = hidparser::ArrayField {
            bits: 0..8,
            usage_list: vec![hidparser::report_data_types::UsageRange::from(KEYBOARD_USAGE_MIN..=KEYBOARD_USAGE_MAX)],
            logical_minimum: 0.into(),
            logical_maximum: 0x65.into(),
            ..Default::default()
        };
        // Report value 4 → index 4 from logical_minimum 0 → usage KEYBOARD_USAGE_MIN + 4
        handle_array_key(&mut keys, &field, &[0x04]).unwrap();
        assert_eq!(keys.len(), 1);
        assert!(keys.contains(&Usage::from(KEYBOARD_USAGE_MIN + 4)));
    }

    #[test]
    fn handle_array_key_does_nothing_when_zero() {
        let mut keys = BTreeSet::new();
        let field = hidparser::ArrayField {
            bits: 0..8,
            usage_list: vec![hidparser::report_data_types::UsageRange::from(KEYBOARD_USAGE_MIN..=KEYBOARD_USAGE_MAX)],
            logical_minimum: 0.into(),
            logical_maximum: 0x65.into(),
            ..Default::default()
        };
        handle_array_key(&mut keys, &field, &[0x00]).unwrap();
        assert!(keys.is_empty());
    }

    #[test]
    fn handle_variable_key_ignores_null_and_reports_invalid_values() {
        let mut keys = BTreeSet::new();
        let mut field = modifier_field(KEYBOARD_MODIFIER_USAGE_MIN, 0);
        field.logical_maximum = 0.into();
        field.attributes.null_state = true;
        assert_eq!(handle_variable_key(&mut keys, &field, &[0x01]), Ok(()));
        assert!(keys.is_empty());

        field.attributes.null_state = false;
        assert_eq!(handle_variable_key(&mut keys, &field, &[0x01]), Err(FieldAccessError::InvalidFieldValue));
        assert!(keys.is_empty());
    }

    #[test]
    fn handle_array_key_ignores_null_slots_and_reports_invalid_values() {
        let mut keys = BTreeSet::new();
        let mut field = hidparser::ArrayField {
            bits: 0..8,
            usage_list: vec![hidparser::report_data_types::UsageRange::from(KEYBOARD_USAGE_MIN..=KEYBOARD_USAGE_MAX)],
            logical_minimum: 0.into(),
            logical_maximum: 0x65.into(),
            ..Default::default()
        };
        field.attributes.null_state = true;
        assert_eq!(handle_array_key(&mut keys, &field, &[0xff]), Ok(()));
        assert!(keys.is_empty());

        field.attributes.null_state = false;
        assert_eq!(handle_array_key(&mut keys, &field, &[0xff]), Err(FieldAccessError::InvalidFieldValue));
        assert!(keys.is_empty());
    }

    // --- build_led_report tests ---

    #[test]
    fn build_led_report_sets_field_when_usage_present() {
        let mut led_state = BTreeSet::new();
        led_state.insert(Usage::from(LED_USAGE_MIN));
        let field = led_field(LED_USAGE_MIN, 0);
        let mut report = [0u8; 1];
        build_led_report(&led_state, &field, &mut report);
        assert_ne!(report[0] & 0x01, 0);
    }

    #[test]
    fn build_led_report_clears_field_when_usage_absent() {
        let led_state = BTreeSet::new();
        let field = led_field(LED_USAGE_MIN, 0);
        let mut report = [0xFFu8; 1];
        build_led_report(&led_state, &field, &mut report);
        assert_eq!(report[0] & 0x01, 0);
    }

    // --- process_report with array fields ---

    #[test]
    fn process_report_with_array_field_handles_key_press() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        kq.set_layout(Some(crate::keyboard::layout::get_default_keyboard_layout()));

        let descriptor = ReportDescriptor {
            input_reports: vec![hidparser::Report {
                report_id: None,
                size_in_bits: 8,
                fields: vec![ReportField::Array(hidparser::ArrayField {
                    bits: 0..8,
                    usage_list: vec![hidparser::report_data_types::UsageRange::from(
                        KEYBOARD_USAGE_MIN..=KEYBOARD_USAGE_MAX,
                    )],
                    logical_minimum: 0.into(),
                    logical_maximum: 0x65.into(),
                    ..Default::default()
                })],
            }],
            output_reports: vec![],
            bad_input_reports: vec![],
            bad_output_reports: vec![],
            features: vec![],
            bad_features: vec![],
            collections: vec![],
        };
        processor.process_descriptor(descriptor).unwrap();

        // Report value 0x04 → index 4 in usage range → produces a keystroke
        processor.process_report(&[0x04], &mut kq);
        let key_data = kq.pop_key().unwrap();
        assert_ne!(key_data.key.unicode_char, 0);
    }

    #[test]
    fn process_report_key_release_produces_key_up() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        kq.set_layout(Some(crate::keyboard::layout::get_default_keyboard_layout()));
        processor.process_descriptor(modifier_only_descriptor()).unwrap();

        // Press left shift
        processor.process_report(&[0x02], &mut kq);
        // Release it
        processor.process_report(&[0x00], &mut kq);

        // After release, the init_key_state should show shift no longer pressed
        let state = kq.init_key_state();
        assert_eq!(state.key_shift_state & protocols::simple_text_input_ex::LEFT_SHIFT_PRESSED, 0);
    }

    #[test]
    fn process_report_report_length_mismatch_still_processes() {
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        kq.set_layout(Some(crate::keyboard::layout::get_default_keyboard_layout()));
        processor.process_descriptor(modifier_only_descriptor()).unwrap();

        // Send 2 bytes when descriptor expects 1 — should still process without error
        processor.process_report(&[0x01, 0x00], &mut kq);
    }

    #[test]
    fn process_report_with_report_id_strips_id_byte() {
        let report_id = hidparser::report_data_types::ReportId::from(&[0x01][..]);
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        kq.set_layout(Some(crate::keyboard::layout::get_default_keyboard_layout()));
        let descriptor = ReportDescriptor {
            input_reports: vec![hidparser::Report {
                report_id: Some(report_id),
                size_in_bits: 8,
                fields: vec![ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN, 0))],
            }],
            output_reports: vec![],
            bad_input_reports: vec![],
            bad_output_reports: vec![],
            features: vec![],
            bad_features: vec![],
            collections: vec![],
        };
        processor.process_descriptor(descriptor).unwrap();

        // Report with ID byte + modifier data
        processor.process_report(&[0x01, 0x01], &mut kq);
        let state = kq.init_key_state();
        assert_ne!(state.key_shift_state & protocols::simple_text_input_ex::LEFT_CONTROL_PRESSED, 0);
    }

    #[test]
    fn process_report_with_report_id_and_empty_data_is_no_op() {
        let report_id = hidparser::report_data_types::ReportId::from(&[0x01][..]);
        let mut processor = KeyboardProcessor::new();
        let mut kq = key_queue::KeyQueue::default();
        let descriptor = ReportDescriptor {
            input_reports: vec![hidparser::Report {
                report_id: Some(report_id),
                size_in_bits: 8,
                fields: vec![ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN, 0))],
            }],
            output_reports: vec![],
            bad_input_reports: vec![],
            bad_output_reports: vec![],
            features: vec![],
            bad_features: vec![],
            collections: vec![],
        };
        processor.process_descriptor(descriptor).unwrap();

        // Only report ID byte, no data
        let result = processor.process_report(&[0x01], &mut kq);
        assert!(!result.should_signal_notify);
    }

    #[test]
    fn process_descriptor_with_padding_field_ignores_it() {
        let mut processor = KeyboardProcessor::new();
        let descriptor = ReportDescriptor {
            input_reports: vec![hidparser::Report {
                report_id: None,
                size_in_bits: 16,
                fields: vec![
                    ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN, 0)),
                    ReportField::Padding(hidparser::PaddingField { bits: 8..16 }),
                ],
            }],
            output_reports: vec![],
            bad_input_reports: vec![],
            bad_output_reports: vec![],
            features: vec![],
            bad_features: vec![],
            collections: vec![],
        };
        assert_eq!(processor.process_descriptor(descriptor), Ok(()));
        let report_data = processor.input_reports.values().next().unwrap();
        assert_eq!(report_data.relevant_variable_fields.len(), 1);
    }

    #[test]
    fn process_descriptor_output_array_field_ignored() {
        let mut processor = KeyboardProcessor::new();
        let descriptor = ReportDescriptor {
            input_reports: vec![hidparser::Report {
                report_id: None,
                size_in_bits: 8,
                fields: vec![ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN, 0))],
            }],
            output_reports: vec![hidparser::Report {
                report_id: None,
                size_in_bits: 8,
                fields: vec![ReportField::Array(hidparser::ArrayField { bits: 0..8, ..Default::default() })],
            }],
            bad_input_reports: vec![],
            bad_output_reports: vec![],
            features: vec![],
            bad_features: vec![],
            collections: vec![],
        };
        assert_eq!(processor.process_descriptor(descriptor), Ok(()));
        assert!(processor.output_builders.is_empty());
    }

    #[test]
    fn build_led_output_reports_produces_correct_output() {
        let mut processor = KeyboardProcessor::new();
        processor.process_descriptor(keyboard_with_leds_descriptor()).unwrap();
        // Set LED state to include num lock LED
        processor.led_state.insert(Usage::from(LED_USAGE_MIN));

        let reports = processor.build_led_output_reports();
        assert!(!reports.is_empty());
        let (_, report_data) = &reports[0];
        // First bit should be set for the LED
        assert_ne!(report_data[0] & 0x01, 0);
    }

    #[cfg(feature = "ctrl-alt-del")]
    mod ctrl_alt_del_tests {
        use super::*;
        use core::sync::atomic::{AtomicBool, Ordering};
        use r_efi::protocols::simple_text_input_ex::{
            KeyData, KeyState, LEFT_ALT_PRESSED, LEFT_CONTROL_PRESSED, RIGHT_ALT_PRESSED, RIGHT_CONTROL_PRESSED,
            SHIFT_STATE_VALID,
        };

        static RESET_CALLED: AtomicBool = AtomicBool::new(false);
        static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

        extern "efiapi" fn mock_reset_system(
            _reset_type: efi::ResetType,
            _status: efi::Status,
            _data_size: usize,
            _data: *mut core::ffi::c_void,
        ) {
            RESET_CALLED.store(true, Ordering::SeqCst);
        }

        fn make_key_data(scan_code: u16, shift_state: u32) -> KeyData {
            KeyData {
                key: protocols::simple_text_input::InputKey { scan_code, unicode_char: 0 },
                key_state: KeyState { key_shift_state: shift_state, key_toggle_state: 0 },
            }
        }

        // Acquires the test lock, installs a mock RuntimeServices, runs the closure,
        // and cleans up. Serializes access to the shared RUNTIME_SERVICES and RESET_CALLED globals.
        fn with_mock_runtime_services<F: Fn() + std::panic::RefUnwindSafe>(f: F) {
            let _guard = TEST_LOCK.lock().unwrap();
            let rt = Box::leak(Box::new(core::mem::MaybeUninit::<efi::RuntimeServices>::zeroed()));
            // SAFETY: Only reset_system is accessed by the code under test.
            unsafe {
                (*rt.as_mut_ptr()).reset_system = mock_reset_system;
            }
            crate::RUNTIME_SERVICES.store(rt.as_mut_ptr(), Ordering::SeqCst);
            RESET_CALLED.store(false, Ordering::SeqCst);
            f();
        }

        #[test]
        fn reset_notification_returns_invalid_parameter_on_null() {
            let status = reset_notification_function(core::ptr::null_mut());
            assert_eq!(status, efi::Status::INVALID_PARAMETER);
        }

        #[test]
        fn reset_notification_ignores_non_delete_scan_code() {
            with_mock_runtime_services(|| {
                let mut key_data =
                    make_key_data(key_queue::SCAN_F1, SHIFT_STATE_VALID | LEFT_CONTROL_PRESSED | LEFT_ALT_PRESSED);
                let status = reset_notification_function(&mut key_data);
                assert_eq!(status, efi::Status::SUCCESS);
                assert!(!RESET_CALLED.load(Ordering::SeqCst));
            });
        }

        #[test]
        fn reset_notification_ignores_delete_without_shift_state_valid() {
            with_mock_runtime_services(|| {
                let mut key_data = make_key_data(key_queue::SCAN_DELETE, LEFT_CONTROL_PRESSED | LEFT_ALT_PRESSED);
                let status = reset_notification_function(&mut key_data);
                assert_eq!(status, efi::Status::SUCCESS);
                assert!(!RESET_CALLED.load(Ordering::SeqCst));
            });
        }

        #[test]
        fn reset_notification_ignores_delete_without_ctrl() {
            with_mock_runtime_services(|| {
                let mut key_data = make_key_data(key_queue::SCAN_DELETE, SHIFT_STATE_VALID | LEFT_ALT_PRESSED);
                let status = reset_notification_function(&mut key_data);
                assert_eq!(status, efi::Status::SUCCESS);
                assert!(!RESET_CALLED.load(Ordering::SeqCst));
            });
        }

        #[test]
        fn reset_notification_ignores_delete_without_alt() {
            with_mock_runtime_services(|| {
                let mut key_data = make_key_data(key_queue::SCAN_DELETE, SHIFT_STATE_VALID | LEFT_CONTROL_PRESSED);
                let status = reset_notification_function(&mut key_data);
                assert_eq!(status, efi::Status::SUCCESS);
                assert!(!RESET_CALLED.load(Ordering::SeqCst));
            });
        }

        #[test]
        fn reset_notification_triggers_on_left_ctrl_left_alt_delete() {
            with_mock_runtime_services(|| {
                let mut key_data =
                    make_key_data(key_queue::SCAN_DELETE, SHIFT_STATE_VALID | LEFT_CONTROL_PRESSED | LEFT_ALT_PRESSED);
                let status = reset_notification_function(&mut key_data);
                assert_eq!(status, efi::Status::SUCCESS);
                assert!(RESET_CALLED.load(Ordering::SeqCst));
            });
        }

        #[test]
        fn reset_notification_triggers_on_right_ctrl_right_alt_delete() {
            with_mock_runtime_services(|| {
                let mut key_data = make_key_data(
                    key_queue::SCAN_DELETE,
                    SHIFT_STATE_VALID | RIGHT_CONTROL_PRESSED | RIGHT_ALT_PRESSED,
                );
                let status = reset_notification_function(&mut key_data);
                assert_eq!(status, efi::Status::SUCCESS);
                assert!(RESET_CALLED.load(Ordering::SeqCst));
            });
        }

        #[test]
        fn reset_notification_triggers_on_mixed_ctrl_alt_delete() {
            with_mock_runtime_services(|| {
                let mut key_data =
                    make_key_data(key_queue::SCAN_DELETE, SHIFT_STATE_VALID | LEFT_CONTROL_PRESSED | RIGHT_ALT_PRESSED);
                let status = reset_notification_function(&mut key_data);
                assert_eq!(status, efi::Status::SUCCESS);
                assert!(RESET_CALLED.load(Ordering::SeqCst));
            });
        }
    }

    // --- key repeat ---

    mod repeat_tests {
        use super::*;
        use crate::{
            hid_io::MockHidIo,
            test_stubs::{mock_services, test_event},
        };
        use hidparser::report_data_types::UsageRange;

        fn mock_boot_services_for_repeat() -> crate::HidServices {
            mock_services(|_, _, _| {})
        }

        fn boot_keyboard_descriptor() -> ReportDescriptor {
            // 8-byte report: 1 byte modifiers (8 variable bits) + 1 byte reserved + 6 array key slots
            ReportDescriptor {
                input_reports: vec![hidparser::Report {
                    report_id: None,
                    size_in_bits: 64,
                    fields: vec![
                        ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN, 0)),
                        ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN + 1, 1)),
                        ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN + 2, 2)),
                        ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN + 3, 3)),
                        ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN + 4, 4)),
                        ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN + 5, 5)),
                        ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN + 6, 6)),
                        ReportField::Variable(modifier_field(KEYBOARD_MODIFIER_USAGE_MIN + 7, 7)),
                        ReportField::Array(hidparser::ArrayField {
                            bits: 16..24,
                            usage_list: vec![UsageRange::from(KEYBOARD_USAGE_MIN..=KEYBOARD_USAGE_MAX)],
                            logical_minimum: 0.into(),
                            logical_maximum: 0x65.into(),
                            ..Default::default()
                        }),
                        ReportField::Array(hidparser::ArrayField {
                            bits: 24..32,
                            usage_list: vec![UsageRange::from(KEYBOARD_USAGE_MIN..=KEYBOARD_USAGE_MAX)],
                            logical_minimum: 0.into(),
                            logical_maximum: 0x65.into(),
                            ..Default::default()
                        }),
                        ReportField::Array(hidparser::ArrayField {
                            bits: 32..40,
                            usage_list: vec![UsageRange::from(KEYBOARD_USAGE_MIN..=KEYBOARD_USAGE_MAX)],
                            logical_minimum: 0.into(),
                            logical_maximum: 0x65.into(),
                            ..Default::default()
                        }),
                        ReportField::Array(hidparser::ArrayField {
                            bits: 40..48,
                            usage_list: vec![UsageRange::from(KEYBOARD_USAGE_MIN..=KEYBOARD_USAGE_MAX)],
                            logical_minimum: 0.into(),
                            logical_maximum: 0x65.into(),
                            ..Default::default()
                        }),
                        ReportField::Array(hidparser::ArrayField {
                            bits: 48..56,
                            usage_list: vec![UsageRange::from(KEYBOARD_USAGE_MIN..=KEYBOARD_USAGE_MAX)],
                            logical_minimum: 0.into(),
                            logical_maximum: 0x65.into(),
                            ..Default::default()
                        }),
                        ReportField::Array(hidparser::ArrayField {
                            bits: 56..64,
                            usage_list: vec![UsageRange::from(KEYBOARD_USAGE_MIN..=KEYBOARD_USAGE_MAX)],
                            logical_minimum: 0.into(),
                            logical_maximum: 0x65.into(),
                            ..Default::default()
                        }),
                    ],
                }],
                output_reports: vec![],
                bad_input_reports: vec![],
                bad_output_reports: vec![],
                features: vec![],
                bad_features: vec![],
                collections: vec![],
            }
        }

        fn setup_handler() -> TestKeyboard {
            let boot_services = mock_boot_services_for_repeat();
            let handler = TestKeyboard::new(boot_services);
            handler.process_descriptor(boot_keyboard_descriptor()).unwrap();
            handler.set_layout(Some(layout::get_default_keyboard_layout()));
            // Set a timer event so repeat logic is exercised.
            handler.state.checked_lock().expect("test state lock must be available").repeat_timer_event =
                Some(test_event(0x42));
            handler
        }

        fn mock_hid_io() -> MockHidIo {
            let mut hid_io = MockHidIo::new();
            hid_io.expect_set_output_report().returning(|_, _| Ok(()));
            hid_io
        }

        #[test]
        fn pressing_repeatable_key_sets_repeat_key() {
            let handler = setup_handler();
            let hid_io = mock_hid_io();

            // Press key (report value 0x04 → usage KEYBOARD_USAGE_MIN + 4 = 0x00070005)
            let report: &[u8] = &[0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00];
            handler.receive_report(report, &hid_io);

            assert!(handler.repeat_key().is_some());
            assert_eq!(handler.repeat_key().unwrap(), Usage::from(KEYBOARD_USAGE_MIN + 4));
        }

        #[test]
        fn releasing_repeat_key_clears_repeat_key() {
            let handler = setup_handler();
            let hid_io = mock_hid_io();

            // Press key
            let report: &[u8] = &[0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00];
            handler.receive_report(report, &hid_io);
            assert!(handler.repeat_key().is_some());

            // Release key
            let report: &[u8] = &[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
            handler.receive_report(report, &hid_io);
            assert!(handler.repeat_key().is_none());
        }

        #[test]
        fn modifier_key_does_not_set_repeat_key() {
            let handler = setup_handler();
            let hid_io = mock_hid_io();

            // Press left shift (modifier bit 1, usage 0xE1)
            let report: &[u8] = &[0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
            handler.receive_report(report, &hid_io);
            assert!(handler.repeat_key().is_none());
        }

        #[test]
        fn releasing_repeat_key_hands_off_to_remaining_held_key() {
            let handler = setup_handler();
            let hid_io = mock_hid_io();

            // Press first key (report 0x04 → usage 0x00070005)
            let report: &[u8] = &[0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00];
            handler.receive_report(report, &hid_io);
            assert_eq!(handler.repeat_key(), Some(Usage::from(KEYBOARD_USAGE_MIN + 4)));

            // Press second key (report 0x05 → usage 0x00070006) while first held
            let report: &[u8] = &[0x00, 0x00, 0x04, 0x05, 0x00, 0x00, 0x00, 0x00];
            handler.receive_report(report, &hid_io);
            // Second key is the newest pressed, becomes the repeat candidate
            assert_eq!(handler.repeat_key(), Some(Usage::from(KEYBOARD_USAGE_MIN + 5)));

            // Release second key, first still held → repeat should hand off to first
            let report: &[u8] = &[0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00];
            handler.receive_report(report, &hid_io);
            assert_eq!(handler.repeat_key(), Some(Usage::from(KEYBOARD_USAGE_MIN + 4)));
        }

        #[test]
        fn new_key_replaces_repeat_key() {
            let handler = setup_handler();
            let hid_io = mock_hid_io();

            // Press first key
            let report: &[u8] = &[0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00];
            handler.receive_report(report, &hid_io);
            assert_eq!(handler.repeat_key(), Some(Usage::from(KEYBOARD_USAGE_MIN + 4)));

            // Press second key while first still held
            let report: &[u8] = &[0x00, 0x00, 0x04, 0x05, 0x00, 0x00, 0x00, 0x00];
            handler.receive_report(report, &hid_io);
            assert_eq!(handler.repeat_key(), Some(Usage::from(KEYBOARD_USAGE_MIN + 5)));
        }

        #[test]
        fn on_repeat_timer_enqueues_keystroke() {
            let handler = setup_handler();
            let hid_io = mock_hid_io();

            // Press key (report 0x04 → usage 0x00070005 = 'b')
            let report: &[u8] = &[0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00];
            handler.receive_report(report, &hid_io);

            // Pop the initial keystroke
            let _initial = handler.pop_key().unwrap();

            // Simulate timer callback
            handler.on_repeat_timer();

            // Should have enqueued a repeat keystroke
            let repeat_key = handler.pop_key().unwrap();
            assert!(repeat_key.is_some());
            assert_eq!(repeat_key.unwrap().key.unicode_char, 'b' as u16);
        }

        #[test]
        fn reset_clears_repeat_key() {
            let handler = setup_handler();
            let hid_io = mock_hid_io();

            // Press 'a'
            let report: &[u8] = &[0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00];
            handler.receive_report(report, &hid_io);
            assert!(handler.repeat_key().is_some());

            // Reset should cancel repeat
            handler.reset(false).unwrap();
            assert!(handler.repeat_key().is_none());
        }
    }

    mod teardown_tests {
        use super::*;
        use crate::test_stubs::{mock_services, test_event};
        use alloc::rc::Rc;
        use core::cell::{Cell, RefCell};
        use core::sync::atomic::{AtomicUsize, Ordering};
        use patina::component::service::uefi_services::{event::EventError, protocol::ProtocolError};
        use std::thread_local;

        type EventCallback = Box<dyn FnMut(Event)>;

        thread_local! {
            static TIMER_CALLBACK: core::cell::RefCell<Option<EventCallback>> =
                const { core::cell::RefCell::new(None) };
        }

        #[test]
        fn constructor_rolls_back_installed_protocol_on_later_initialization_failure() {
            let fixture = TestKeyboard::new(mock_services(|_, _, _| {}));
            let closed = Rc::new(RefCell::new(Vec::new()));
            let observed = closed.clone();
            let services = mock_services(|protocols, events, _| {
                protocols.expect_install_interface().times(1).returning(|handle, _, _| Ok(handle.unwrap()));
                protocols.expect_uninstall_interface().times(1).returning(|_, _, _| Ok(()));
                let mut next_event = 0x42;
                events.expect_create_wait_event().returning(move |_, _| {
                    let event = test_event(next_event);
                    next_event += 1;
                    Ok(event)
                });
                events.expect_create_event().returning(|_, _| Err(EventError::Internal));
                events.expect_close_event().returning_st(move |event| {
                    observed.borrow_mut().push(event);
                    Ok(())
                });
            });
            let descriptor = hidparser::parse_report_descriptor(&KEYBOARD_WITH_LEDS_REPORT_DESCRIPTOR).unwrap();
            let routing = crate::descriptor::DescriptorRouting::new(&descriptor);
            let result = KeyboardHidHandler::new(
                services,
                crate::test_stubs::test_handle(2),
                &routing,
                fixture.controller_ref(),
            );
            assert!(matches!(result, Err(EfiError::Unsupported)));
            assert_eq!(*closed.borrow(), vec![test_event(0x43), test_event(0x42)]);
        }

        #[test]
        fn constructor_failure_retains_context_but_callbacks_resolve_sdk_handler() {
            let fixture = TestKeyboard::new(mock_services(|_, _, _| {}));
            let context = Rc::new(Cell::new(None::<NonNull<simple_text_in::SimpleTextInFfi>>));
            let captured_context = context.clone();
            let callback: Rc<RefCell<Option<EventCallback>>> = Rc::new(RefCell::new(None));
            let captured_callback = callback.clone();
            let fail_close = Rc::new(Cell::new(true));
            let failure = fail_close.clone();
            let closes = Rc::new(Cell::new(0));
            let close_count = closes.clone();
            let signals = Rc::new(Cell::new(0));
            let signal_count = signals.clone();
            let services = mock_services(|protocols, events, _| {
                protocols.expect_install_interface().returning_st(move |_, _, interface| {
                    captured_context.set(NonNull::new(interface.as_raw().cast()));
                    Err(ProtocolError::AccessDenied)
                });
                protocols.expect_uninstall_interface().returning(|_, _, _| Err(ProtocolError::NotFound));
                events.expect_create_wait_event().returning_st(move |_, notify| {
                    *captured_callback.borrow_mut() = Some(notify);
                    Ok(test_event(0x42))
                });
                events.expect_close_event().returning_st(move |_| {
                    close_count.set(close_count.get() + 1);
                    if failure.get() { Err(EventError::InvalidParameter) } else { Ok(()) }
                });
                events.expect_signal_event().returning_st(move |_| {
                    signal_count.set(signal_count.get() + 1);
                    Ok(())
                });
            });
            let descriptor = hidparser::parse_report_descriptor(&KEYBOARD_WITH_LEDS_REPORT_DESCRIPTOR).unwrap();
            let routing = crate::descriptor::DescriptorRouting::new(&descriptor);
            let result = KeyboardHidHandler::new(
                services,
                crate::test_stubs::test_handle(2),
                &routing,
                fixture.controller_ref(),
            );
            assert!(matches!(result, Err(EfiError::AccessDenied)));
            assert_eq!(closes.get(), 2);
            assert_eq!(
                // SAFETY: failed cleanup leaves the ABI context allocated, independently of the failed handler.
                unsafe { context.get().unwrap().as_ref() }.controller_ref.controller(),
                fixture.controller_ref().controller()
            );
            fixture.set_layout(Some(layout::get_default_keyboard_layout()));
            fixture
                .state
                .checked_lock()
                .expect("test state lock must be available")
                .key_queue
                .keystroke(Usage::from(0x00070028u32), key_queue::KeyAction::KeyDown);
            callback.borrow_mut().as_mut().unwrap()(test_event(0x42));
            assert_eq!(signals.get(), 1);
            fail_close.set(false);
            simple_text_in::SimpleTextInFfi::uninstall(
                services,
                crate::test_stubs::test_handle(2),
                context.get().unwrap(),
            )
            .unwrap();
            drop(callback.borrow_mut().take());
        }

        #[test]
        fn repeat_timer_closure_reaches_handler() {
            static RE_ARMS: AtomicUsize = AtomicUsize::new(0);
            let services = mock_services(|_, events, timers| {
                timers.expect_create_timer_event().returning(|_, callback| {
                    TIMER_CALLBACK.with(|cb| *cb.borrow_mut() = Some(callback));
                    Ok(test_event(0x42))
                });
                timers.expect_set_timer().returning(|_, _| {
                    RE_ARMS.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                });
                events.expect_close_event().returning(|_| Ok(()));
            });

            let receiver = TestKeyboard::new(services);
            let handler = receiver.handler();
            handler.install_repeat_timer(receiver.controller_ref()).unwrap();
            handler.state.checked_lock().expect("test state lock must be available").processor.repeat_key =
                Some(Usage::from(0x00070004u32));

            // The closure reaches the handler and re-arms the timer.
            TIMER_CALLBACK.with(|cb| (cb.borrow_mut().as_mut().unwrap())(test_event(0x42)));
            assert_eq!(RE_ARMS.load(Ordering::SeqCst), 1);

            drop(TIMER_CALLBACK.with(|cb| cb.borrow_mut().take()));
            drop(receiver);
        }

        #[test]
        fn uninstall_repeat_timer_only_closes_event_and_retains_failed_close_for_retry() {
            let fail_close = Rc::new(Cell::new(true));
            let failure = fail_close.clone();
            let services = mock_services(|_, events, timers| {
                timers.expect_set_timer().never();
                events.expect_close_event().withf(|event| *event == test_event(0x42)).times(2).returning_st(
                    move |_| {
                        if failure.get() { Err(EventError::InvalidParameter) } else { Ok(()) }
                    },
                );
            });
            let handler = TestKeyboard::new(services);
            {
                let mut state = handler.state.checked_lock().expect("test state lock must be available");
                state.repeat_timer_event = Some(test_event(0x42));
                state.processor.repeat_key = Some(Usage::from(0x00070004u32));
            }
            assert_eq!(handler.uninstall_repeat_timer(), Err(EfiError::InvalidParameter));
            assert!(
                handler.state.checked_lock().expect("test state lock must be available").processor.repeat_key.is_none()
            );
            assert_eq!(
                handler.state.checked_lock().expect("test state lock must be available").repeat_timer_event,
                Some(test_event(0x42))
            );
            fail_close.set(false);
            assert_eq!(handler.uninstall_repeat_timer(), Ok(()));
            assert!(
                handler.state.checked_lock().expect("test state lock must be available").repeat_timer_event.is_none()
            );
        }

        #[test]
        fn teardown_succeeds_when_everything_closes() {
            let services = mock_services(|_, events, _| {
                events.expect_close_event().returning(|_| Ok(()));
            });

            let handler = TestKeyboard::new(services);
            handler.state.checked_lock().expect("test state lock must be available").layout_change_event =
                Some(test_event(0x43));
            assert!(handler.teardown(crate::test_stubs::test_handle(2)));
            assert!(
                handler.state.checked_lock().expect("test state lock must be available").layout_change_event.is_none()
            );
        }

        #[test]
        fn teardown_reports_close_failure() {
            let services = mock_services(|_, events, _| {
                events.expect_close_event().returning(|_| Err(EventError::InvalidParameter));
            });

            let handler = TestKeyboard::new(services);
            handler.state.checked_lock().expect("test state lock must be available").layout_change_event =
                Some(test_event(0x43));
            assert!(!handler.teardown(crate::test_stubs::test_handle(2)));
            // The event is retained, so its callback (if any) still has a live handler to reference.
            assert_eq!(
                handler.state.checked_lock().expect("test state lock must be available").layout_change_event,
                Some(test_event(0x43))
            );
        }

        #[test]
        fn teardown_reports_protocol_uninstall_failure() {
            let services = mock_services(|protocols, _, _| {
                protocols.expect_uninstall_interface().returning(|_, _, _| Err(ProtocolError::AccessDenied));
            });

            let handler = TestKeyboard::new(services);
            let ctx = simple_text_in::test::leaked_context(services, &handler);
            handler.state.checked_lock().expect("test state lock must be available").simple_text_in = Some(ctx);

            assert_eq!(
                handler.uninstall_protocol_interfaces(crate::test_stubs::test_handle(2)),
                Err(EfiError::AccessDenied)
            );
            handler.state.checked_lock().expect("test state lock must be available").simple_text_in = Some(ctx);
            assert!(!handler.teardown(crate::test_stubs::test_handle(2)));

            handler.state.checked_lock().expect("test state lock must be available").simple_text_in = None;
            // SAFETY: uninstall failed, so the context was not freed; reclaim it for cleanup.
            drop(unsafe { Box::from_raw(ctx.as_ptr()) });
        }
    }
}
