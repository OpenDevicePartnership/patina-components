//! Per-device state for USB HID devices.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use alloc::vec::Vec;
use core::ffi::c_void;

use patina::standard::efi::protocols::usb_io;

use patina::{
    component::service::{
        Service,
        uefi_services::{
            controller_driver::ControllerStateRef,
            event::{Event, EventServices},
            protocol::{InstalledProtocol, ProtocolServices, ProtocolServicesExt},
            timer_event::{TimerEventServices, TimerType},
            tpl::TplServices,
        },
    },
    error::EfiError,
    protocol::ProtocolInterface,
    uefi::tpl_mutex::TplMutex,
    vendor_protocols::hid_io::{HidIoProtocol, HidIoReportCallback},
};

/// USB HID descriptor set read from the device during initialization.
#[derive(Debug)]
pub struct UsbHidDescriptors {
    pub interface_descriptor: usb_io::InterfaceDescriptor,
    pub int_in_endpoint_descriptor: usb_io::EndpointDescriptor,
    pub report_descriptor: Vec<u8>,
}

/// Registered callback state for asynchronous input report notifications.
#[derive(Clone, Copy, Default)]
pub struct ReportCallbackState {
    pub callback: Option<HidIoReportCallback>,
    pub context: *mut c_void,
}

/// Mutable state shared by protocol entry points and interrupt/recovery callbacks.
#[derive(Default)]
pub(crate) struct UsbHidMutableState {
    pub(crate) protocol: Option<InstalledProtocol<UsbHidDevice>>,
    pub(crate) report_callback: ReportCallbackState,
    /// Armed on transfer errors to re-submit the interrupt transfer after a delay.
    pub(crate) recovery_event: Option<Event>,
    pub(crate) transfer_active: bool,
    pub(crate) unregistering: bool,
}

/// Installed HidIo interface for a ControllerDriver-managed USB HID controller.
///
/// Carries only a controller reference; ControllerDriver owns the actual device context.
/// Its owned installation is released during Stop after interrupt callbacks are cancelled.
///
/// Published accesses only form shared references. State guards must be released
/// before USB operations or report callbacks, which can re-enter the device.
#[repr(C)]
pub struct UsbHidDevice {
    // Note: a direct cast is used to recover the UsbHidDevice pointer from the HidIoProtocol pointer, so hid_io must be
    // the first field.
    pub hid_io: HidIoProtocol,
    pub(crate) controller_ref: ControllerStateRef<crate::driver::UsbHidDriver>,
}

/// Shared service handles, not separate service instances or mutable controller data.
#[derive(Clone, Copy)]
pub(crate) struct UsbHidServices {
    pub(crate) protocols: Service<dyn ProtocolServices>,
    pub(crate) events: Service<dyn EventServices>,
    pub(crate) timers: Service<dyn TimerEventServices>,
}

/// Complete per-controller state owned by ControllerDriver, separate from the published ABI wrapper.
pub struct UsbHidControllerState {
    pub(crate) descriptors: UsbHidDescriptors,
    pub(crate) services: UsbHidServices,
    /// All published accesses use shared references; mutable state is protected at TPL_NOTIFY.
    pub(crate) mutable: TplMutex<UsbHidMutableState, Service<dyn TplServices>>,
}

impl UsbHidControllerState {
    pub(crate) fn shutdown(&self, usb_io: &usb_io::Protocol) -> Result<(), EfiError> {
        if self.mutable.checked_lock()?.transfer_active {
            crate::interrupt_transfers::shutdown_async_interrupt_input_transfers(self, usb_io)?;
        }
        self.release_resources()
    }

