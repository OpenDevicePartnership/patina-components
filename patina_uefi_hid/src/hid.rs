//! HID controller driver.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use alloc::{boxed::Box, vec::Vec};
use patina::component::service::uefi_services::{
    driver_model::controller_driver::{
        ControllerDriver, ControllerStateRef, StartContext, StopContext, SupportedContext,
    },
    protocol::ProtocolError,
};

use crate::{
    HidServices, UefiHidConfig,
    hid_io::{HidReportReceiver, ReceiverFactory, UefiHidIo, protocol::HidIoProtocol},
    keyboard::KeyboardHidHandler,
    pointer::PointerHidHandler,
};

/// Controller driver that consumes HidIo and publishes UEFI input protocols.
pub struct HidDriver {
    services: HidServices,
    config: UefiHidConfig,
}

impl HidDriver {
    /// Creates a HID controller driver using the supplied UEFI services and the default configuration.
    pub fn new(services: HidServices) -> Self {
        Self::with_config(services, UefiHidConfig::default())
    }

    /// Creates a HID controller driver using the supplied UEFI services and configuration.
    pub fn with_config(services: HidServices, config: UefiHidConfig) -> Self {
        Self { services, config }
    }

    fn new_receiver_factories(&self, controller: ControllerStateRef<Self>) -> Vec<ReceiverFactory> {
        let pointer_services = self.services.clone();
        let keyboard_services = self.services.clone();
        let config = self.config;
        alloc::vec![
            Box::new(move |handle, hid_io, routing| {
                Ok(PointerHidHandler::new(pointer_services, handle, hid_io, routing, controller, &config)?
                    as Box<dyn HidReportReceiver>)
            }),
            Box::new(move |handle, _hid_io, routing| {
                Ok(KeyboardHidHandler::new(keyboard_services, handle, routing, controller)?
                    as Box<dyn HidReportReceiver>)
            }),
        ]
    }
}

impl ControllerDriver for HidDriver {
    type Protocol = HidIoProtocol;
    type State = UefiHidIo;

    fn supported(&self, _context: &SupportedContext<'_, Self>) -> Result<(), ProtocolError> {
        // ControllerDriver confirms that HID IO protocol is supported for this controller, so no further checks are
        // needed here. We could read and process the report descriptor to determine support for the specific HID
        // devices, but reading the report descriptor requires interaction with the endpoint which should be avoided
        // in supported(). That check is performed implicitly during start() when the report descriptor is read and
        // processed.
        Ok(())
    }

    fn start(&self, context: &StartContext<'_, Self>) -> Result<Self::State, ProtocolError> {
        UefiHidIo::new(
            self.services.clone(),
            context.state_ref(),
            context.protocol(),
            self.new_receiver_factories(context.state_ref()),
        )
        .map_err(ProtocolError::from)
    }

    fn stop(&self, context: &StopContext<'_, Self>, state: &mut Self::State) -> Result<(), ProtocolError> {
        state.shutdown(context.protocol()).map_err(ProtocolError::from)
    }
}
