//! USB HID Driver — produces the HidIo protocol on USB HID devices.
//!
//! This crate implements a UEFI Driver Binding that consumes the USB IO protocol
//! and produces the HidIo protocol for each USB HID device it manages.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
#![cfg_attr(not(any(test, feature = "std")), no_std)]
#![cfg_attr(coverage, feature(coverage_attribute))]

extern crate alloc;

pub(crate) mod control_transfers;
pub(crate) mod descriptors;
pub(crate) mod device;
pub(crate) mod driver;
pub(crate) mod hid_io_impl;
pub(crate) mod interrupt_transfers;
pub(crate) mod usb_hid_defs;

#[cfg(test)]
pub(crate) mod test_stubs;

use patina::{
    component::{
        component,
        service::{
            Service,
            uefi_services::{
                driver_model::controller_driver::install_controller_driver, event::EventServices,
                protocol::ProtocolServices, timer_event::TimerEventServices, tpl::TplServices,
            },
        },
    },
    error::Result,
};

/// USB HID Patina component.
///
/// When dispatched, installs a UEFI Driver Binding that consumes USB IO
/// protocol instances on HID devices and produces the HidIo protocol.
pub struct UsbHidComponent;

#[component]
impl UsbHidComponent {
    fn entry_point(
        self,
        protocols: Service<ProtocolServices>,
        events: Service<EventServices>,
        timers: Service<TimerEventServices>,
        tpl: Service<TplServices>,
    ) -> Result<()> {
        install_usb_hid_driver_binding(protocols, events, timers, tpl)
    }
}

/// Installs the USB HID driver binding.
///
/// Separated from the component entry point to allow testing with mock services.
fn install_usb_hid_driver_binding(
    protocols: Service<ProtocolServices>,
    events: Service<EventServices>,
    timers: Service<TimerEventServices>,
    tpl: Service<TplServices>,
) -> Result<()> {
    install_controller_driver(
        protocols.clone(),
        tpl.clone(),
        driver::UsbHidDriver::new(protocols, events, timers, tpl),
    )?;
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use patina::standard::efi;
    use patina::{
        component::service::uefi_services::{
            event::MockEventServicesBackend,
            handle::Handle,
            protocol::{MockProtocolServicesBackend, ProtocolError},
            timer_event::MockTimerEventServicesBackend,
        },
        error::EfiError,
    };

    fn event_and_timer_mocks() -> (Service<EventServices>, Service<TimerEventServices>) {
        (
            EventServices::mock(MockEventServicesBackend::new()),
            TimerEventServices::mock(MockTimerEventServicesBackend::new()),
        )
    }

    #[test]
    fn install_usb_hid_binding_should_install_a_binding() {
        let mut protocols = MockProtocolServicesBackend::new();
        protocols.expect_register_agent().times(1).returning(|| Ok(Handle::from_raw(0x5678 as efi::Handle).unwrap()));
        protocols.expect_image_handle().times(1).returning(|| Handle::from_raw(0x1234 as efi::Handle).unwrap());
        protocols
            .expect_install_interface()
            .withf(|handle, guid, _| {
                *handle == Handle::from_raw(0x5678 as efi::Handle)
                    && *guid == efi::protocols::driver_binding::PROTOCOL_GUID
            })
            .times(1)
            .returning(|handle, _, _| Ok(handle.unwrap()));
        let (events, timers) = event_and_timer_mocks();

        install_usb_hid_driver_binding(
            ProtocolServices::mock(protocols),
            events,
            timers,
            crate::test_stubs::mock_tpl_services(),
        )
        .expect("install should succeed");
    }

    #[test]
    fn install_usb_hid_binding_handles_failure() {
        let mut protocols = MockProtocolServicesBackend::new();
        protocols.expect_register_agent().returning(|| Err(ProtocolError::Internal));
        let (events, timers) = event_and_timer_mocks();
        assert!(
            install_usb_hid_driver_binding(
                ProtocolServices::mock(protocols),
                events,
                timers,
                crate::test_stubs::mock_tpl_services(),
            )
            .is_err()
        );

        let mut protocols = MockProtocolServicesBackend::new();
        protocols.expect_register_agent().returning(|| Ok(Handle::from_raw(0x5678 as efi::Handle).unwrap()));
        protocols.expect_image_handle().times(1).returning(|| Handle::from_raw(0x1234 as efi::Handle).unwrap());
        protocols.expect_install_interface().returning(|_, _, _| Err(ProtocolError::OutOfResources));
        let (events, timers) = event_and_timer_mocks();
        assert_eq!(
            install_usb_hid_driver_binding(
                ProtocolServices::mock(protocols),
                events,
                timers,
                crate::test_stubs::mock_tpl_services(),
            ),
            Err(EfiError::OutOfResources)
        );
    }
}