    fn release_resources(&self) -> Result<(), EfiError> {
        // Never reclaim callback targets while a transfer may still reference them.
        if self.mutable.checked_lock()?.transfer_active {
            return Err(EfiError::AccessDenied);
        }
        let event = self.mutable.checked_lock()?.recovery_event.take();
        if let Some(event) = event {
            let cleanup = self
                .services
                .timers
                .set_timer(event, TimerType::Cancel)
                .map_err(EfiError::from)
                .and_then(|_| self.services.events.close_event(event).map_err(EfiError::from));
            if let Err(error) = cleanup {
                self.mutable.checked_lock()?.recovery_event = Some(event);
                return Err(error);
            }
        }
        let protocol = self.mutable.checked_lock()?.protocol.take();
        if let Some(protocol) = protocol {
            match self.services.protocols.uninstall_protocol(protocol) {
                Ok(protocol) => drop(protocol),
                Err((error, protocol)) => {
                    self.mutable.checked_lock()?.protocol = Some(protocol);
                    return Err(error.into());
                }
            }
        }
        Ok(())
    }
}

// SAFETY: the repr(C) allocation starts with the canonical HidIo interface.
unsafe impl ProtocolInterface for UsbHidDevice {
    const PROTOCOL_GUID: patina::BinaryGuid = patina::vendor_protocols::hid_io::HID_IO_PROTOCOL_GUID;
}

impl UsbHidDevice {
    pub(crate) fn with_controller<R>(
        &self,
        operation: impl FnOnce(&UsbHidControllerState, &usb_io::Protocol) -> R,
    ) -> Result<R, EfiError> {
        self.controller_ref.with_shared_protocol(operation).map_err(EfiError::from)
    }

    /// Recovers a raw pointer to the `UsbHidDevice` from a pointer to its `hid_io` field.
    ///
    /// This is a pure pointer cast (no dereference) and is therefore safe. The
    /// caller is responsible for ensuring the returned pointer is valid before
    /// dereferencing it — `hid_io_ptr` must point to the `hid_io` field of a
    /// heap-allocated `UsbHidDevice`, and the `hid_io` field must be the first
    /// field in the `#[repr(C)]` layout.
    pub fn from_hid_io_protocol(hid_io_ptr: *const HidIoProtocol) -> *mut Self {
        hid_io_ptr as *mut UsbHidDevice
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::test_stubs::{TestDevice, controller_usb_io_stub};

    #[test]
    fn from_hid_io_protocol_recovers_device() {
        let usb = controller_usb_io_stub();
        let device = TestDevice::new(&usb, Vec::new());
        let hid_io_ptr = device.hid_io();
        let recovered = UsbHidDevice::from_hid_io_protocol(hid_io_ptr);
        assert_eq!(recovered.cast_const(), device.wrapper());
    }

    #[test]
    fn dropping_controller_state_does_not_invoke_firmware_cleanup() {
        use patina::component::service::uefi_services::{
            event::MockEventServices, protocol::MockProtocolServices, timer_event::MockTimerEventServices,
        };
        let mut protocols = MockProtocolServices::new();
        protocols.expect_uninstall_interface().never();
        let mut events = MockEventServices::new();
        events.expect_close_event().never();
        let mut timers = MockTimerEventServices::new();
        timers.expect_set_timer().never();
        let services = UsbHidServices {
            protocols: Service::mock(alloc::boxed::Box::new(protocols)),
            events: Service::mock(alloc::boxed::Box::new(events)),
            timers: Service::mock(alloc::boxed::Box::new(timers)),
        };
        for transfer_active in [false, true] {
            let state = UsbHidControllerState {
                descriptors: UsbHidDescriptors {
                    interface_descriptor: crate::usb_hid_defs::empty_usb_interface_descriptor(),
                    int_in_endpoint_descriptor: crate::usb_hid_defs::empty_usb_endpoint_descriptor(),
                    report_descriptor: Vec::new(),
                },
                services,
                mutable: TplMutex::new(
                    crate::test_stubs::mock_tpl_services(),
                    patina::uefi::boot_services::tpl::Tpl::NOTIFY,
                    UsbHidMutableState {
                        transfer_active,
                        recovery_event: Event::from_raw(core::ptr::without_provenance_mut(0x42)),
                        ..Default::default()
                    },
                ),
            };
            drop(state);
        }
    }
}
