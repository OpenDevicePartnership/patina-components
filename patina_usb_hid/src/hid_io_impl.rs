//! HidIoProtocol function pointer implementations for USB HID devices.
//!
//! Each function recovers the `UsbHidDevice` from the protocol pointer,
//! then delegates to USB IO operations.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use core::ffi::c_void;

use patina::standard::efi;

use patina::{
    error::EfiError,
    vendor_protocols::hid_io::{HidIoProtocol, HidIoReportCallback, HidReportType},
};

use crate::{control_transfers, device::UsbHidDevice, interrupt_transfers};

/// Creates a new `HidIoProtocol` populated with this module's function pointers.
pub fn new_hid_io_protocol() -> HidIoProtocol {
    HidIoProtocol {
        get_report_descriptor: hid_get_report_descriptor,
        get_report: hid_get_report,
        set_report: hid_set_report,
        register_report_callback: hid_register_report_callback,
        unregister_report_callback: hid_unregister_report_callback,
    }
}

/// Retrieves the HID report descriptor from the device.
///
/// # Safety
///
/// `this` must point to the `hid_io` field of a valid, heap-allocated
/// [`UsbHidDevice`]. `report_descriptor_size` must be a valid pointer.
/// If the buffer is large enough, `report_descriptor_buffer` must be valid
/// for `*report_descriptor_size` bytes.
unsafe extern "efiapi" fn hid_get_report_descriptor(
    this: *const HidIoProtocol,
    report_descriptor_size: *mut usize,
    report_descriptor_buffer: *mut c_void,
) -> efi::Status {
    if this.is_null() || report_descriptor_size.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    // SAFETY: this points to the hid_io field of a valid UsbHidDevice.
    let device = unsafe { &*UsbHidDevice::from_hid_io_protocol(this) };
    device
        .with_controller(|device, _| {
            if device.descriptors.report_descriptor.is_empty() {
                return efi::Status::NOT_FOUND;
            }

            // SAFETY: report_descriptor_size is checked non-null above.
            let requested_size = unsafe { *report_descriptor_size };
            if requested_size < device.descriptors.report_descriptor.len() {
                // SAFETY: report_descriptor_size is checked non-null above.
                unsafe { *report_descriptor_size = device.descriptors.report_descriptor.len() };
                return efi::Status::BUFFER_TOO_SMALL;
            }

            if report_descriptor_buffer.is_null() {
                return efi::Status::INVALID_PARAMETER;
            }

            // SAFETY: Both pointers are valid for report_descriptor.len() bytes.
            unsafe {
                *report_descriptor_size = device.descriptors.report_descriptor.len();
                core::ptr::copy_nonoverlapping(
                    device.descriptors.report_descriptor.as_ptr(),
                    report_descriptor_buffer as *mut u8,
                    device.descriptors.report_descriptor.len(),
                );
            }

            efi::Status::SUCCESS
        })
        .unwrap_or_else(efi::Status::from)
}

/// Retrieves a single report from the device via USB GET_REPORT request.
///
/// # Safety
///
/// `this` must point to the `hid_io` field of a valid, heap-allocated
/// [`UsbHidDevice`]. `report_buffer` must be valid for `report_buffer_size`
/// bytes.
unsafe extern "efiapi" fn hid_get_report(
    this: *const HidIoProtocol,
    report_id: u8,
    report_type: HidReportType,
    report_buffer_size: usize,
    report_buffer: *mut c_void,
) -> efi::Status {
    if this.is_null() || report_buffer_size == 0 || report_buffer_size > u16::MAX as usize || report_buffer.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    // Only support Get_Report for Input or Feature reports.
    if report_type != HidReportType::InputReport && report_type != HidReportType::Feature {
        return efi::Status::INVALID_PARAMETER;
    }

    // SAFETY: this points to the hid_io field of a valid UsbHidDevice.
    let device = unsafe { &*UsbHidDevice::from_hid_io_protocol(this) };
    device
        .with_controller(|device, usb_io| {
            match control_transfers::usb_get_report_request(
                usb_io,
                device.descriptors.interface_descriptor.interface_number,
                report_id,
                report_type as u8,
                report_buffer_size as u16,
                report_buffer as *mut u8,
            ) {
                Ok(()) => efi::Status::SUCCESS,
                Err(status) => status.into(),
            }
        })
        .unwrap_or_else(efi::Status::from)
}

