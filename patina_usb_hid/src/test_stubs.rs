//! ControllerDriver-backed controller fixtures and protocol stubs for USB HID tests.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use core::{cell::Cell, ffi::c_void, marker::PhantomData, ptr::NonNull};

use crate::{
    device::{UsbHidControllerState, UsbHidDevice},
    driver::UsbHidDriver,
};
use alloc::{rc::Rc, vec::Vec};
use patina::component::service::{
    Service,
    uefi_services::{
        driver_model::controller_driver::{ControllerDriverRef, install_controller_driver},
        event::{Event, EventServices, MockEventServicesBackend},
        handle::Handle,
        protocol::{MockProtocolServicesBackend, ProtocolPtr, ProtocolServices},
        timer_event::{MockTimerEventServicesBackend, TimerEventServices},
        tpl::{MockTplServicesBackend, PreviousTpl, Tpl, TplServices},
    },
};
use patina::standard::efi::{self, protocols::usb_io};

const CONFIG: [u8; 34] = [
    9, 2, 34, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 1, 3, 0, 0, 0, 9, 0x21, 0x11, 1, 0, 1, 0x22, 2, 0, 7, 5, 0x81, 3, 8, 0,
    10,
];

fn test_handle(value: usize) -> Handle {
    Handle::from_raw(core::ptr::without_provenance_mut(value)).unwrap()
}

/// Services are mocked, but ownership and shared accesses use the real ControllerDriver binding.
pub(crate) struct TestDevice<'a> {
    driver: ControllerDriverRef<UsbHidDriver>,
    binding: NonNull<efi::protocols::driver_binding::Protocol>,
    device: NonNull<UsbHidDevice>,
    _source: PhantomData<&'a usb_io::Protocol>,
}

impl<'a> TestDevice<'a> {
    pub(crate) fn new(usb: &'a usb_io::Protocol, report_descriptor: Vec<u8>) -> Self {
        let binding = Rc::new(Cell::new(core::ptr::null_mut()));
        let device = Rc::new(Cell::new(core::ptr::null_mut()));
        let observed_binding = binding.clone();
        let observed_device = device.clone();
        let usb = usb as *const usb_io::Protocol;
        let controller = test_handle(2);
        let mut protocols = MockProtocolServicesBackend::new();
        protocols.expect_register_agent().returning(|| Ok(test_handle(1)));
        protocols.expect_image_handle().returning(|| test_handle(3));
        protocols.expect_install_interface().returning_st(move |handle, guid, interface| {
            if guid == efi::protocols::driver_binding::PROTOCOL_GUID {
                observed_binding.set(interface.as_raw().cast());
            } else {
                assert_eq!(guid, patina::vendor_protocols::hid_io::HID_IO_PROTOCOL_GUID);
                observed_device.set(interface.as_raw().cast());
            }
            Ok(handle.unwrap())
        });
        protocols.expect_open_interface().returning_st(move |_, guid, _, _| {
            assert_eq!(guid, usb_io::PROTOCOL_GUID);
            Ok(ProtocolPtr::from_raw(usb.cast_mut().cast()).unwrap())
        });
        protocols.expect_close_interface().returning(|_, _, _, _| Ok(()));
        protocols.expect_uninstall_interface().returning(|_, _, _| Ok(()));
        let mut events = MockEventServicesBackend::new();
        events.expect_close_event().returning(|_| Ok(()));
        let mut timers = MockTimerEventServicesBackend::new();
        timers.expect_create_timer_event().returning(|_, _| Ok(Event::from_raw(0x42usize as *mut c_void).unwrap()));
        timers.expect_set_timer().returning(|_, _| Ok(()));
        let protocols = ProtocolServices::mock(protocols);
        let tpl = mock_tpl_services();
        let driver = install_controller_driver(
            protocols.clone(),
            tpl.clone(),
            UsbHidDriver::new(protocols, EventServices::mock(events), TimerEventServices::mock(timers), tpl),
        )
        .unwrap();
        let binding = NonNull::<efi::protocols::driver_binding::Protocol>::new(binding.get()).unwrap();
        // SAFETY: the ControllerDriver-installed binding and USB protocol remain live throughout construction.
        let status = unsafe { (binding.as_ref().start)(binding.as_ptr(), controller.as_raw(), core::ptr::null_mut()) };
        assert_eq!(status, efi::Status::SUCCESS);
        let fixture = Self { driver, binding, device: NonNull::new(device.get()).unwrap(), _source: PhantomData };
        fixture.configure_state(|context| {
            context.descriptors.report_descriptor = report_descriptor;
        });
        fixture
    }

    pub(crate) fn hid_io(&self) -> *const patina::vendor_protocols::hid_io::HidIoProtocol {
        self.device.as_ptr().cast()
    }

    pub(crate) fn wrapper(&self) -> *const UsbHidDevice {
        self.device.as_ptr()
    }

