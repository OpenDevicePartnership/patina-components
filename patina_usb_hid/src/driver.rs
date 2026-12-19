//! USB HID controller driver.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use alloc::boxed::Box;
use patina::standard::efi::{self, protocols::usb_io};
use patina::{
    component::service::{
        Service,
        uefi_services::{
            driver_model::controller_driver::{ControllerDriver, StartContext, StopContext, SupportedContext},
            event::EventServices,
            protocol::{ProtocolError, ProtocolServices},
            timer_event::{TimerEventServices, Tpl},
            tpl::TplServices,
        },
    },
    error::EfiError,
    uefi::tpl_mutex::TplMutex,
};

use crate::{
    control_transfers, descriptors,
    device::{UsbHidDevice, UsbHidMutableState, UsbHidServices},
    hid_io_impl, interrupt_transfers,
    usb_hid_defs::*,
};

pub use crate::device::UsbHidControllerState;

pub struct UsbHidDriver {
    services: UsbHidServices,
    tpl: Service<TplServices>,
}

impl UsbHidDriver {
    pub fn new(
        protocols: Service<ProtocolServices>,
        events: Service<EventServices>,
        timers: Service<TimerEventServices>,
        tpl: Service<TplServices>,
    ) -> Self {
        Self { services: UsbHidServices { protocols, events, timers }, tpl }
    }
}

impl ControllerDriver for UsbHidDriver {
    type Protocol = usb_io::Protocol;
    type State = UsbHidControllerState;

    fn supported(&self, context: &SupportedContext<'_, Self>) -> Result<(), ProtocolError> {
        let mut descriptor = empty_usb_interface_descriptor();
        let protocol = context.protocol();
        // SAFETY: ControllerDriver holds the USB IO usage and descriptor is a valid output buffer.
        let status = unsafe {
            (protocol.get_interface_descriptor)((protocol as *const usb_io::Protocol).cast_mut(), &mut descriptor)
        };
        if status == efi::Status::SUCCESS && descriptor.interface_class == CLASS_HID {
            Ok(())
        } else {
            Err(ProtocolError::NotFound)
        }
    }

    fn start(&self, context: &StartContext<'_, Self>) -> Result<Self::State, ProtocolError> {
        let usb_io = context.protocol();
        let descriptors = descriptors::read_descriptors(usb_io).map_err(ProtocolError::from)?;
        if descriptors.interface_descriptor.interface_sub_class == SUBCLASS_BOOT
            && let Err(status) = control_transfers::set_protocol_request(
                usb_io,
                descriptors.interface_descriptor.interface_number,
                REPORT_PROTOCOL,
            )
        {
            log::warn!("USB HID: failed to set report protocol: {status:x?}");
        }
        let controller = context.state_ref();
        let state = UsbHidControllerState {
            descriptors,
            services: self.services.clone(),
            mutable: TplMutex::new(
                self.tpl.clone(),
                patina::uefi::boot_services::tpl::Tpl::NOTIFY,
                UsbHidMutableState::default(),
            ),
        };
        let event = self
            .services
            .timers
            .on_timer_event(Tpl::Callback, move || {
                let _ = controller.with_shared_protocol(interrupt_transfers::recovery_timer_notify);
            })
            .map_err(|error| ProtocolError::from(EfiError::from(error)))?;
        match state.mutable.checked_lock() {
            Ok(mut mutable) => mutable.recovery_event = Some(event),
            Err(error) => {
                if let Err(cleanup_error) = self.services.events.close_event(event) {
                    log::error!("USB HID: failed to close recovery event after state lock failure: {cleanup_error:?}");
                }
                return Err(ProtocolError::from(EfiError::from(error)));
            }
        }
        let protocol = match self.services.protocols.install_protocol_owned(
            Some(context.controller()),
            Box::new(UsbHidDevice { hid_io: hid_io_impl::new_hid_io_protocol(), controller_ref: controller }),
        ) {
            Ok(protocol) => protocol,
            Err(error) => {
                if let Err(cleanup_error) = state.shutdown(usb_io) {
                    // Stop is not called after failed Start. A retained event only holds a ControllerDriver
                    // reference to unpublished state, so it cannot access this state after rollback.
                    log::error!("USB HID: failed to roll back controller initialization: {cleanup_error:?}");
                }
                return Err(error);
            }
        };
        match state.mutable.checked_lock() {
            Ok(mut mutable) => mutable.protocol = Some(protocol),
            Err(error) => {
                if let Err((cleanup_error, _protocol)) = self.services.protocols.uninstall_protocol(protocol) {
                    log::error!("USB HID: failed to uninstall protocol after state lock failure: {cleanup_error:?}");
                }
                // Start has not published state, so close the known event without reacquiring its failed lock.
                if let Err(cleanup_error) = self.services.events.close_event(event) {
                    log::error!("USB HID: failed to close recovery event after state lock failure: {cleanup_error:?}");
                }
                return Err(ProtocolError::from(EfiError::from(error)));
            }
        }
        Ok(state)
    }