/// Sends a single report to the device via USB SET_REPORT request.
///
/// # Safety
///
/// `this` must point to the `hid_io` field of a valid, heap-allocated
/// [`UsbHidDevice`]. `report_buffer` must be valid for `report_buffer_size`
/// bytes.
unsafe extern "efiapi" fn hid_set_report(
    this: *const HidIoProtocol,
    report_id: u8,
    report_type: HidReportType,
    report_buffer_size: usize,
    report_buffer: *mut c_void,
) -> efi::Status {
    if this.is_null() || report_buffer_size == 0 || report_buffer_size > u16::MAX as usize || report_buffer.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    // Only support Set_Report for Output or Feature reports.
    if report_type != HidReportType::OutputReport && report_type != HidReportType::Feature {
        return efi::Status::INVALID_PARAMETER;
    }

    // SAFETY: this points to the hid_io field of a valid UsbHidDevice.
    let device = unsafe { &*UsbHidDevice::from_hid_io_protocol(this) };
    device
        .with_controller(|device, usb_io| {
            match control_transfers::usb_set_report_request(
                usb_io,
                device.descriptors.interface_descriptor.interface_number,
                report_id,
                report_type as u8,
                report_buffer_size as u16,
                report_buffer as *const u8,
            ) {
                Ok(()) => efi::Status::SUCCESS,
                Err(status) => status.into(),
            }
        })
        .unwrap_or_else(efi::Status::from)
}

/// Registers a callback function to receive asynchronous input reports.
///
/// # Safety
///
/// `this` must point to the `hid_io` field of a valid, heap-allocated
/// [`UsbHidDevice`]. `context` must remain valid for the lifetime of the
/// registration (until the callback is unregistered).
unsafe extern "efiapi" fn hid_register_report_callback(
    this: *const HidIoProtocol,
    callback: Option<HidIoReportCallback>,
    context: *mut c_void,
) -> efi::Status {
    if this.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    if callback.is_none() {
        return efi::Status::INVALID_PARAMETER;
    }

    // SAFETY: this points to the hid_io field of a valid UsbHidDevice.
    let device = unsafe { &*UsbHidDevice::from_hid_io_protocol(this) };
    device
        .with_controller(|device, usb_io| {
            {
                let mut state = match device.mutable.checked_lock() {
                    Ok(state) => state,
                    Err(error) => return EfiError::from(error).into(),
                };
                if state.report_callback.callback.is_some() {
                    return efi::Status::ALREADY_STARTED;
                }
                state.report_callback.callback = callback;
                state.report_callback.context = context;
            }

            match interrupt_transfers::initiate_async_interrupt_input_transfers(device, usb_io) {
                Ok(()) => efi::Status::SUCCESS,
                Err(status) => {
                    match device.mutable.checked_lock() {
                        Ok(mut state) => state.report_callback = crate::device::ReportCallbackState::default(),
                        Err(error) => return EfiError::from(error).into(),
                    }
                    status.into()
                }
            }
        })
        .unwrap_or_else(efi::Status::from)
}

