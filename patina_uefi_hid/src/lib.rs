//! UEFI HID - Human Interface Device support as a Patina component.
//!
//! This crate provides a Patina component that consumes the HidIo protocol and
//! produces UEFI input protocols (SimpleTextInput, SimpleTextInputEx,
//! AbsolutePointer) for keyboard and pointer HID devices.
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

pub mod descriptor;
pub mod hid;
pub mod hid_io;
pub mod keyboard;
pub mod pointer;

#[cfg(test)]
pub(crate) mod test_stubs;

#[cfg(any(test, feature = "ctrl-alt-del"))]
use patina::standard::efi;

use patina::{
    component::{
        component,
        params::Config,
        service::{
            Service,
            uefi_services::{
                driver_model::controller_driver::install_controller_driver, event::EventServices,
                protocol::ProtocolServices, timer_event::TimerEventServices, tpl::TplServices,
            },
        },
    },
    error::{EfiError, Result},
};

#[cfg(feature = "ctrl-alt-del")]
use core::sync::atomic::AtomicPtr;

#[cfg(feature = "ctrl-alt-del")]
use patina::uefi::runtime_services::StandardRuntimeServices;

/// Global pointer to UEFI Runtime Services, used by the Ctrl-Alt-Del reset callback.
#[cfg(feature = "ctrl-alt-del")]
pub(crate) static RUNTIME_SERVICES: AtomicPtr<efi::RuntimeServices> = AtomicPtr::new(core::ptr::null_mut());

/// The set of UEFI services used by the HID driver and its keyboard and pointer handlers.
#[derive(Clone)]
pub struct HidServices {
    pub(crate) protocols: Service<ProtocolServices>,
    pub(crate) events: Service<EventServices>,
    pub(crate) timers: Service<TimerEventServices>,
    pub(crate) tpl: Service<TplServices>,
}

/// Configuration for [`UefiHidComponent`].
///
/// Platforms may register this with `ComponentInfo::configs`; the [`Default`] values are used when no configuration
/// is registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UefiHidConfig {
    /// Maximum X coordinate reported through AbsolutePointer. Must be non-zero.
    pub pointer_x_resolution: u32,
    /// Maximum Y coordinate reported through AbsolutePointer. Must be non-zero.
    pub pointer_y_resolution: u32,
    /// Input mode requested from Precision Touchpads. When `None`, the device's current mode is left unchanged.
    pub touchpad_mode: Option<TouchpadMode>,
}

/// Input mode requested from Precision Touchpads through the Device Configuration Input Mode feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchpadMode {
    /// Report through the touchpad's Mouse collection.
    Mouse,
    /// Report contacts through the Precision Touchpad collection.
    Ptp,
}

impl UefiHidConfig {
    /// Default maximum X and Y coordinate reported through AbsolutePointer.
    pub const DEFAULT_POINTER_AXIS_RESOLUTION: u32 = 1024;

    fn validate(&self) -> Result<()> {
        if self.pointer_x_resolution == 0 || self.pointer_y_resolution == 0 {
            log::error!("UefiHidConfig: pointer axis resolutions must be non-zero: {:?}", self);
            return Err(EfiError::InvalidParameter);
        }
        Ok(())
    }
}

impl Default for UefiHidConfig {
    fn default() -> Self {
        Self {
            pointer_x_resolution: Self::DEFAULT_POINTER_AXIS_RESOLUTION,
            pointer_y_resolution: Self::DEFAULT_POINTER_AXIS_RESOLUTION,
            touchpad_mode: None,
        }
    }
}

/// UEFI HID Patina component.
///
/// When dispatched, installs a UEFI Driver Binding that consumes HidIo
/// protocol instances and produces keyboard and pointer input protocols.
pub struct UefiHidComponent;

#[component]
impl UefiHidComponent {
    fn entry_point(
        self,
        config: Config<UefiHidConfig>,
        protocols: Service<ProtocolServices>,
        events: Service<EventServices>,
        timers: Service<TimerEventServices>,
        tpl: Service<TplServices>,
        #[cfg(feature = "ctrl-alt-del")] runtime_services: StandardRuntimeServices,
    ) -> Result<()> {
        #[cfg(feature = "ctrl-alt-del")]
        RUNTIME_SERVICES.store(runtime_services.as_mut_ptr(), core::sync::atomic::Ordering::SeqCst);
        install_hid_driver_binding(HidServices { protocols, events, timers, tpl }, *config)
    }
}

/// Installs the HID driver binding using the provided services and configuration.
///
/// Separated from the component entry point to allow testing with mock services.
fn install_hid_driver_binding(services: HidServices, config: UefiHidConfig) -> Result<()> {
    config.validate()?;
    install_controller_driver(
        services.protocols.clone(),
        services.tpl.clone(),
        hid::HidDriver::with_config(services, config),
    )?;
    Ok(())
}

#[cfg(test)]
mod test {
    use patina::component::service::uefi_services::{handle::Handle, protocol::ProtocolError};

    use super::*;

    #[test]
    fn install_hid_binding_should_install_a_binding() {
        let services = test_stubs::mock_services(|protocols, _, _| {
            protocols.expect_register_agent().returning(|| Ok(Handle::from_raw(0x5678 as efi::Handle).unwrap()));
            protocols.expect_image_handle().times(1).returning(|| Handle::from_raw(0x1234 as efi::Handle).unwrap());
            protocols.expect_install_interface().returning(|handle, guid, interface| {
                assert_eq!(guid, efi::protocols::driver_binding::PROTOCOL_GUID);
                assert_eq!(handle, Handle::from_raw(0x5678 as efi::Handle));
                assert!(!interface.as_raw().is_null());
                Ok(handle.unwrap())
            });
        });
        install_hid_driver_binding(services, UefiHidConfig::default()).expect("install should succeed");
    }

    #[test]
    fn install_hid_binding_rejects_zero_axis_resolution() {
        for config in [
            UefiHidConfig { pointer_x_resolution: 0, ..Default::default() },
            UefiHidConfig { pointer_y_resolution: 0, ..Default::default() },
        ] {
            let services = test_stubs::mock_services(|protocols, _, _| {
                protocols.expect_register_agent().never();
            });
            assert_eq!(install_hid_driver_binding(services, config), Err(EfiError::InvalidParameter));
        }
    }

    #[test]
    fn install_hid_binding_handles_failure() {
        let services = test_stubs::mock_services(|protocols, _, _| {
            protocols.expect_register_agent().returning(|| Err(ProtocolError::OutOfResources));
        });
        assert_eq!(install_hid_driver_binding(services, UefiHidConfig::default()), Err(EfiError::OutOfResources));

        let services = test_stubs::mock_services(|protocols, _, _| {
            protocols.expect_register_agent().returning(|| Ok(Handle::from_raw(0x5678 as efi::Handle).unwrap()));
            protocols.expect_image_handle().times(1).returning(|| Handle::from_raw(0x1234 as efi::Handle).unwrap());
            protocols.expect_install_interface().returning(|_, _, _| Err(ProtocolError::OutOfResources));
        });
        assert_eq!(install_hid_driver_binding(services, UefiHidConfig::default()), Err(EfiError::OutOfResources));
    }
}
