//! Absolute Pointer Protocol FFI Support.
//!
//! This module manages the Absolute Pointer Protocol FFI.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use alloc::boxed::Box;

use patina::{
    BinaryGuid,
    component::service::uefi_services::{
        driver_model::controller_driver::ControllerStateRef,
        event::{Event, Tpl},
        protocol::InstalledProtocol,
    },
    error::EfiError,
    protocol::ProtocolInterface,
    standard::efi::{self, protocols},
};

use hidparser::report_data_types::Usage;

use super::{
    AxisResolution, BUTTON_MAX, BUTTON_MIN, DIGITIZER_SWITCH_MAX, DIGITIZER_SWITCH_MIN, GENERIC_DESKTOP_WHEEL,
    GENERIC_DESKTOP_X, GENERIC_DESKTOP_Y, GENERIC_DESKTOP_Z, PointerHidHandler, PointerProcessor, Z_AXIS_RESOLUTION,
    with_pointer,
};
use crate::HidServices;

/// FFI context. Entry points resolve the ControllerDriver-owned handler through the controller reference.
/// Its mutable input state is protected by a TPL_NOTIFY mutex.
///
/// The absolute_pointer element must be the first element in the structure so that the full structure can be
/// recovered by simple casting.
#[repr(C)]
pub(crate) struct AbsolutePointerFfi {
    absolute_pointer: protocols::absolute_pointer::Protocol,
    services: HidServices,
    controller_ref: ControllerStateRef<crate::hid::HidDriver>,
}

// SAFETY: `absolute_pointer` is the first field of `#[repr(C)] AbsolutePointerFfi`, so a pointer to
// `AbsolutePointerFfi` is a valid pointer to `protocols::absolute_pointer::Protocol`.
unsafe impl ProtocolInterface for AbsolutePointerFfi {
    const PROTOCOL_GUID: BinaryGuid = BinaryGuid(protocols::absolute_pointer::PROTOCOL_GUID);
}

impl Drop for AbsolutePointerFfi {
    fn drop(&mut self) {
        if !self.absolute_pointer.mode.is_null() {
            // SAFETY: mode was created via Box::into_raw during install and is non-null (checked above).
            drop(unsafe { Box::from_raw(self.absolute_pointer.mode) });
        }
    }
}

impl AbsolutePointerFfi {
    /// Installs the absolute pointer protocol. If successful, returns the owned installation token, which must be
    /// passed to [`Self::uninstall`]. The wait event is recorded in the handler's state for independent cleanup.
    ///
    /// The handler is borrowed only during installation; the context and callback retain the supplied controller reference.
    pub(crate) fn install(
        services: &HidServices,
        controller_ref: ControllerStateRef<crate::hid::HidDriver>,
        pointer_handler: &PointerHidHandler,
        mode: protocols::absolute_pointer::Mode,
    ) -> Result<InstalledProtocol<Self>, EfiError> {
        let callback_services = services.clone();
        let wait_for_input_event = services.events.on_wait_event(Tpl::Notify, move |event| {
            Self::signal_if_input_available(&callback_services, controller_ref, event);
        })?;
        match pointer_handler.state.checked_lock() {
            Ok(mut state) => state.wait_for_input_event = Some(wait_for_input_event),
            Err(error) => {
                if let Err(cleanup_error) = services.events.close_event(wait_for_input_event) {
                    log::error!("Failed to roll back wait_for_input after state lock failure: {cleanup_error:?}");
                }
                return Err(EfiError::from(error));
            }
        }

        let context = Box::new(AbsolutePointerFfi {
            absolute_pointer: protocols::absolute_pointer::Protocol {
                reset: Self::absolute_pointer_reset,
                get_state: Self::absolute_pointer_get_state,
                mode: Box::into_raw(Box::new(mode)),
                wait_for_input: wait_for_input_event.as_raw(),
            },
            services: services.clone(),
            controller_ref,
        });

        match services.protocols.install_protocol_owned(Some(controller_ref.controller()), context) {
            Ok(installed) => Ok(installed),
            Err(error) => {
                if let Err(cleanup_error) = pointer_handler.uninstall_wait_for_input_event() {
                    log::error!("Failed to close wait_for_input after install failure: {cleanup_error:?}");
                }
                Err(EfiError::from(error))
            }
        }
    }