/// Unregisters a previously registered callback function.
///
/// # Safety
///
/// `this` must point to the `hid_io` field of a valid, heap-allocated
/// [`UsbHidDevice`].
unsafe extern "efiapi" fn hid_unregister_report_callback(
    this: *const HidIoProtocol,
    callback: Option<HidIoReportCallback>,
) -> efi::Status {
    if this.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }

    let Some(callback) = callback else {
        return efi::Status::INVALID_PARAMETER;
    };

    // SAFETY: this points to the hid_io field of a valid UsbHidDevice.
    let device = unsafe { &*UsbHidDevice::from_hid_io_protocol(this) };
    device
        .with_controller(|device, usb_io| {
            {
                let mut state = match device.mutable.checked_lock() {
                    Ok(state) => state,
                    Err(error) => return EfiError::from(error).into(),
                };
                let Some(registered) = state.report_callback.callback else {
                    return efi::Status::NOT_STARTED;
                };
                if !core::ptr::fn_addr_eq(registered, callback) {
                    return efi::Status::NOT_STARTED;
                }
                state.unregistering = true;
            }

            match interrupt_transfers::shutdown_async_interrupt_input_transfers(device, usb_io) {
                Ok(()) => {}
                Err(status) => {
                    log::error!("USB HID: error shutting down transfers during unregister: {status:x?}");
                    return status.into();
                }
            }
            {
                let mut state = match device.mutable.checked_lock() {
                    Ok(state) => state,
                    Err(error) => return EfiError::from(error).into(),
                };
                state.report_callback = crate::device::ReportCallbackState::default();
                state.unregistering = false;
            }

            efi::Status::SUCCESS
        })
        .unwrap_or_else(efi::Status::from)
}

#[cfg(test)]
mod test {
    use super::*;
    use alloc::{boxed::Box, vec, vec::Vec};
    use core::cell::Cell;

    use patina::standard::efi::protocols::usb_io;

    use crate::test_stubs::TestDevice;

    // ---- Mock USB IO ----

    /// Mock USB IO context. `protocol` must be the first field so the extern
    /// mock functions can recover the mock state from the `this` pointer.
    #[repr(C)]
    struct MockUsbIo {
        protocol: usb_io::Protocol,
        control_transfer_status: efi::Status,
        async_transfer_status: efi::Status,
        // Keep callback writes outside the allocation borrowed as an immutable protocol.
        control_call_count: Box<Cell<usize>>,
    }