    fn stop(&self, context: &StopContext<'_, Self>, state: &mut Self::State) -> Result<(), ProtocolError> {
        // ControllerDriver excludes shared controller accesses while stopping and owns the BY_DRIVER usage.
        state.shutdown(context.protocol()).map_err(ProtocolError::from)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use alloc::rc::Rc;
    use core::{
        cell::{Cell, RefCell},
        ffi::c_void,
        ptr,
    };
    use patina::{
        component::service::uefi_services::{
            driver_model::controller_driver::{ControllerDriverRef, install_controller_driver},
            event::MockEventServicesBackend,
            handle::Handle,
            protocol::{MockProtocolServicesBackend, ProtocolPtr},
            timer_event::MockTimerEventServicesBackend,
        },
        vendor_protocols::hid_io::{HID_IO_PROTOCOL_GUID, HidIoProtocol},
    };

    type Binding = efi::protocols::driver_binding::Protocol;
    const CONFIG: [u8; 34] = [
        9, 2, 34, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 1, 3, 0, 0, 0, 9, 0x21, 0x11, 1, 0, 1, 0x22, 1, 0, 7, 5, 0x81, 3,
        1, 0, 10,
    ];

    fn handle(value: usize) -> Handle {
        Handle::from_raw(value as efi::Handle).unwrap()
    }

    #[repr(C)]
    struct Usb {
        protocol: usb_io::Protocol,
        class: Cell<u8>,
        fail_cancel: Cell<bool>,
        cancellations: Cell<usize>,
        stop_on_control: Cell<*mut Binding>,
        callback: Cell<Option<usb_io::AsyncUsbTransferCallback>>,
        interrupt_context: Cell<*mut c_void>,
        cancellation_callback_status: Cell<Option<efi::Status>>,
    }

    impl Usb {
        fn new() -> Self {
            extern "efiapi" fn interface(
                this: *mut usb_io::Protocol,
                output: *mut usb_io::InterfaceDescriptor,
            ) -> efi::Status {
                // SAFETY: the test installs Usb.protocol and the caller provides an output descriptor.
                let usb = unsafe { &*this.cast::<Usb>() };
                // SAFETY: output is a valid descriptor buffer supplied by the driver.
                unsafe {
                    *output = usb_io::InterfaceDescriptor {
                        length: 9,
                        num_endpoints: 1,
                        interface_class: usb.class.get(),
                        ..empty_usb_interface_descriptor()
                    };
                }
                efi::Status::SUCCESS
            }
            extern "efiapi" fn endpoint(
                _: *mut usb_io::Protocol,
                _: u8,
                output: *mut usb_io::EndpointDescriptor,
            ) -> efi::Status {
                // SAFETY: output is a valid descriptor buffer supplied by the driver.
                unsafe {
                    *output = usb_io::EndpointDescriptor {
                        length: 7,
                        endpoint_address: 0x81,
                        attributes: 3,
                        max_packet_size: 1,
                        interval: 10,
                        ..empty_usb_endpoint_descriptor()
                    };
                }
                efi::Status::SUCCESS
            }
            extern "efiapi" fn config(_: *mut usb_io::Protocol, output: *mut usb_io::ConfigDescriptor) -> efi::Status {
                // SAFETY: output is a valid descriptor buffer supplied by the driver.
                unsafe {
                    *output = usb_io::ConfigDescriptor {
                        length: 9,
                        total_length: 34,
                        configuration_value: 1,
                        ..empty_usb_config_descriptor()
                    };
                }
                efi::Status::SUCCESS
            }
            extern "efiapi" fn control(
                this: *mut usb_io::Protocol,
                request: *mut usb_io::DeviceRequest,
                _: usb_io::DataDirection,
                _: u32,
                data: *mut c_void,
                length: usize,
                _: *mut u32,
            ) -> efi::Status {
                // SAFETY: this points to Usb.protocol, and request is the driver's live request buffer.
                let usb = unsafe { &*this.cast::<Usb>() };
                if !usb.stop_on_control.get().is_null() {
                    let binding = usb.stop_on_control.get();
                    assert_eq!(
                        // SAFETY: the installed binding remains alive for the entire test.
                        unsafe { ((*binding).stop)(binding, handle(2).as_raw(), 0, ptr::null_mut()) },
                        efi::Status::ACCESS_DENIED
                    );
                }
                // SAFETY: request and data are the live buffers supplied by the control-transfer caller.
                unsafe {
                    if (*request).value >> 8 == 2 {
                        assert_eq!(length, CONFIG.len());
                        ptr::copy_nonoverlapping(CONFIG.as_ptr(), data.cast(), length);
                    } else if length != 0 {
                        ptr::write_bytes(data, 0x2a, length);
                    }
                }
                efi::Status::SUCCESS
            }
            extern "efiapi" fn transfer(
                this: *mut usb_io::Protocol,
                _: u8,
                new: efi::Boolean,
                _: usize,
                _: usize,
                callback: Option<usb_io::AsyncUsbTransferCallback>,
                context: *mut c_void,
            ) -> efi::Status {
                // SAFETY: the test installs Usb.protocol as the managed USB IO interface.
                let usb = unsafe { &*this.cast::<Usb>() };
                if bool::from(new) {
                    usb.callback.set(callback);
                    usb.interrupt_context.set(context);
                    let mut report = [0x2au8];
                    assert_eq!(
                        // SAFETY: submission supplies a valid callback and context; report is valid during the call.
                        unsafe { callback.unwrap()(report.as_mut_ptr().cast(), 1, context, usb_io::NOERROR) },
                        efi::Status::SUCCESS
                    );
                    efi::Status::SUCCESS
                } else {
                    usb.cancellations.set(usb.cancellations.get() + 1);
                    if let Some(callback) = usb.callback.get() {
                        // SAFETY: the driver retains its registered callback context throughout cancellation.
                        let status =
                            unsafe { callback(ptr::null_mut(), 0, usb.interrupt_context.get(), usb_io::NOERROR) };
                        usb.cancellation_callback_status.set(Some(status));
                    }
                    if usb.fail_cancel.replace(false) { efi::Status::DEVICE_ERROR } else { efi::Status::SUCCESS }
                }
            }
            let mut protocol = crate::test_stubs::usb_io_stub();
            protocol.get_interface_descriptor = interface;
            protocol.get_endpoint_descriptor = endpoint;
            protocol.get_config_descriptor = config;
            protocol.control_transfer = control;
            protocol.async_interrupt_transfer = transfer;
            Self {
                protocol,
                class: Cell::new(CLASS_HID),
                fail_cancel: Cell::new(false),
                cancellations: Cell::new(0),
                stop_on_control: Cell::new(ptr::null_mut()),
                callback: Cell::new(None),
                interrupt_context: Cell::new(ptr::null_mut()),
                cancellation_callback_status: Cell::new(None),
            }
        }
    }

    struct Harness {
        driver: ControllerDriverRef<UsbHidDriver>,
        binding: Rc<Cell<*mut Binding>>,
        hid: Rc<Cell<*const HidIoProtocol>>,
        closes: Rc<Cell<usize>>,
    }

    impl Harness {
        fn supported(&self) -> efi::Status {
            let binding = self.binding.get();
            // SAFETY: binding is installed by ControllerDriver and remains valid throughout the test.
            unsafe { ((*binding).supported)(binding, handle(2).as_raw(), ptr::null_mut()) }
        }
        fn start(&self) -> efi::Status {
            let binding = self.binding.get();
            // SAFETY: binding is installed by ControllerDriver and remains valid throughout the test.
            unsafe { ((*binding).start)(binding, handle(2).as_raw(), ptr::null_mut()) }
        }
        fn stop(&self) -> efi::Status {
            let binding = self.binding.get();
            // SAFETY: binding is installed by ControllerDriver and remains valid throughout the test.
            unsafe { ((*binding).stop)(binding, handle(2).as_raw(), 0, ptr::null_mut()) }
        }
    }

    fn install(
        usb: &Usb,
        configure: impl FnOnce(
            &mut MockProtocolServicesBackend,
            &mut MockEventServicesBackend,
            &mut MockTimerEventServicesBackend,
        ),
    ) -> Harness {
        let binding = Rc::new(Cell::new(ptr::null_mut()));
        let hid = Rc::new(Cell::new(ptr::null()));
        let closes = Rc::new(Cell::new(0));
        let mut protocols = MockProtocolServicesBackend::new();
        let mut events = MockEventServicesBackend::new();
        let mut timers = MockTimerEventServicesBackend::new();
        let observed = binding.clone();
        protocols.expect_register_agent().returning(|| Ok(handle(1)));
        protocols.expect_image_handle().returning(|| handle(3));
        protocols
            .expect_install_interface()
            .withf(|_, guid, _| *guid == efi::protocols::driver_binding::PROTOCOL_GUID)
            .returning_st(move |handle, _, interface| {
                observed.set(interface.as_raw().cast());
                Ok(handle.unwrap())
            });
        configure(&mut protocols, &mut events, &mut timers);
        let observed = hid.clone();
        protocols.expect_install_interface().withf(|_, guid, _| *guid == HID_IO_PROTOCOL_GUID).returning_st(
            move |handle, _, interface| {
                observed.set(interface.as_raw().cast());
                Ok(handle.unwrap())
            },
        );
        let usb = &usb.protocol as *const usb_io::Protocol;
        protocols.expect_open_interface().returning_st(move |_, guid, _, _| {
            assert_eq!(guid, usb_io::PROTOCOL_GUID);
            Ok(ProtocolPtr::from_raw(usb.cast_mut().cast()).unwrap())
        });
        let observed = closes.clone();
        protocols.expect_close_interface().returning_st(move |_, _, _, _| {
            observed.set(observed.get() + 1);
            Ok(())
        });
        protocols.expect_uninstall_interface().returning(|_, _, _| Ok(()));
        events.expect_close_event().returning(|_| Ok(()));
        timers.expect_create_timer_event().returning(|_, _| {
            Ok(patina::component::service::uefi_services::event::Event::from_raw(0x42usize as *mut c_void).unwrap())
        });
        timers.expect_set_timer().returning(|_, _| Ok(()));
        let protocols = ProtocolServices::mock(protocols);
        let tpl = crate::test_stubs::mock_tpl_services();
        let driver = install_controller_driver(
            protocols.clone(),
            tpl.clone(),
            UsbHidDriver::new(protocols, EventServices::mock(events), TimerEventServices::mock(timers), tpl),
        )
        .unwrap();
        Harness { driver, binding, hid, closes }
    }

    #[test]
    fn supported_and_start_use_sdk_protocol_ownership() {
        let usb = Usb::new();
        let harness = install(&usb, |_, _, _| {});
        assert_eq!(harness.supported(), efi::Status::SUCCESS);
        usb.class.set(0);
        assert_eq!(harness.supported(), efi::Status::NOT_FOUND);
        usb.class.set(CLASS_HID);
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        assert_eq!(harness.driver.controllers(), alloc::vec![handle(2)]);
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
        assert!(harness.driver.controllers().is_empty());
        assert_eq!(harness.closes.get(), 3);
    }

    #[test]
    fn protocol_calls_and_report_callbacks_hold_shared_controller_access() {
        extern "efiapi" fn report(_: u16, _: *mut c_void, context: *mut c_void) {
            // SAFETY: the test passes its live installed binding as the observer context.
            let binding = context.cast::<Binding>();
            assert_eq!(
                // SAFETY: the binding remains valid while the report is delivered synchronously.
                unsafe { ((*binding).stop)(binding, handle(2).as_raw(), 0, ptr::null_mut()) },
                efi::Status::ACCESS_DENIED
            );
        }
        let usb = Usb::new();
        let harness = install(&usb, |_, _, _| {});
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        let hid = harness.hid.get();
        // SAFETY: the installed HidIo and observer binding are alive until the final Stop.
        let status = unsafe { ((*hid).register_report_callback)(hid, Some(report), harness.binding.get().cast()) };
        assert_eq!(status, efi::Status::SUCCESS);
        usb.stop_on_control.set(harness.binding.get());
        let mut buffer = [0u8];
        // SAFETY: the installed HidIo and one-byte output buffer are valid.
        let status = unsafe {
            ((*hid).get_report)(
                hid,
                0,
                patina::vendor_protocols::hid_io::HidReportType::InputReport,
                1,
                buffer.as_mut_ptr().cast(),
            )
        };
        assert_eq!(status, efi::Status::SUCCESS);
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
    }

    #[test]
    fn cancellation_and_uninstall_failures_retain_sdk_state_for_retry() {
        extern "efiapi" fn report(_: u16, _: *mut c_void, _: *mut c_void) {}
        for cancellation in [true, false] {
            let usb = Usb::new();
            let attempts = Rc::new(Cell::new(0));
            let observed = attempts.clone();
            let harness = install(&usb, |protocols, _, _| {
                if !cancellation {
                    protocols.expect_uninstall_interface().times(1).returning_st(move |_, _, _| {
                        observed.set(observed.get() + 1);
                        Err(ProtocolError::AccessDenied)
                    });
                }
            });
            assert_eq!(harness.start(), efi::Status::SUCCESS);
            let hid = harness.hid.get();
            assert_eq!(
                // SAFETY: the interface is installed and this callback does not access its context.
                unsafe { ((*hid).register_report_callback)(hid, Some(report), ptr::null_mut()) },
                efi::Status::SUCCESS
            );
            usb.fail_cancel.set(cancellation);
            assert!(harness.stop().is_error());
            assert_eq!(harness.driver.controllers(), alloc::vec![handle(2)]);
            assert_eq!(harness.closes.get(), 0);
            assert_eq!(harness.stop(), efi::Status::SUCCESS);
            assert!(harness.driver.controllers().is_empty());
            assert_eq!(usb.cancellations.get(), if cancellation { 2 } else { 1 });
            assert_eq!(attempts.get(), usize::from(!cancellation));
        }
    }

    #[test]
    fn failed_start_callbacks_do_not_access_released_controller_state() {
        let usb = Usb::new();
        let callback = Rc::new(RefCell::new(None));
        let observed = callback.clone();
        let harness = install(&usb, |protocols, events, timers| {
            protocols
                .expect_install_interface()
                .withf(|_, guid, _| *guid == HID_IO_PROTOCOL_GUID)
                .returning(|_, _, _| Err(ProtocolError::OutOfResources));
            events
                .expect_close_event()
                .times(1)
                .returning(|_| Err(patina::component::service::uefi_services::event::EventError::InvalidParameter));
            timers.expect_create_timer_event().returning_st(move |_, notify| {
                *observed.borrow_mut() = Some(notify);
                Ok(patina::component::service::uefi_services::event::Event::from_raw(0x42usize as *mut c_void).unwrap())
            });
        });
        assert_eq!(harness.start(), efi::Status::OUT_OF_RESOURCES);
        assert!(harness.driver.controllers().is_empty());
        assert_eq!(harness.closes.get(), 1);
        callback.borrow_mut().as_mut().unwrap()(
            patina::component::service::uefi_services::event::Event::from_raw(0x42usize as *mut c_void).unwrap(),
        );
        assert_eq!(usb.cancellations.get(), 0);
    }

    #[test]
    fn failed_protocol_install_closes_recovery_event_before_releasing_usb_usage() {
        let usb = Usb::new();
        let event_closed = Rc::new(Cell::new(false));
        let closed = event_closed.clone();
        let observed = event_closed.clone();
        let harness = install(&usb, |protocols, events, _| {
            protocols
                .expect_install_interface()
                .withf(|_, guid, _| *guid == HID_IO_PROTOCOL_GUID)
                .times(1)
                .returning(|_, _, _| Err(ProtocolError::OutOfResources));
            events.expect_close_event().times(1).returning_st(move |_| {
                assert!(!closed.replace(true));
                Ok(())
            });
            protocols.expect_close_interface().times(1).returning_st(move |_, _, _, _| {
                assert!(observed.get());
                Ok(())
            });
        });
        assert_eq!(harness.start(), efi::Status::OUT_OF_RESOURCES);
        assert!(event_closed.get());
        assert!(harness.driver.controllers().is_empty());
        assert_eq!(usb.cancellations.get(), 0);
    }

    #[test]
    fn event_close_failure_retains_owned_protocol_and_usage_for_stop_retry() {
        let usb = Usb::new();
        let harness = install(&usb, |_, events, _| {
            events
                .expect_close_event()
                .times(1)
                .returning(|_| Err(patina::component::service::uefi_services::event::EventError::InvalidParameter));
        });
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        assert_eq!(harness.stop(), efi::Status::INVALID_PARAMETER);
        assert_eq!(harness.closes.get(), 0);
        harness
            .driver
            .with_shared_state(handle(2), |state| {
                assert!(state.mutable.checked_lock().expect("test state lock must be available").protocol.is_some());
                assert!(
                    state.mutable.checked_lock().expect("test state lock must be available").recovery_event.is_some()
                );
            })
            .unwrap();
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
        assert_eq!(harness.closes.get(), 1);
    }

    #[test]
    fn cancellation_callbacks_resolve_sdk_state_before_accessing_owned_context() {
        extern "efiapi" fn report(_: u16, _: *mut c_void, _: *mut c_void) {}
        let usb = Usb::new();
        let harness = install(&usb, |_, _, _| {});
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        let hid = harness.hid.get();
        // SAFETY: HidIo is installed and the no-op observer does not use its context.
        let status = unsafe { ((*hid).register_report_callback)(hid, Some(report), ptr::null_mut()) };
        assert_eq!(status, efi::Status::SUCCESS);
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
        assert!(usb.cancellation_callback_status.get().unwrap().is_error());
    }

    #[test]
    fn submission_without_an_installed_interface_does_not_start_a_transfer() {
        let usb = Usb::new();
        let harness = install(&usb, |_, _, _| {});
        assert_eq!(harness.start(), efi::Status::SUCCESS);
        harness
            .driver
            .with_shared_controller(handle(2), |state, usb_io| {
                let protocol = state.mutable.checked_lock().expect("test state lock must be available").protocol.take();
                assert_eq!(
                    interrupt_transfers::initiate_async_interrupt_input_transfers(state, usb_io),
                    Err(EfiError::NotStarted)
                );
                assert!(!state.mutable.checked_lock().expect("test state lock must be available").transfer_active);
                assert!(usb.callback.get().is_none());
                state.mutable.checked_lock().expect("test state lock must be available").protocol = protocol;
            })
            .unwrap();
        assert_eq!(harness.stop(), efi::Status::SUCCESS);
    }
}