    pub(crate) fn with_state<R>(&self, f: impl FnOnce(&UsbHidControllerState) -> R) -> R {
        self.driver.with_shared_state(test_handle(2), f).unwrap()
    }

    pub(crate) fn configure_state(&self, f: impl FnOnce(&mut UsbHidControllerState)) {
        self.driver.with_state(test_handle(2), f).unwrap();
    }

    pub(crate) fn with_protocol<R>(&self, f: impl FnOnce(&UsbHidControllerState, &usb_io::Protocol) -> R) -> R {
        self.driver.with_shared_controller(test_handle(2), f).unwrap()
    }

    pub(crate) fn recover(&self) {
        self.with_protocol(crate::interrupt_transfers::recovery_timer_notify);
    }
}

impl Drop for TestDevice<'_> {
    fn drop(&mut self) {
        // SAFETY: the ControllerDriver binding and mock USB source remain live until this fixture is dropped.
        let _ = unsafe {
            (self.binding.as_ref().stop)(self.binding.as_ptr(), test_handle(2).as_raw(), 0, core::ptr::null_mut())
        };
    }
}

/// Handles descriptor reads performed during real ControllerDriver startup without affecting operation counters.
///
/// # Safety
/// `data` must be writable for `length` bytes when this is a descriptor request.
pub(crate) unsafe fn read_controller_descriptor(
    request: &usb_io::DeviceRequest,
    data: *mut c_void,
    length: usize,
) -> Option<efi::Status> {
    if request.request != 6 {
        return None;
    }
    let bytes: &[u8] = match request.value >> 8 {
        2 => &CONFIG,
        0x22 => &[5, 1],
        _ => return None,
    };
    assert_eq!(length, bytes.len());
    // SAFETY: the caller supplies a descriptor buffer of the checked length.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), data.cast(), length) };
    Some(efi::Status::SUCCESS)
}

pub(crate) fn controller_usb_io_stub() -> usb_io::Protocol {
    unsafe extern "efiapi" fn interface(
        _: *mut usb_io::Protocol,
        output: *mut usb_io::InterfaceDescriptor,
    ) -> efi::Status {
        // SAFETY: startup provides a valid descriptor output buffer.
        unsafe {
            *output = usb_io::InterfaceDescriptor {
                length: 9,
                num_endpoints: 1,
                interface_class: 3,
                ..crate::usb_hid_defs::empty_usb_interface_descriptor()
            }
        };
        efi::Status::SUCCESS
    }
    unsafe extern "efiapi" fn endpoint(
        _: *mut usb_io::Protocol,
        _: u8,
        output: *mut usb_io::EndpointDescriptor,
    ) -> efi::Status {
        // SAFETY: startup provides a valid descriptor output buffer.
        unsafe {
            *output = usb_io::EndpointDescriptor {
                length: 7,
                endpoint_address: 0x81,
                attributes: 3,
                max_packet_size: 8,
                interval: 10,
                ..crate::usb_hid_defs::empty_usb_endpoint_descriptor()
            }
        };
        efi::Status::SUCCESS
    }
    unsafe extern "efiapi" fn config(_: *mut usb_io::Protocol, output: *mut usb_io::ConfigDescriptor) -> efi::Status {
        // SAFETY: startup provides a valid descriptor output buffer.
        unsafe {
            *output = usb_io::ConfigDescriptor {
                length: 9,
                total_length: CONFIG.len() as u16,
                configuration_value: 1,
                ..crate::usb_hid_defs::empty_usb_config_descriptor()
            }
        };
        efi::Status::SUCCESS
    }
    unsafe extern "efiapi" fn control(
        _: *mut usb_io::Protocol,
        request: *mut usb_io::DeviceRequest,
        _: usb_io::DataDirection,
        _: u32,
        data: *mut c_void,
        length: usize,
        _: *mut u32,
    ) -> efi::Status {
        // SAFETY: startup supplies a valid request and writable descriptor buffer.
        unsafe { read_controller_descriptor(&*request, data, length) }.expect("unexpected control transfer")
    }
    let mut protocol = usb_io_stub();
    protocol.get_interface_descriptor = interface;
    protocol.get_endpoint_descriptor = endpoint;
    protocol.get_config_descriptor = config;
    protocol.control_transfer = control;
    protocol
}

pub(crate) fn mock_tpl_services() -> Service<TplServices> {
    let mut tpl = MockTplServicesBackend::new();
    tpl.expect_raise_tpl().withf(|tpl| *tpl == Tpl::Notify).returning(|_| PreviousTpl::from_raw(4));
    tpl.expect_restore_tpl().returning(|_| ());
    TplServices::mock(tpl)
}

