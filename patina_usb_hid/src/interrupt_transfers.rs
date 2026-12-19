//! Async interrupt transfer management for USB HID.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use core::{ffi::c_void, time::Duration};

use patina::standard::efi::{self, protocols::usb_io};

use patina::{component::service::uefi_services::timer_event::TimerType, error::EfiError};

use crate::{
    control_transfers,
    device::{UsbHidControllerState, UsbHidDevice},
};

/// Delay before re-submitting after a transfer error.
/// 100ms matches the standard EDKII `EFI_USB_INTERRUPT_DELAY`.
const RECOVERY_DELAY: Duration = Duration::from_millis(100);

/// Recovery timer notify handler that re-submits the async interrupt transfer
/// after a transfer error.
///
/// Registered as the closure body of the device's recovery timer event.
///
pub(crate) fn recovery_timer_notify(device: &UsbHidControllerState, usb_io: &usb_io::Protocol) {
    // If the callback was unregistered while the timer was armed, do not re-submit.
    let should_recover = {
        let state = match device.mutable.checked_lock() {
            Ok(state) => state,
            Err(error) => {
                log::error!("USB HID: cannot access recovery state: {error}");
                return;
            }
        };
        !state.unregistering && state.report_callback.callback.is_some()
    };
    if !should_recover {
        return;
    }

    if let Err(status) = initiate_async_interrupt_input_transfers(device, usb_io) {
        log::warn!("USB HID: recovery re-submit failed: {status:x?}");
    }
}

/// Initiates input reports from the endpoint by scheduling an async interrupt
/// transfer to poll the device.
pub fn initiate_async_interrupt_input_transfers(
    device: &UsbHidControllerState,
    usb_io: &usb_io::Protocol,
) -> Result<(), EfiError> {
    let context = {
        let mut state = device.mutable.checked_lock()?;
        if state.transfer_active {
            return Err(EfiError::AlreadyStarted);
        }
        let protocol = state.protocol.as_ref().ok_or(EfiError::NotStarted)?;
        let context = (protocol.interface() as *const UsbHidDevice).cast_mut().cast();
        state.transfer_active = true;
        context
    };
    // SAFETY: the caller holds the USB IO usage; transfer parameters and callback context are valid.
    let status = unsafe {
        (usb_io.async_interrupt_transfer)(
            (usb_io as *const usb_io::Protocol).cast_mut(),
            device.descriptors.int_in_endpoint_descriptor.endpoint_address,
            true.into(),
            device.descriptors.int_in_endpoint_descriptor.interval as usize,
            device.descriptors.int_in_endpoint_descriptor.max_packet_size as usize,
            Some(on_report_interrupt_complete),
            context,
        )
    };
    if status != efi::Status::SUCCESS {
        device.mutable.checked_lock()?.transfer_active = false;
        return Err(status.into());
    }

    Ok(())
}

/// Shuts down async interrupt transfers.
pub fn shutdown_async_interrupt_input_transfers(
    device: &UsbHidControllerState,
    usb_io: &usb_io::Protocol,
) -> Result<(), EfiError> {
    // Cancel the async interrupt transfer.
    // SAFETY: the caller holds the USB IO usage; cancellation parameters are valid.
    let status = unsafe {
        (usb_io.async_interrupt_transfer)(
            (usb_io as *const usb_io::Protocol).cast_mut(),
            device.descriptors.int_in_endpoint_descriptor.endpoint_address,
            false.into(),
            0,
            0,
            None,
            core::ptr::null_mut(),
        )
    };
    if status != efi::Status::SUCCESS && status != efi::Status::NOT_FOUND {
        log::warn!("USB HID: unexpected error shutting down async transfer: {status:x?}");
        return Err(status.into());
    }
    device.mutable.checked_lock()?.transfer_active = false;

    Ok(())
}