    // Initializes the absolute_pointer mode structure.
    pub(super) fn initialize_mode(
        processor: &PointerProcessor,
        resolution: AxisResolution,
    ) -> protocols::absolute_pointer::Mode {
        let mut mode: protocols::absolute_pointer::Mode = Default::default();

        if processor.advertised_usages.contains(&Usage::from(GENERIC_DESKTOP_X)) {
            mode.absolute_max_x = resolution.x;
            mode.absolute_min_x = 0;
        } else {
            log::warn!("No x-axis usages found in the report descriptor.");
        }

        if processor.advertised_usages.contains(&Usage::from(GENERIC_DESKTOP_Y)) {
            mode.absolute_max_y = resolution.y;
            mode.absolute_min_y = 0;
        } else {
            log::warn!("No y-axis usages found in the report descriptor.");
        }

        if processor.advertised_usages.contains(&Usage::from(GENERIC_DESKTOP_Z))
            || processor.advertised_usages.contains(&Usage::from(GENERIC_DESKTOP_WHEEL))
        {
            mode.absolute_max_z = Z_AXIS_RESOLUTION;
            mode.absolute_min_z = 0;
        }

        let has_multiple_buttons = processor
            .advertised_usages
            .iter()
            .filter(|x| matches!((**x).into(), BUTTON_MIN..=BUTTON_MAX | DIGITIZER_SWITCH_MIN..=DIGITIZER_SWITCH_MAX))
            .nth(1)
            .is_some();

        if has_multiple_buttons {
            mode.attributes |= protocols::absolute_pointer::SUPPORTS_ALT_ACTIVE;
        }

        mode
    }

    /// Uninstalls the absolute pointer protocol and frees its context. The handler closes its wait event separately.
    pub(crate) fn uninstall(
        services: &HidServices,
        installed: InstalledProtocol<Self>,
    ) -> Result<(), (EfiError, InstalledProtocol<Self>)> {
        match services.protocols.uninstall_protocol(installed) {
            Ok(context) => {
                drop(context);
                Ok(())
            }
            Err((error, installed)) => {
                log::error!("Failed to uninstall absolute_pointer interface: {:?}", error);
                // The protocol is still installed, so the token stays allocated for retry.
                Err((EfiError::from(error), installed))
            }
        }
    }

    /// Signals `event` if pointer input is available.
    ///
    /// This is the notify logic for the wait_for_input event.
    fn signal_if_input_available(
        services: &HidServices,
        controller: ControllerStateRef<crate::hid::HidDriver>,
        event: Event,
    ) {
        let _ = with_pointer(controller, |pointer_handler| {
            let state_changed = match pointer_handler.state.checked_lock() {
                Ok(state) => state.cursor_state.state_changed,
                Err(error) => {
                    log::error!("Cannot check wait_for_input: {error}");
                    return;
                }
            };
            if state_changed && let Err(error) = services.events.signal_event(event) {
                log::error!("Failed to signal wait_for_input: {:?}", error);
            }
        });
    }

    // Resets the pointer state — part of the absolute_pointer protocol interface.
    extern "efiapi" fn absolute_pointer_reset(
        this: *mut protocols::absolute_pointer::Protocol,
        _extended_verification: bool,
    ) -> efi::Status {
        if this.is_null() {
            return efi::Status::INVALID_PARAMETER;
        }
        // SAFETY: this is the first field of #[repr(C)] AbsolutePointerFfi, non-null (checked above).
        let context =
            unsafe { (this as *const AbsolutePointerFfi).as_ref() }.expect("context pointer should not be null");
        with_pointer(context.controller_ref, |pointer_handler| {
            match pointer_handler.state.checked_lock() {
                Ok(mut state) => state.reset(),
                Err(error) => return EfiError::from(error).into(),
            }
            efi::Status::SUCCESS
        })
        .unwrap_or_else(efi::Status::from)
    }

    // Returns the current pointer state — part of the absolute_pointer protocol interface.
    extern "efiapi" fn absolute_pointer_get_state(
        this: *mut protocols::absolute_pointer::Protocol,
        state: *mut protocols::absolute_pointer::State,
    ) -> efi::Status {
        if this.is_null() || state.is_null() {
            return efi::Status::INVALID_PARAMETER;
        }

        // SAFETY: this is the first field of #[repr(C)] AbsolutePointerFfi, non-null (checked above).
        let context =
            unsafe { (this as *const AbsolutePointerFfi).as_ref() }.expect("context pointer should not be null");
        with_pointer(context.controller_ref, |pointer_handler| {
            let mut handler_state = match pointer_handler.state.checked_lock() {
                Ok(state) => state,
                Err(error) => return EfiError::from(error).into(),
            };
            let cursor_state = &mut handler_state.cursor_state;
            if cursor_state.state_changed {
                // SAFETY: state is non-null (checked above), using write_unaligned to avoid any alignment issues.
                unsafe {
                    state.write_unaligned(cursor_state.current_state);
                }
                cursor_state.state_changed = false;
                efi::Status::SUCCESS
            } else {
                efi::Status::NOT_READY
            }
        })
        .unwrap_or_else(efi::Status::from)
    }
}