/// Creates a stub USB IO protocol with panicking function pointers.
///
/// Callers should replace the function pointers they need before use.
#[cfg_attr(coverage, coverage(off))]
pub fn usb_io_stub() -> usb_io::Protocol {
    unsafe extern "efiapi" fn stub_control_transfer(
        _this: *mut usb_io::Protocol,
        _request: *mut usb_io::DeviceRequest,
        _direction: usb_io::DataDirection,
        _timeout: u32,
        _data: *mut c_void,
        _data_length: usize,
        _status: *mut u32,
    ) -> efi::Status {
        panic!("unexpected call to control_transfer")
    }
    unsafe extern "efiapi" fn stub_bulk_transfer(
        _this: *mut usb_io::Protocol,
        _device_endpoint: u8,
        _data: *mut c_void,
        _data_length: *mut usize,
        _timeout: usize,
        _status: *mut u32,
    ) -> efi::Status {
        panic!("unexpected call to usb_bulk_transfer")
    }
    unsafe extern "efiapi" fn stub_async_interrupt_transfer(
        _this: *mut usb_io::Protocol,
        _device_endpoint: u8,
        _is_new_transfer: efi::Boolean,
        _polling_interval: usize,
        _data_length: usize,
        _callback: Option<usb_io::AsyncUsbTransferCallback>,
        _context: *mut c_void,
    ) -> efi::Status {
        panic!("unexpected call to async_interrupt_transfer")
    }
    unsafe extern "efiapi" fn stub_sync_interrupt_transfer(
        _this: *mut usb_io::Protocol,
        _device_endpoint: u8,
        _data: *mut c_void,
        _data_length: *mut usize,
        _timeout: usize,
        _status: *mut u32,
    ) -> efi::Status {
        panic!("unexpected call to usb_sync_interrupt_transfer")
    }
    unsafe extern "efiapi" fn stub_isochronous_transfer(
        _this: *mut usb_io::Protocol,
        _device_endpoint: u8,
        _data: *mut c_void,
        _data_length: usize,
        _status: *mut u32,
    ) -> efi::Status {
        panic!("unexpected call to usb_isochronous_transfer")
    }
    unsafe extern "efiapi" fn stub_async_isochronous_transfer(
        _this: *mut usb_io::Protocol,
        _device_endpoint: u8,
        _data: *mut c_void,
        _data_length: usize,
        _isochronous_callback: usb_io::AsyncUsbTransferCallback,
        _context: *mut c_void,
    ) -> efi::Status {
        panic!("unexpected call to usb_async_isochronous_transfer")
    }
    unsafe extern "efiapi" fn stub_get_device_descriptor(
        _this: *mut usb_io::Protocol,
        _device_descriptor: *mut usb_io::DeviceDescriptor,
    ) -> efi::Status {
        panic!("unexpected call to get_device_descriptor")
    }
    unsafe extern "efiapi" fn stub_get_config_descriptor(
        _this: *mut usb_io::Protocol,
        _config_descriptor: *mut usb_io::ConfigDescriptor,
    ) -> efi::Status {
        panic!("unexpected call to get_config_descriptor")
    }
    unsafe extern "efiapi" fn stub_get_interface_descriptor(
        _this: *mut usb_io::Protocol,
        _interface_descriptor: *mut usb_io::InterfaceDescriptor,
    ) -> efi::Status {
        panic!("unexpected call to get_interface_descriptor")
    }
    unsafe extern "efiapi" fn stub_get_endpoint_descriptor(
        _this: *mut usb_io::Protocol,
        _endpoint_index: u8,
        _endpoint_descriptor: *mut usb_io::EndpointDescriptor,
    ) -> efi::Status {
        panic!("unexpected call to get_endpoint_descriptor")
    }
    unsafe extern "efiapi" fn stub_get_string_descriptor(
        _this: *mut usb_io::Protocol,
        _lang_id: u16,
        _string_id: u8,
        _string: *mut *mut u16,
    ) -> efi::Status {
        panic!("unexpected call to get_string_descriptor")
    }
    unsafe extern "efiapi" fn stub_get_supported_languages(
        _this: *mut usb_io::Protocol,
        _lang_id_table: *mut *mut u16,
        _table_size: *mut u16,
    ) -> efi::Status {
        panic!("unexpected call to get_supported_languages")
    }
    unsafe extern "efiapi" fn stub_port_reset(_this: *mut usb_io::Protocol) -> efi::Status {
        panic!("unexpected call to port_reset")
    }
    usb_io::Protocol {
        control_transfer: stub_control_transfer,
        bulk_transfer: stub_bulk_transfer,
        async_interrupt_transfer: stub_async_interrupt_transfer,
        sync_interrupt_transfer: stub_sync_interrupt_transfer,
        isochronous_transfer: stub_isochronous_transfer,
        async_isochronous_transfer: stub_async_isochronous_transfer,
        get_device_descriptor: stub_get_device_descriptor,
        get_config_descriptor: stub_get_config_descriptor,
        get_interface_descriptor: stub_get_interface_descriptor,
        get_endpoint_descriptor: stub_get_endpoint_descriptor,
        get_string_descriptor: stub_get_string_descriptor,
        get_supported_languages: stub_get_supported_languages,
        port_reset: stub_port_reset,
    }
}