// The installed wrapper outlives cancellation. Resolve ControllerDriver state before touching controller data,
// including callbacks delivered synchronously while Stop has exclusive access to the controller state.
unsafe extern "efiapi" fn on_report_interrupt_complete(
    data: *mut c_void,
    data_length: usize,
    context: *mut c_void,
    result: u32,
) -> efi::Status {
    if context.is_null() {
        return efi::Status::INVALID_PARAMETER;
    }
    // SAFETY: the installed HidIo wrapper is not uninstalled until async cancellation succeeds.
    let device = unsafe { &*UsbHidDevice::from_hid_io_protocol(context.cast()) };
    device
        .with_controller(|device, usb_io| complete_report(device, usb_io, data, data_length, result))
        .and_then(|result| result)
        .map_or_else(efi::Status::from, |()| efi::Status::SUCCESS)
}

fn complete_report(
    device: &UsbHidControllerState,
    usb_io: &usb_io::Protocol,
    data: *mut c_void,
    data_length: usize,
    result: u32,
) -> Result<(), EfiError> {
    let unregistering = device.mutable.checked_lock()?.unregistering;
    if unregistering {
        return Ok(());
    }

    if result != usb_io::NOERROR {
        // Handle stall by clearing the endpoint halt.
        if (result & usb_io::ERR_STALL) != 0 {
            let _ = control_transfers::usb_clear_endpoint_halt(
                usb_io,
                device.descriptors.int_in_endpoint_descriptor.endpoint_address,
            );
        }

        if shutdown_async_interrupt_input_transfers(device, usb_io).is_err() {
            return Err(EfiError::DeviceError);
        }

        // Arm the recovery timer for delayed re-submission.
        let recovery_event = device.mutable.checked_lock()?.recovery_event;
        if let Some(event) = recovery_event {
            let _ = device.services.timers.set_timer(event, TimerType::Relative(RECOVERY_DELAY));
        }

        return Err(EfiError::DeviceError);
    }

    if data_length > u16::MAX as usize {
        return Err(EfiError::DeviceError);
    }

    if data_length == 0 || data.is_null() {
        return Ok(());
    }

    let report_callback = device.mutable.checked_lock()?.report_callback;
    if let Some(callback) = report_callback.callback {
        // SAFETY: callback was registered via HidIo protocol; data and context are valid.
        unsafe { callback(data_length as u16, data, report_callback.context) };
    }

    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use alloc::vec;
    use core::{
        cell::Cell,
        sync::atomic::{AtomicU16, AtomicUsize, Ordering},
    };

    use patina::component::service::{
        Service,
        uefi_services::{
            event::Event,
            timer_event::{MockTimerEventServicesBackend, TimerEventServices},
        },
    };

    use crate::test_stubs::TestDevice;

    // ---- Mock USB IO ----

    /// Mock USB IO context. `protocol` must be the first field so extern mock
    /// functions can recover mock state from the `this` pointer.
    #[repr(C)]
    struct MockUsbIo {
        protocol: usb_io::Protocol,
        control_transfer_status: efi::Status,
        async_transfer_status: efi::Status,
        async_call_count: Cell<usize>,
        control_call_count: Cell<usize>,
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
        mock.async_call_count.set(mock.async_call_count.get() + 1);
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
            async_call_count: Cell::new(0),
            control_call_count: Cell::new(0),
        }
    }

    // ---- Timer services for tests ----

    fn make_device(usb_io: &MockUsbIo) -> TestDevice<'_> {
        TestDevice::new(&usb_io.protocol, vec![0x05, 0x01])
    }

    // ---- initiate tests ----

    #[test]
    fn initiate_transfers_succeeds() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb);
        assert!(device.with_protocol(initiate_async_interrupt_input_transfers).is_ok());
        assert_eq!(mock_usb.async_call_count.get(), 1);
    }

    #[test]
    fn initiate_transfers_returns_error_on_failure() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::DEVICE_ERROR);
        let device = make_device(&mock_usb);
        assert_eq!(device.with_protocol(initiate_async_interrupt_input_transfers), Err(EfiError::DeviceError),);
    }

    // ---- shutdown tests ----

    #[test]
    fn shutdown_transfers_succeeds() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb);
        assert!(device.with_protocol(shutdown_async_interrupt_input_transfers).is_ok());
        assert_eq!(mock_usb.async_call_count.get(), 1);
    }

    #[test]
    fn shutdown_transfers_tolerates_not_found() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::NOT_FOUND);
        let device = make_device(&mock_usb);
        assert!(device.with_protocol(shutdown_async_interrupt_input_transfers).is_ok());
    }

    #[test]
    fn shutdown_transfers_propagates_unexpected_error() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::DEVICE_ERROR);
        let device = make_device(&mock_usb);
        assert_eq!(device.with_protocol(shutdown_async_interrupt_input_transfers), Err(EfiError::DeviceError));
    }

    // ---- on_report_interrupt_complete tests ----

    #[test]
    fn callback_null_context_returns_invalid_parameter() {
        let report = [0u8; 8];
        // SAFETY: testing null context handling.
        let status = unsafe {
            on_report_interrupt_complete(
                report.as_ptr() as *mut c_void,
                report.len(),
                core::ptr::null_mut(),
                usb_io::NOERROR,
            )
        };
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn callback_usb_error_returns_device_error_and_arms_timer() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb);
        let device_ptr = device.hid_io().cast_mut();
        // SAFETY: device_ptr is a valid UsbHidDevice.
        let status = unsafe {
            on_report_interrupt_complete(
                core::ptr::null_mut(),
                0,
                device_ptr as *mut c_void,
                0x01, // non-zero = error, but not stall
            )
        };
        assert_eq!(status, efi::Status::DEVICE_ERROR);
        // Should have called async transfer once (cancel only; re-submit is via recovery timer).
        assert_eq!(mock_usb.async_call_count.get(), 1);
        // Should not have called control transfer (no stall).
        assert_eq!(mock_usb.control_call_count.get(), 0);
    }

    #[test]
    fn callback_stall_error_clears_halt_and_arms_timer() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb);
        let device_ptr = device.hid_io().cast_mut();
        // SAFETY: device_ptr is a valid UsbHidDevice.
        let status = unsafe {
            on_report_interrupt_complete(core::ptr::null_mut(), 0, device_ptr as *mut c_void, usb_io::ERR_STALL)
        };
        assert_eq!(status, efi::Status::DEVICE_ERROR);
        // Should have called control transfer to clear endpoint halt.
        assert_eq!(mock_usb.control_call_count.get(), 1);
        // Should have called async transfer once (cancel only; re-submit is via recovery timer).
        assert_eq!(mock_usb.async_call_count.get(), 1);
    }

    #[test]
    fn callback_data_length_exceeds_u16_max_returns_device_error() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb);
        let device_ptr = device.hid_io().cast_mut();
        // SAFETY: device_ptr is a valid UsbHidDevice.
        let status = unsafe {
            on_report_interrupt_complete(
                0x1000 as *mut c_void, // non-null
                u16::MAX as usize + 1,
                device_ptr as *mut c_void,
                usb_io::NOERROR,
            )
        };
        assert_eq!(status, efi::Status::DEVICE_ERROR);
    }

    #[test]
    fn callback_zero_length_returns_success() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb);
        let device_ptr = device.hid_io().cast_mut();
        // SAFETY: device_ptr is a valid UsbHidDevice.
        let status = unsafe {
            on_report_interrupt_complete(core::ptr::null_mut(), 0, device_ptr as *mut c_void, usb_io::NOERROR)
        };
        assert_eq!(status, efi::Status::SUCCESS);
    }

    #[test]
    fn callback_null_data_returns_success() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb);
        let device_ptr = device.hid_io().cast_mut();
        // SAFETY: device_ptr is a valid UsbHidDevice.
        let status = unsafe {
            on_report_interrupt_complete(core::ptr::null_mut(), 8, device_ptr as *mut c_void, usb_io::NOERROR)
        };
        assert_eq!(status, efi::Status::SUCCESS);
    }

    #[test]
    fn callback_no_registered_callback_returns_success() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb);
        let device_ptr = device.hid_io().cast_mut();
        let report = [0xAAu8; 4];
        // No callback registered — should silently succeed.
        // SAFETY: device_ptr is a valid UsbHidDevice.
        let status = unsafe {
            on_report_interrupt_complete(
                report.as_ptr() as *mut c_void,
                report.len(),
                device_ptr as *mut c_void,
                usb_io::NOERROR,
            )
        };
        assert_eq!(status, efi::Status::SUCCESS);
    }

    // Shared atomic counters for the test callback below.
    static CALLBACK_INVOCATIONS: AtomicUsize = AtomicUsize::new(0);
    static CALLBACK_REPORT_SIZE: AtomicU16 = AtomicU16::new(0);

    unsafe extern "efiapi" fn counting_callback(
        report_buffer_size: u16,
        _report_buffer: *mut c_void,
        _context: *mut c_void,
    ) {
        CALLBACK_INVOCATIONS.fetch_add(1, Ordering::SeqCst);
        CALLBACK_REPORT_SIZE.store(report_buffer_size, Ordering::SeqCst);
    }

    #[test]
    fn callback_invokes_registered_callback_with_report() {
        CALLBACK_INVOCATIONS.store(0, Ordering::SeqCst);
        CALLBACK_REPORT_SIZE.store(0, Ordering::SeqCst);

        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb);
        device.with_state(|context| {
            context.mutable.checked_lock().expect("test state lock must be available").report_callback.callback =
                Some(counting_callback)
        });
        let device_ptr = device.hid_io().cast_mut();
        let report = [0x10u8, 0x20, 0x30];
        // SAFETY: device_ptr is a valid UsbHidDevice; report is valid.
        let status = unsafe {
            on_report_interrupt_complete(
                report.as_ptr() as *mut c_void,
                report.len(),
                device_ptr as *mut c_void,
                usb_io::NOERROR,
            )
        };
        assert_eq!(status, efi::Status::SUCCESS);
        assert_eq!(CALLBACK_INVOCATIONS.load(Ordering::SeqCst), 1);
        assert_eq!(CALLBACK_REPORT_SIZE.load(Ordering::SeqCst), 3);
    }

    // ---- Timer-based recovery tests ----

    fn sentinel_event() -> Event {
        Event::from_raw(0xBEEF as *mut c_void).unwrap()
    }

    /// Builds timer services that record each `set_timer` call into `calls`.
    fn recording_timer_services(calls: &'static AtomicUsize) -> Service<TimerEventServices> {
        let mut mock = MockTimerEventServicesBackend::new();
        mock.expect_set_timer()
            .withf(|event, timer_type| *event == sentinel_event() && *timer_type == TimerType::Relative(RECOVERY_DELAY))
            .returning(move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        mock.expect_set_timer().withf(|_, timer_type| *timer_type == TimerType::Cancel).returning(|_, _| Ok(()));
        TimerEventServices::mock(mock)
    }

    fn make_device_with_timer(usb_io: &MockUsbIo, timer_services: Service<TimerEventServices>) -> TestDevice<'_> {
        let device = make_device(usb_io);
        device.configure_state(|context| {
            context.services.timers = timer_services;
            context.mutable.checked_lock().expect("test state lock must be available").recovery_event =
                Some(sentinel_event());
        });
        device
    }

    #[test]
    fn callback_error_arms_recovery_timer_instead_of_immediate_resubmit() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let device = make_device_with_timer(&mock_usb, recording_timer_services(&CALLS));
        let device_ptr = device.hid_io().cast_mut();
        // SAFETY: device_ptr is a valid UsbHidDevice.
        let status = unsafe { on_report_interrupt_complete(core::ptr::null_mut(), 0, device_ptr as *mut c_void, 0x01) };
        assert_eq!(status, efi::Status::DEVICE_ERROR);
        // Should have called async transfer once (cancel only, no immediate re-submit).
        assert_eq!(mock_usb.async_call_count.get(), 1);
        // Recovery timer should have been armed.
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn callback_stall_error_with_timer_clears_halt_and_arms_timer() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let device = make_device_with_timer(&mock_usb, recording_timer_services(&CALLS));
        let device_ptr = device.hid_io().cast_mut();
        // SAFETY: device_ptr is a valid UsbHidDevice.
        let status = unsafe {
            on_report_interrupt_complete(core::ptr::null_mut(), 0, device_ptr as *mut c_void, usb_io::ERR_STALL)
        };
        assert_eq!(status, efi::Status::DEVICE_ERROR);
        // Should have cleared endpoint halt via control transfer.
        assert_eq!(mock_usb.control_call_count.get(), 1);
        // Should have called async transfer once (cancel only).
        assert_eq!(mock_usb.async_call_count.get(), 1);
        // Recovery timer should have been armed.
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn recovery_timer_does_not_resubmit_after_callback_unregistered() {
        let mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        let device = make_device(&mock_usb);
        // No callback registered — simulates unregister having cleared it.
        assert!(device.with_state(|context| {
            context
                .mutable
                .checked_lock()
                .expect("test state lock must be available")
                .report_callback
                .callback
                .is_none()
        }));
        // Simulate the recovery timer firing.
        device.recover();
        // Should NOT have attempted to re-submit async transfers.
        assert_eq!(mock_usb.async_call_count.get(), 0);
    }

    #[test]
    fn recovery_submission_can_reenter_report_and_unregister() {
        extern "efiapi" fn submit_and_complete(
            this: *mut usb_io::Protocol,
            _endpoint: u8,
            is_new_transfer: efi::Boolean,
            _polling_interval: usize,
            _data_length: usize,
            callback: Option<usb_io::AsyncUsbTransferCallback>,
            context: *mut c_void,
        ) -> efi::Status {
            // SAFETY: this is the protocol field of the test's MockUsbIo.
            let mock = unsafe { MockUsbIo::from_this(this) };
            mock.async_call_count.set(mock.async_call_count.get() + 1);
            if bool::from(is_new_transfer) {
                let mut report = [0x01u8];
                // SAFETY: the submission supplied a live device context and report is valid.
                let status =
                    unsafe { callback.unwrap()(report.as_mut_ptr().cast(), report.len(), context, usb_io::NOERROR) };
                assert_eq!(status, efi::Status::SUCCESS);
            }
            efi::Status::SUCCESS
        }

        unsafe extern "efiapi" fn unregister_on_report(_size: u16, _data: *mut c_void, context: *mut c_void) {
            // SAFETY: context points to the device allocated below and remains live throughout recovery.
            let device = unsafe { &*context.cast::<UsbHidDevice>() };
            assert!(device.with_controller(|context, _| context.mutable.try_lock().is_ok()).unwrap());
            // SAFETY: the protocol and matching callback are valid.
            let status =
                unsafe { (device.hid_io.unregister_report_callback)(&device.hid_io, Some(unregister_on_report)) };
            assert_eq!(status, efi::Status::SUCCESS);
        }

        let mut mock_usb = make_mock_usb_io(efi::Status::SUCCESS, efi::Status::SUCCESS);
        mock_usb.protocol.async_interrupt_transfer = submit_and_complete;
        let device = make_device(&mock_usb);
        device.with_state(|context| {
            let mut state = context.mutable.checked_lock().expect("test state lock must be available");
            state.report_callback.callback = Some(unregister_on_report);
            state.report_callback.context = device.wrapper().cast_mut().cast();
        });
        device.recover();
        assert!(device.with_state(|context| {
            context
                .mutable
                .checked_lock()
                .expect("test state lock must be available")
                .report_callback
                .callback
                .is_none()
        }));
        assert_eq!(mock_usb.async_call_count.get(), 2);
    }
}