#[cfg(test)]
mod test {
    use alloc::rc::Rc;
    use core::{
        cell::Cell,
        ptr,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use alloc::boxed::Box;
    use patina::standard::efi::{self, protocols};

    use hidparser::report_data_types::Usage;
    use patina::{
        component::service::uefi_services::{event::EventError, protocol::ProtocolError},
        error::EfiError,
    };

    use super::*;
    use crate::hid_io::HidReportReceiver;
    use crate::pointer::test::TestPointer;
    use crate::{
        pointer::{
            BUTTON_MIN, CENTER, DEFAULT_AXIS_RESOLUTION, GENERIC_DESKTOP_WHEEL, GENERIC_DESKTOP_X, GENERIC_DESKTOP_Y,
            GENERIC_DESKTOP_Z,
        },
        test_stubs::{mock_services, test_event, test_handle},
    };

    fn mock_boot_services() -> HidServices {
        mock_services(|_, _, _| {})
    }

    /// Builds a context using the fixture's controller reference, a null wait event, and a heap-allocated mode.
    fn test_context(boot_services: HidServices, handler: &TestPointer) -> AbsolutePointerFfi {
        AbsolutePointerFfi {
            absolute_pointer: protocols::absolute_pointer::Protocol {
                reset: AbsolutePointerFfi::absolute_pointer_reset,
                get_state: AbsolutePointerFfi::absolute_pointer_get_state,
                mode: Box::into_raw(Box::new(handler.initialize_mode().unwrap())),
                wait_for_input: ptr::null_mut(),
            },
            services: boot_services,
            controller_ref: handler.controller_ref(),
        }
    }

    // --- initialize_mode tests ---

    #[test]
    fn initialize_mode_sets_xy_axes() {
        let mut handler = PointerProcessor::new();
        handler.advertised_usages.insert(Usage::from(GENERIC_DESKTOP_X));
        handler.advertised_usages.insert(Usage::from(GENERIC_DESKTOP_Y));

        let mode = AbsolutePointerFfi::initialize_mode(&handler, AxisResolution::default());

        assert_eq!(mode.absolute_max_x, DEFAULT_AXIS_RESOLUTION);
        assert_eq!(mode.absolute_min_x, 0);
        assert_eq!(mode.absolute_max_y, DEFAULT_AXIS_RESOLUTION);
        assert_eq!(mode.absolute_min_y, 0);
        assert_eq!(mode.absolute_max_z, 0);
        assert_eq!(mode.attributes, 0);
    }

    #[test]
    fn initialize_mode_uses_configured_xy_resolution() {
        let mut processor = PointerProcessor::new();
        processor.advertised_usages.extend([
            Usage::from(GENERIC_DESKTOP_X),
            Usage::from(GENERIC_DESKTOP_Y),
            Usage::from(GENERIC_DESKTOP_WHEEL),
        ]);

        let mode = AbsolutePointerFfi::initialize_mode(&processor, AxisResolution { x: 1920, y: 1080 });

        assert_eq!(mode.absolute_max_x, 1920);
        assert_eq!(mode.absolute_max_y, 1080);
        assert_eq!(mode.absolute_max_z, Z_AXIS_RESOLUTION);
    }

    #[test]
    fn initialize_mode_sets_z_axis_for_z_usage() {
        let mut handler = PointerProcessor::new();
        handler.advertised_usages.insert(Usage::from(GENERIC_DESKTOP_Z));

        let mode = AbsolutePointerFfi::initialize_mode(&handler, AxisResolution::default());

        assert_eq!(mode.absolute_max_z, Z_AXIS_RESOLUTION);
        assert_eq!(mode.absolute_min_z, 0);
    }

    #[test]
    fn initialize_mode_sets_z_axis_for_wheel_usage() {
        let mut handler = PointerProcessor::new();
        handler.advertised_usages.insert(Usage::from(GENERIC_DESKTOP_WHEEL));

        let mode = AbsolutePointerFfi::initialize_mode(&handler, AxisResolution::default());

        assert_eq!(mode.absolute_max_z, Z_AXIS_RESOLUTION);
        assert_eq!(mode.absolute_min_z, 0);
    }

    #[test]
    fn initialize_mode_sets_alt_active_for_multiple_buttons() {
        let mut handler = PointerProcessor::new();
        handler.advertised_usages.insert(Usage::from(BUTTON_MIN));
        handler.advertised_usages.insert(Usage::from(BUTTON_MIN + 1));

        let mode = AbsolutePointerFfi::initialize_mode(&handler, AxisResolution::default());

        assert_ne!(mode.attributes & protocols::absolute_pointer::SUPPORTS_ALT_ACTIVE, 0);
    }

    #[test]
    fn initialize_mode_no_alt_active_for_single_button() {
        let mut handler = PointerProcessor::new();
        handler.advertised_usages.insert(Usage::from(BUTTON_MIN));

        let mode = AbsolutePointerFfi::initialize_mode(&handler, AxisResolution::default());

        assert_eq!(mode.attributes & protocols::absolute_pointer::SUPPORTS_ALT_ACTIVE, 0);
    }

    #[test]
    fn initialize_mode_no_usages_returns_zeroed_mode() {
        let handler = PointerProcessor::new();

        let mode = AbsolutePointerFfi::initialize_mode(&handler, AxisResolution::default());

        assert_eq!(mode.absolute_max_x, 0);
        assert_eq!(mode.absolute_max_y, 0);
        assert_eq!(mode.absolute_max_z, 0);
        assert_eq!(mode.attributes, 0);
    }

    // --- FFI callback tests ---

    #[test]
    fn reset_returns_invalid_parameter_on_null() {
        let status = AbsolutePointerFfi::absolute_pointer_reset(ptr::null_mut(), false);
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn reset_clears_state() {
        let boot_services = mock_boot_services();
        let handler = TestPointer::new(boot_services.clone());
        // Set up some non-default state.
        {
            let mut state = handler.state.checked_lock().expect("test state lock must be available");
            state.cursor_state.current_state.current_x = 100;
            state.cursor_state.state_changed = true;
        }

        let mut ctx = test_context(boot_services, &handler);
        let status = AbsolutePointerFfi::absolute_pointer_reset(&mut ctx.absolute_pointer as *mut _, false);

        assert_eq!(status, efi::Status::SUCCESS);
        let state = handler.state.checked_lock().expect("test state lock must be available");
        assert_eq!(state.cursor_state.current_state.current_x, CENTER);
        assert_eq!(state.cursor_state.current_state.current_y, CENTER);
        assert!(!state.cursor_state.state_changed);
    }

    #[test]
    fn reset_returns_device_error_when_pointer_unavailable() {
        let boot_services = mock_boot_services();
        let handler = TestPointer::new(boot_services.clone());
        handler.begin_shutdown();
        let mut ctx = AbsolutePointerFfi {
            absolute_pointer: protocols::absolute_pointer::Protocol {
                reset: AbsolutePointerFfi::absolute_pointer_reset,
                get_state: AbsolutePointerFfi::absolute_pointer_get_state,
                mode: ptr::null_mut(),
                wait_for_input: ptr::null_mut(),
            },
            services: boot_services,
            controller_ref: handler.controller_ref(),
        };

        let status = AbsolutePointerFfi::absolute_pointer_reset(&mut ctx.absolute_pointer as *mut _, false);
        assert_eq!(status, efi::Status::DEVICE_ERROR);
    }

    #[test]
    fn get_state_returns_invalid_parameter_on_null_this() {
        let status = AbsolutePointerFfi::absolute_pointer_get_state(
            ptr::null_mut(),
            &mut protocols::absolute_pointer::State::default(),
        );
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn get_state_returns_invalid_parameter_on_null_state() {
        let boot_services = mock_boot_services();
        let handler = TestPointer::new(boot_services.clone());
        let mut ctx = test_context(boot_services, &handler);

        let status =
            AbsolutePointerFfi::absolute_pointer_get_state(&mut ctx.absolute_pointer as *mut _, ptr::null_mut());
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn get_state_returns_not_ready_when_unchanged() {
        let boot_services = mock_boot_services();
        let handler = TestPointer::new(boot_services.clone());
        let mut ctx = test_context(boot_services, &handler);
        let mut state = protocols::absolute_pointer::State::default();

        let status = AbsolutePointerFfi::absolute_pointer_get_state(&mut ctx.absolute_pointer as *mut _, &mut state);
        assert_eq!(status, efi::Status::NOT_READY);
    }

    #[test]
    fn get_state_returns_state_and_clears_flag() {
        let boot_services = mock_boot_services();
        let handler = TestPointer::new(boot_services.clone());
        {
            let mut state = handler.state.checked_lock().expect("test state lock must be available");
            state.cursor_state.current_state.current_x = 200;
            state.cursor_state.current_state.current_y = 300;
            state.cursor_state.current_state.active_buttons = 1;
            state.cursor_state.state_changed = true;
        }

        let mut ctx = test_context(boot_services, &handler);
        let mut out_state = protocols::absolute_pointer::State::default();

        let status =
            AbsolutePointerFfi::absolute_pointer_get_state(&mut ctx.absolute_pointer as *mut _, &mut out_state);

        assert_eq!(status, efi::Status::SUCCESS);
        assert_eq!(out_state.current_x, 200);
        assert_eq!(out_state.current_y, 300);
        assert_eq!(out_state.active_buttons, 1);
        // Flag should be cleared after read.
        assert!(!handler.state.checked_lock().expect("test state lock must be available").cursor_state.state_changed);
    }

    #[test]
    fn get_state_returns_device_error_when_pointer_unavailable() {
        let boot_services = mock_boot_services();
        let handler = TestPointer::new(boot_services.clone());
        handler.begin_shutdown();
        let mut ctx = AbsolutePointerFfi {
            absolute_pointer: protocols::absolute_pointer::Protocol {
                reset: AbsolutePointerFfi::absolute_pointer_reset,
                get_state: AbsolutePointerFfi::absolute_pointer_get_state,
                mode: ptr::null_mut(),
                wait_for_input: ptr::null_mut(),
            },
            services: boot_services,
            controller_ref: handler.controller_ref(),
        };

        let status = AbsolutePointerFfi::absolute_pointer_get_state(
            &mut ctx.absolute_pointer as *mut _,
            &mut protocols::absolute_pointer::State::default(),
        );
        assert_eq!(status, efi::Status::DEVICE_ERROR);
    }

    #[test]
    fn signal_if_input_available_signals_event_when_state_changed() {
        static SIGNALS: AtomicUsize = AtomicUsize::new(0);
        let services = mock_services(|_, events, _| {
            events.expect_signal_event().returning(|event| {
                assert_eq!(event, test_event(0x1234));
                SIGNALS.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        });

        let handler = TestPointer::new(services.clone());
        handler.state.checked_lock().expect("test state lock must be available").cursor_state.state_changed = true;

        let ctx = test_context(services, &handler);
        AbsolutePointerFfi::signal_if_input_available(&ctx.services, ctx.controller_ref, test_event(0x1234));
        assert_eq!(SIGNALS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn signal_if_input_available_does_not_signal_when_unchanged() {
        let services = mock_services(|_, events, _| {
            events.expect_signal_event().never();
        });

        let handler = TestPointer::new(services.clone());
        // state_changed defaults to false.

        let ctx = test_context(services, &handler);
        AbsolutePointerFfi::signal_if_input_available(&ctx.services, ctx.controller_ref, test_event(0x1234));
    }

    #[test]
    fn signal_if_input_available_ignores_unavailable_pointer() {
        let services = mock_services(|_, events, _| {
            events.expect_signal_event().never();
        });
        let handler = TestPointer::new(services.clone());
        let ctx = test_context(services, &handler);
        handler.begin_shutdown();
        AbsolutePointerFfi::signal_if_input_available(&ctx.services, ctx.controller_ref, test_event(0x1234));
    }

    // --- install/uninstall tests ---

    #[test]
    fn installed_wait_callback_signals_only_when_input_available() {
        let callback = Rc::new(core::cell::RefCell::new(None));
        let captured = callback.clone();
        let signals = Rc::new(Cell::new(0));
        let counted = signals.clone();
        let services = mock_services(|protocols, events, timers| {
            events.expect_create_wait_event().returning_st(move |tpl, notify| {
                assert_eq!(tpl, Tpl::Notify);
                *captured.borrow_mut() = Some(notify);
                Ok(test_event(0x42))
            });
            events.expect_signal_event().returning_st(move |event| {
                assert_eq!(event, test_event(0x42));
                counted.set(counted.get() + 1);
                Ok(())
            });
            protocols.expect_install_interface().returning(|handle, _, _| Ok(handle.unwrap()));
            protocols.expect_uninstall_interface().returning(|_, _, _| Ok(()));
            timers.expect_create_timer_event_no_notify().never();
        });
        let handler = TestPointer::new(services.clone());
        let installed = AbsolutePointerFfi::install(
            &services,
            handler.controller_ref(),
            &handler,
            handler.initialize_mode().unwrap(),
        )
        .unwrap();
        let mut notify = callback.borrow_mut().take().unwrap();
        notify(test_event(0x42));
        assert_eq!(signals.get(), 0);
        handler.state.checked_lock().expect("test state lock must be available").cursor_state.state_changed = true;
        notify(test_event(0x42));
        assert_eq!(signals.get(), 1);
        handler.state.checked_lock().expect("test state lock must be available").cursor_state.state_changed = false;
        notify(test_event(0x42));
        assert_eq!(signals.get(), 1);
        drop(notify);
        AbsolutePointerFfi::uninstall(&services, installed).unwrap();
    }

    /// Installs an `AbsolutePointerFfi` context through `install_protocol_owned` for uninstall unit tests.
    fn installed_context(services: &HidServices, handler: &TestPointer) -> InstalledProtocol<AbsolutePointerFfi> {
        services
            .protocols
            .install_protocol_owned(
                Some(test_handle(0x2)),
                Box::new(AbsolutePointerFfi {
                    absolute_pointer: protocols::absolute_pointer::Protocol {
                        reset: AbsolutePointerFfi::absolute_pointer_reset,
                        get_state: AbsolutePointerFfi::absolute_pointer_get_state,
                        mode: Box::into_raw(Box::new(protocols::absolute_pointer::Mode::default())),
                        wait_for_input: test_event(0x42).as_raw(),
                    },
                    services: services.clone(),
                    controller_ref: handler.controller_ref(),
                }),
            )
            .unwrap()
    }

    #[test]
    fn install_succeeds_with_wait_event() {
        let services = mock_services(|protocols, events, timers| {
            events.expect_create_wait_event().returning(|tpl, _| {
                assert_eq!(tpl, Tpl::Notify);
                Ok(test_event(0x42))
            });
            timers.expect_set_timer().never();
            protocols.expect_install_interface().returning(|handle, guid, interface| {
                assert_eq!(handle, Some(test_handle(0x2)));
                assert_eq!(guid, protocols::absolute_pointer::PROTOCOL_GUID);
                // SAFETY: interface is the AbsolutePointerFfi context created by install.
                let ctx = unsafe { &*(interface.as_raw() as *const AbsolutePointerFfi) };
                assert_eq!(ctx.absolute_pointer.wait_for_input, test_event(0x42).as_raw());
                Ok(test_handle(0x2))
            });
            protocols.expect_uninstall_interface().returning(|_, _, _| Ok(()));
        });

        let handler = TestPointer::new(services.clone());
        let installed = AbsolutePointerFfi::install(
            &services,
            handler.controller_ref(),
            &handler,
            handler.initialize_mode().unwrap(),
        )
        .unwrap();

        AbsolutePointerFfi::uninstall(&services, installed).unwrap();
    }

    #[test]
    fn install_returns_error_on_create_event_failure() {
        let services = mock_services(|protocols, events, _| {
            events.expect_create_wait_event().returning(|_, _| Err(EventError::Internal));
            protocols.expect_install_interface().never();
        });

        let handler = TestPointer::new(services.clone());
        let result = AbsolutePointerFfi::install(
            &services,
            handler.controller_ref(),
            &handler,
            handler.initialize_mode().unwrap(),
        );
        assert_eq!(result.err(), Some(EfiError::Unsupported));
    }

    #[test]
    fn install_cleans_up_event_on_install_protocol_failure() {
        static CLOSED: AtomicUsize = AtomicUsize::new(0);
        let services = mock_services(|protocols, events, _| {
            protocols.expect_install_interface().returning(|_, _, _| Err(ProtocolError::AccessDenied));
            // close_event must be called to clean up the event on install failure.
            events.expect_close_event().returning(|_| {
                CLOSED.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        });

        let handler = TestPointer::new(services.clone());
        let result = AbsolutePointerFfi::install(
            &services,
            handler.controller_ref(),
            &handler,
            handler.initialize_mode().unwrap(),
        );
        assert_eq!(result.err(), Some(EfiError::AccessDenied));
        assert_eq!(CLOSED.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failed_install_retains_wait_event_cleanup_for_shutdown_retry() {
        let fail_close = Rc::new(Cell::new(true));
        let failure = fail_close.clone();
        let services = mock_services(|protocols, events, _| {
            protocols.expect_install_interface().returning(|_, _, _| Err(ProtocolError::AccessDenied));
            protocols.expect_uninstall_interface().never();
            events
                .expect_close_event()
                .returning_st(move |_| if failure.get() { Err(EventError::InvalidParameter) } else { Ok(()) });
        });
        let handler = TestPointer::new(services.clone());
        let result = AbsolutePointerFfi::install(
            &services,
            handler.controller_ref(),
            &handler,
            handler.initialize_mode().unwrap(),
        );
        assert_eq!(result.err(), Some(EfiError::AccessDenied));
        assert!(handler.state.checked_lock().expect("test state lock must be available").absolute_pointer.is_none());
        assert!(
            handler.state.checked_lock().expect("test state lock must be available").wait_for_input_event.is_some()
        );
        assert_eq!(handler.shutdown(test_handle(2)), Err(EfiError::InvalidParameter));
        assert!(
            handler.state.checked_lock().expect("test state lock must be available").wait_for_input_event.is_some()
        );
        fail_close.set(false);
        assert_eq!(handler.shutdown(test_handle(2)), Ok(()));
        assert!(
            handler.state.checked_lock().expect("test state lock must be available").wait_for_input_event.is_none()
        );
    }

    #[test]
    fn uninstall_succeeds() {
        let services = mock_services(|protocols, events, _| {
            protocols.expect_install_interface().returning(|handle, _, _| Ok(handle.unwrap()));
            protocols.expect_uninstall_interface().returning(|handle, guid, _| {
                assert_eq!(handle, test_handle(0x2));
                assert_eq!(guid, protocols::absolute_pointer::PROTOCOL_GUID);
                Ok(())
            });
            events.expect_close_event().never();
        });

        let handler = TestPointer::new(services.clone());
        let installed = installed_context(&services, &handler);

        assert!(AbsolutePointerFfi::uninstall(&services, installed).is_ok());
    }

    #[test]
    fn uninstall_failure_keeps_context() {
        let fail = Rc::new(Cell::new(true));
        let failure = fail.clone();
        let services = mock_services(|protocols, _, _| {
            protocols.expect_install_interface().returning(|handle, _, _| Ok(handle.unwrap()));
            protocols
                .expect_uninstall_interface()
                .returning_st(move |_, _, _| if failure.get() { Err(ProtocolError::AccessDenied) } else { Ok(()) });
        });

        let handler = TestPointer::new(services.clone());
        let installed = installed_context(&services, &handler);

        let (error, installed) = AbsolutePointerFfi::uninstall(&services, installed).unwrap_err();
        assert_eq!(error, EfiError::AccessDenied);
        assert_eq!(installed.interface().controller_ref.controller(), handler.controller_ref().controller());

        fail.set(false);
        assert!(AbsolutePointerFfi::uninstall(&services, installed).is_ok());
    }

    #[test]
    fn uninstall_returns_error_on_close_event_failure() {
        let services = mock_services(|protocols, events, _| {
            protocols.expect_install_interface().returning(|handle, _, _| Ok(handle.unwrap()));
            protocols.expect_uninstall_interface().times(1).returning(|_, _, _| Ok(()));
            events.expect_close_event().returning(|_| Err(EfiError::InvalidParameter.into()));
        });

        let handler = TestPointer::new(services.clone());
        let installed = installed_context(&services, &handler);
        {
            let mut state = handler.state.checked_lock().expect("test state lock must be available");
            state.absolute_pointer = Some(installed);
            state.wait_for_input_event = Some(test_event(0x42));
        }

        let result = handler.uninstall_protocol_interface(test_handle(0x2));
        assert_eq!(result, Err(EfiError::InvalidParameter));
        assert!(handler.state.checked_lock().expect("test state lock must be available").absolute_pointer.is_none());
        assert!(
            handler.state.checked_lock().expect("test state lock must be available").wait_for_input_event.is_some()
        );
    }
}