    impl MockUsbIo {
        /// # Safety
        /// `this` must point to the `protocol` field of a valid `MockUsbIo`.
        unsafe fn from_this(this: *mut usb_io::Protocol) -> &'static Self {
            // SAFETY: MockUsbIo is #[repr(C)] with protocol as first field.
            unsafe { &*(this as *const MockUsbIo) }
        }
    }

    extern "efiapi" fn mock_control_transfer(
        this: *mut usb_io::Protocol,
        _request: *mut usb_io::DeviceRequest,
        _direction: usb_io::DataDirection,
        _timeout: u32,
        _data: *mut c_void,
        _data_length: usize,
        _status: *mut u32,
    ) -> efi::Status {
        // SAFETY: the driver supplies a valid request and descriptor buffer for startup reads.
        if let Some(status) = unsafe { crate::test_stubs::read_controller_descriptor(&*_request, _data, _data_length) }
        {
            return status;
        }
        // SAFETY: this points to a valid MockUsbIo on the test stack.
        let mock = unsafe { MockUsbIo::from_this(this) };
        mock.control_call_count.set(mock.control_call_count.get() + 1);
        mock.control_transfer_status
    }

    extern "efiapi" fn mock_async_interrupt_transfer(
        this: *mut usb_io::Protocol,
        _endpoint: u8,
        _is_new_transfer: efi::Boolean,
        _polling_interval: usize,
        _data_length: usize,
        _callback: Option<usb_io::AsyncUsbTransferCallback>,
        _context: *mut c_void,
    ) -> efi::Status {
        // SAFETY: this points to a valid MockUsbIo on the test stack.
        let mock = unsafe { MockUsbIo::from_this(this) };
        mock.async_transfer_status
    }

    fn make_mock_usb_io(control_status: efi::Status, async_status: efi::Status) -> MockUsbIo {
        let mut protocol = crate::test_stubs::controller_usb_io_stub();
        protocol.control_transfer = mock_control_transfer;
        protocol.async_interrupt_transfer = mock_async_interrupt_transfer;
        MockUsbIo {
            protocol,
            control_transfer_status: control_status,
            async_transfer_status: async_status,
            control_call_count: Box::new(Cell::new(0)),
        }
    }

    // ---- Test device builder ----

    fn make_device(usb_io: &MockUsbIo, report_descriptor: Vec<u8>) -> TestDevice<'_> {
        TestDevice::new(&usb_io.protocol, report_descriptor)
    }

    unsafe extern "efiapi" fn test_callback(
        _report_buffer_size: u16,
        _report_buffer: *mut c_void,
        _context: *mut c_void,
    ) {
    }

    unsafe extern "efiapi" fn other_callback(
        _report_buffer_size: u16,
        _report_buffer: *mut c_void,
        _context: *mut c_void,
    ) {
        panic!("unregistered callback must not be invoked");
    }

    // Deliberately violate the locking invariant; checked_lock asserts this failure in debug builds.
    #[cfg(not(debug_assertions))]
    #[test]
    fn callback_registration_propagates_lock_failure_without_registering() {
        let usb_io = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&usb_io, vec![0u8; 8]);
        device.with_state(|state| {
            let guard = state.mutable.checked_lock().unwrap();
            // SAFETY: the fixture owns the protocol wrapper and callback for the duration of this call.
            let status =
                unsafe { hid_register_report_callback(device.hid_io(), Some(test_callback), core::ptr::null_mut()) };
            assert_eq!(status, efi::Status::ACCESS_DENIED);
            assert!(guard.report_callback.callback.is_none());
            assert!(!guard.transfer_active);
        });
        // SAFETY: the fixture owns the protocol wrapper and callback for the duration of this call.
        let status =
            unsafe { hid_register_report_callback(device.hid_io(), Some(test_callback), core::ptr::null_mut()) };
        assert_eq!(status, efi::Status::SUCCESS);
    }

    // ---- get_report_descriptor tests ----

    #[test]
    fn get_report_descriptor_null_this_returns_invalid_parameter() {
        let mut size = 64usize;
        let mut buffer = [0u8; 64];
        // SAFETY: testing null this handling.
        let status =
            unsafe { hid_get_report_descriptor(core::ptr::null(), &mut size, buffer.as_mut_ptr() as *mut c_void) };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn get_report_descriptor_null_size_returns_invalid_parameter() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05, 0x01]);
        let hid_io_ptr = device.hid_io();
        let mut buffer = [0u8; 64];
        // SAFETY: device is a valid UsbHidDevice; testing null size handling.
        let status =
            unsafe { hid_get_report_descriptor(hid_io_ptr, core::ptr::null_mut(), buffer.as_mut_ptr() as *mut c_void) };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn get_report_descriptor_empty_descriptor_returns_not_found() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![]);
        let hid_io_ptr = device.hid_io();
        let mut size = 64usize;
        let mut buffer = [0u8; 64];
        // SAFETY: device is a valid UsbHidDevice.
        let status = unsafe { hid_get_report_descriptor(hid_io_ptr, &mut size, buffer.as_mut_ptr() as *mut c_void) };
        assert_eq!(status, efi::Status::NOT_FOUND);
    }

    #[test]
    fn get_report_descriptor_buffer_too_small_updates_size() {
        let descriptor = vec![0x05, 0x01, 0x09, 0x06, 0xA1, 0x01];
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, descriptor.clone());
        let hid_io_ptr = device.hid_io();
        let mut size = 2usize; // smaller than descriptor
        let mut buffer = [0u8; 2];
        // SAFETY: device is a valid UsbHidDevice.
        let status = unsafe { hid_get_report_descriptor(hid_io_ptr, &mut size, buffer.as_mut_ptr() as *mut c_void) };
        assert_eq!(status, efi::Status::BUFFER_TOO_SMALL);
        assert_eq!(size, descriptor.len());
    }

    #[test]
    fn get_report_descriptor_null_buffer_with_sufficient_size_returns_invalid_parameter() {
        let descriptor = vec![0x05, 0x01];
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, descriptor);
        let hid_io_ptr = device.hid_io();
        let mut size = 64usize;
        // SAFETY: device is a valid UsbHidDevice; testing null buffer handling.
        let status = unsafe { hid_get_report_descriptor(hid_io_ptr, &mut size, core::ptr::null_mut()) };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn get_report_descriptor_succeeds() {
        let descriptor = vec![0x05, 0x01, 0x09, 0x06];
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, descriptor.clone());
        let hid_io_ptr = device.hid_io();
        let mut size = 64usize;
        let mut buffer = [0u8; 64];
        // SAFETY: device is a valid UsbHidDevice; buffer is large enough.
        let status = unsafe { hid_get_report_descriptor(hid_io_ptr, &mut size, buffer.as_mut_ptr() as *mut c_void) };
        assert_eq!(status, efi::Status::SUCCESS);
        assert_eq!(size, descriptor.len(), "size should be updated to actual descriptor length on success");
        assert_eq!(&buffer[..descriptor.len()], &descriptor);
    }

    #[test]
    fn get_report_descriptor_exact_size_succeeds() {
        let descriptor = vec![0xAA, 0xBB, 0xCC];
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, descriptor.clone());
        let hid_io_ptr = device.hid_io();
        let mut size = descriptor.len();
        let mut buffer = vec![0u8; descriptor.len()];
        // SAFETY: device is a valid UsbHidDevice; buffer is exact size.
        let status = unsafe { hid_get_report_descriptor(hid_io_ptr, &mut size, buffer.as_mut_ptr() as *mut c_void) };
        assert_eq!(status, efi::Status::SUCCESS);
        assert_eq!(buffer, descriptor);
    }

    // ---- get_report tests ----

    #[test]
    fn get_report_null_this_returns_invalid_parameter() {
        let mut buffer = [0u8; 8];
        // SAFETY: testing null this handling.
        let status = unsafe {
            hid_get_report(core::ptr::null(), 0, HidReportType::InputReport, 8, buffer.as_mut_ptr() as *mut c_void)
        };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn get_report_null_buffer_returns_invalid_parameter() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        // SAFETY: device is a valid UsbHidDevice; testing null buffer.
        let status = unsafe { hid_get_report(hid_io_ptr, 0, HidReportType::InputReport, 8, core::ptr::null_mut()) };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn get_report_zero_size_returns_invalid_parameter() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        let mut buffer = [0u8; 8];
        // SAFETY: device is a valid UsbHidDevice; testing zero size.
        let status =
            unsafe { hid_get_report(hid_io_ptr, 0, HidReportType::InputReport, 0, buffer.as_mut_ptr() as *mut c_void) };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn get_report_size_exceeds_u16_max_returns_invalid_parameter() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        let mut buffer = [0u8; 8];
        // SAFETY: device is a valid UsbHidDevice; testing oversized request.
        let status = unsafe {
            hid_get_report(
                hid_io_ptr,
                0,
                HidReportType::InputReport,
                u16::MAX as usize + 1,
                buffer.as_mut_ptr() as *mut c_void,
            )
        };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn get_report_output_type_returns_invalid_parameter() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        let mut buffer = [0u8; 8];
        // SAFETY: device is a valid UsbHidDevice; testing invalid report type.
        let status = unsafe {
            hid_get_report(hid_io_ptr, 0, HidReportType::OutputReport, 8, buffer.as_mut_ptr() as *mut c_void)
        };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn get_report_input_type_succeeds() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        let mut buffer = [0u8; 8];
        // SAFETY: device is a valid UsbHidDevice.
        let status =
            unsafe { hid_get_report(hid_io_ptr, 1, HidReportType::InputReport, 8, buffer.as_mut_ptr() as *mut c_void) };
        assert_eq!(status, efi::Status::SUCCESS);
        assert_eq!(mock_usb.control_call_count.get(), 1);
    }

    #[test]
    fn get_report_feature_type_succeeds() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        let mut buffer = [0u8; 8];
        // SAFETY: device is a valid UsbHidDevice.
        let status =
            unsafe { hid_get_report(hid_io_ptr, 1, HidReportType::Feature, 8, buffer.as_mut_ptr() as *mut c_void) };
        assert_eq!(status, efi::Status::SUCCESS);
        assert_eq!(mock_usb.control_call_count.get(), 1);
    }

    #[test]
    fn get_report_usb_error_is_propagated() {
        for expected in [efi::Status::DEVICE_ERROR, efi::Status::ACCESS_DENIED, efi::Status::WARN_UNKNOWN_GLYPH] {
            let mock_usb = make_mock_usb_io(expected, efi::Status::SUCCESS);
            let device = make_device(&mock_usb, vec![0x05]);
            let hid_io_ptr = device.hid_io();
            let mut buffer = [0u8; 8];
            // SAFETY: device is a valid UsbHidDevice.
            let status = unsafe {
                hid_get_report(hid_io_ptr, 0, HidReportType::InputReport, 8, buffer.as_mut_ptr() as *mut c_void)
            };
            assert_eq!(status, expected);
        }
    }

    // ---- set_report tests ----

    #[test]
    fn set_report_null_this_returns_invalid_parameter() {
        let buffer = [0x01u8; 8];
        // SAFETY: testing null this handling.
        let status = unsafe {
            hid_set_report(core::ptr::null(), 0, HidReportType::OutputReport, 8, buffer.as_ptr() as *mut c_void)
        };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn set_report_null_buffer_returns_invalid_parameter() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        // SAFETY: device is a valid UsbHidDevice; testing null buffer.
        let status = unsafe { hid_set_report(hid_io_ptr, 0, HidReportType::OutputReport, 8, core::ptr::null_mut()) };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn set_report_zero_size_returns_invalid_parameter() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        let buffer = [0x01u8; 8];
        // SAFETY: device is a valid UsbHidDevice; testing zero size.
        let status =
            unsafe { hid_set_report(hid_io_ptr, 0, HidReportType::OutputReport, 0, buffer.as_ptr() as *mut c_void) };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn set_report_size_exceeds_u16_max_returns_invalid_parameter() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        let buffer = [0x01u8; 8];
        // SAFETY: device is a valid UsbHidDevice; testing oversized request.
        let status = unsafe {
            hid_set_report(
                hid_io_ptr,
                0,
                HidReportType::OutputReport,
                u16::MAX as usize + 1,
                buffer.as_ptr() as *mut c_void,
            )
        };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn set_report_input_type_returns_invalid_parameter() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        let buffer = [0x01u8; 8];
        // SAFETY: device is a valid UsbHidDevice; testing invalid report type.
        let status =
            unsafe { hid_set_report(hid_io_ptr, 0, HidReportType::InputReport, 8, buffer.as_ptr() as *mut c_void) };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn set_report_output_type_succeeds() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        let buffer = [0x01u8; 8];
        // SAFETY: device is a valid UsbHidDevice.
        let status =
            unsafe { hid_set_report(hid_io_ptr, 1, HidReportType::OutputReport, 8, buffer.as_ptr() as *mut c_void) };
        assert_eq!(status, efi::Status::SUCCESS);
        assert_eq!(mock_usb.control_call_count.get(), 1);
    }

    #[test]
    fn set_report_feature_type_succeeds() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        let buffer = [0x01u8; 8];
        // SAFETY: device is a valid UsbHidDevice.
        let status =
            unsafe { hid_set_report(hid_io_ptr, 1, HidReportType::Feature, 8, buffer.as_ptr() as *mut c_void) };
        assert_eq!(status, efi::Status::SUCCESS);
        assert_eq!(mock_usb.control_call_count.get(), 1);
    }

    #[test]
    fn set_report_usb_error_is_propagated() {
        for expected in [efi::Status::DEVICE_ERROR, efi::Status::ACCESS_DENIED, efi::Status::WARN_UNKNOWN_GLYPH] {
            let mock_usb = make_mock_usb_io(expected, efi::Status::SUCCESS);
            let device = make_device(&mock_usb, vec![0x05]);
            let hid_io_ptr = device.hid_io();
            let buffer = [0x01u8; 8];
            // SAFETY: device is a valid UsbHidDevice.
            let status = unsafe {
                hid_set_report(hid_io_ptr, 0, HidReportType::OutputReport, 8, buffer.as_ptr() as *mut c_void)
            };
            assert_eq!(status, expected);
        }
    }

    // ---- register_report_callback tests ----

    #[test]
    fn register_callback_null_this_returns_invalid_parameter() {
        // SAFETY: testing null this handling.
        let status =
            unsafe { hid_register_report_callback(core::ptr::null(), Some(test_callback), core::ptr::null_mut()) };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn register_callback_succeeds() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        // SAFETY: device is a valid UsbHidDevice.
        let status = unsafe { hid_register_report_callback(hid_io_ptr, Some(test_callback), core::ptr::null_mut()) };
        assert_eq!(status, efi::Status::SUCCESS);
        assert!(device.with_state(|context| {
            context
                .mutable
                .checked_lock()
                .expect("test state lock must be available")
                .report_callback
                .callback
                .is_some()
        }));
    }

    #[test]
    fn register_callback_already_started() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        // Register first callback.
        // SAFETY: device is a valid UsbHidDevice.
        let status = unsafe { hid_register_report_callback(hid_io_ptr, Some(test_callback), core::ptr::null_mut()) };
        assert_eq!(status, efi::Status::SUCCESS);
        // Second registration should fail.
        // SAFETY: device is a valid UsbHidDevice.
        let status = unsafe { hid_register_report_callback(hid_io_ptr, Some(test_callback), core::ptr::null_mut()) };
        assert_eq!(status, efi::Status::ALREADY_STARTED);
    }

    #[test]
    fn register_callback_clears_callback_on_transfer_failure() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::DEVICE_ERROR);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        // SAFETY: device is a valid UsbHidDevice.
        let status = unsafe { hid_register_report_callback(hid_io_ptr, Some(test_callback), core::ptr::null_mut()) };
        assert_eq!(status, efi::Status::DEVICE_ERROR);
        assert!(device.with_state(|context| {
            context
                .mutable
                .checked_lock()
                .expect("test state lock must be available")
                .report_callback
                .callback
                .is_none()
        }));
    }

    // ---- unregister_report_callback tests ----

    #[test]
    fn unregister_callback_null_this_returns_invalid_parameter() {
        // SAFETY: testing null this handling.
        let status = unsafe { hid_unregister_report_callback(core::ptr::null(), Some(test_callback)) };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn unregister_callback_not_started() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        // SAFETY: device is a valid UsbHidDevice; no callback registered.
        let status = unsafe { hid_unregister_report_callback(hid_io_ptr, Some(test_callback)) };
        assert_eq!(status, efi::Status::NOT_STARTED);
    }

    #[test]
    fn unregister_callback_wrong_callback_returns_not_started() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        // Register one callback, then try to unregister a different one.
        // SAFETY: device is a valid UsbHidDevice.
        let status = unsafe { hid_register_report_callback(hid_io_ptr, Some(test_callback), core::ptr::null_mut()) };
        assert_eq!(status, efi::Status::SUCCESS);
        // SAFETY: device is a valid UsbHidDevice.
        let status = unsafe { hid_unregister_report_callback(hid_io_ptr, Some(other_callback)) };
        assert_eq!(status, efi::Status::NOT_STARTED);
        assert!(device.with_state(|context| {
            context
                .mutable
                .checked_lock()
                .expect("test state lock must be available")
                .report_callback
                .callback
                .is_some()
        }));
    }

    #[test]
    fn unregister_callback_succeeds() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb, vec![0x05]);
        let hid_io_ptr = device.hid_io();
        // SAFETY: device is a valid UsbHidDevice.
        let status = unsafe { hid_register_report_callback(hid_io_ptr, Some(test_callback), core::ptr::null_mut()) };
        assert_eq!(status, efi::Status::SUCCESS);
        // SAFETY: device is a valid UsbHidDevice.
        let status = unsafe { hid_unregister_report_callback(hid_io_ptr, Some(test_callback)) };
        assert_eq!(status, efi::Status::SUCCESS);
        assert!(device.with_state(|context| {
            context
                .mutable
                .checked_lock()
                .expect("test state lock must be available")
                .report_callback
                .callback
                .is_none()
        }));
    }
}
