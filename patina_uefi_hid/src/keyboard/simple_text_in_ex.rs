//! Simple Text In Ex Protocol FFI Support.
//!
//! This module manages the Simple Text In Ex FFI.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!

use alloc::boxed::Box;
use core::ffi::c_void;

use patina::{
    BinaryGuid,
    component::service::uefi_services::{
        driver_model::controller_driver::ControllerStateRef,
        event::{Event, Tpl as ServiceTpl},
        protocol::InstalledProtocol,
    },
    error::EfiError,
    protocol::ProtocolInterface,
    standard::efi::{self, protocols},
};

use super::{KeyboardHidHandler, with_keyboard};
use crate::HidServices;

/// FFI context for SimpleTextInputEx protocol.
///
/// Entry points resolve the ControllerDriver-owned handler through the controller reference. Its mutable state
/// is protected by a TPL_NOTIFY mutex.
///
/// The simple_text_in_ex protocol element must be the first element in the structure so that the full structure can be
/// recovered by simple casting.
#[repr(C)]
pub(crate) struct SimpleTextInExFfi {
    simple_text_in_ex: protocols::simple_text_input_ex::Protocol,
    pub(crate) services: HidServices,
    pub(crate) controller_ref: ControllerStateRef<crate::hid::HidDriver>,
}

// SAFETY: `simple_text_in_ex` is the first field of `#[repr(C)] SimpleTextInExFfi`, so a pointer to
// `SimpleTextInExFfi` is a valid pointer to `protocols::simple_text_input_ex::Protocol`.
unsafe impl ProtocolInterface for SimpleTextInExFfi {
    const PROTOCOL_GUID: BinaryGuid = BinaryGuid(protocols::simple_text_input_ex::PROTOCOL_GUID);
}

impl SimpleTextInExFfi {
    /// Installs the simple text in ex protocol. Returns the owned installation token, which must be passed to
    /// [`Self::uninstall`]. Events are recorded in the handler's state for independent cleanup.
    ///
    /// The handler is borrowed only during installation; the context and callbacks retain the supplied controller reference.
    pub(crate) fn install(
        services: &HidServices,
        controller_ref: ControllerStateRef<crate::hid::HidDriver>,
        handler: &KeyboardHidHandler,
    ) -> Result<InstalledProtocol<Self>, EfiError> {
        let callback_services = services.clone();
        let wait_for_key_event = services.events.on_wait_event(ServiceTpl::Notify, move |event| {
            Self::signal_if_key_available(&callback_services, controller_ref, event);
        })?;
        match handler.state.checked_lock() {
            Ok(mut state) => state.wait_for_key_ex_event = Some(wait_for_key_event),
            Err(error) => {
                if let Err(cleanup_error) = services.events.close_event(wait_for_key_event) {
                    log::error!("Failed to roll back wait_for_key_ex after state lock failure: {cleanup_error:?}");
                }
                return Err(EfiError::from(error));
            }
        }

        // Key notifies dispatch at TPL_CALLBACK per UEFI spec 2.11 section 12.2.5.
        let key_notify_event =
            match services.events.on_event(ServiceTpl::Callback, move || Self::process_key_notifies(controller_ref)) {
                Ok(event) => event,
                Err(error) => {
                    if let Err(status) = handler.uninstall_simple_text_in_ex_events() {
                        log::error!("Failed to clean up simple_text_in_ex events after install failure: {status:x?}");
                    }
                    return Err(EfiError::from(error));
                }
            };
        match handler.state.checked_lock() {
            Ok(mut state) => state.key_notify_event = Some(key_notify_event),
            Err(error) => {
                if let Err(cleanup_error) = services.events.close_event(key_notify_event) {
                    log::error!("Failed to roll back key_notify_event after state lock failure: {cleanup_error:?}");
                }
                if let Err(status) = handler.uninstall_simple_text_in_ex_events() {
                    log::error!("Failed to roll back simple_text_in_ex events after state lock failure: {status:?}");
                }
                return Err(EfiError::from(error));
            }
        }

        let context = Box::new(SimpleTextInExFfi {
            simple_text_in_ex: protocols::simple_text_input_ex::Protocol {
                reset: Self::simple_text_in_ex_reset,
                read_key_stroke_ex: Self::simple_text_in_ex_read_key_stroke,
                wait_for_key_ex: wait_for_key_event.as_raw(),
                set_state: Self::simple_text_in_ex_set_state,
                register_key_notify: Self::simple_text_in_ex_register_key_notify,
                unregister_key_notify: Self::simple_text_in_ex_unregister_key_notify,
            },
            services: services.clone(),
            controller_ref,
        });

        match services.protocols.install_protocol_owned(Some(controller_ref.controller()), context) {
            Ok(installed) => Ok(installed),
            Err(error) => {
                if let Err(status) = handler.uninstall_simple_text_in_ex_events() {
                    log::error!("Failed to clean up simple_text_in_ex events after install failure: {status:x?}");
                }
                Err(EfiError::from(error))
            }
        }
    }

    /// Uninstalls the simple text in ex protocol and frees its context. The handler closes its events separately.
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
                log::error!("Failed to uninstall simple_text_in_ex interface: {:?}", error);
                // The protocol is still installed, so the token stays allocated for retry.
                Err((EfiError::from(error), installed))
            }
        }
    }

    // Resets the keyboard state — part of the simple_text_in_ex protocol interface.
    extern "efiapi" fn simple_text_in_ex_reset(
        this: *mut protocols::simple_text_input_ex::Protocol,
        extended_verification: efi::Boolean,
    ) -> efi::Status {
        // SAFETY: casting `this` (first field of #[repr(C)] struct) to recover full context; null handled below.
        let context = unsafe { (this as *const Self).as_ref() };
        let Some(context) = context else { return efi::Status::INVALID_PARAMETER };
        with_keyboard(context.controller_ref, |keyboard_handler| {
            if let Err(status) = keyboard_handler.reset(extended_verification.into()) {
                return status.into();
            }
            log::trace!("simple_text_in_ex_reset: extended_verification={:?}", bool::from(extended_verification));
            efi::Status::SUCCESS
        })
        .unwrap_or_else(efi::Status::from)
    }

    // Reads a key stroke — part of the simple_text_in_ex protocol interface.
    extern "efiapi" fn simple_text_in_ex_read_key_stroke(
        this: *mut protocols::simple_text_input_ex::Protocol,
        key_data: *mut protocols::simple_text_input_ex::KeyData,
    ) -> efi::Status {
        if this.is_null() || key_data.is_null() {
            return efi::Status::INVALID_PARAMETER;
        }
        // SAFETY: casting `this` (first field of #[repr(C)] struct) to recover full context; null handled below.
        let Some(context) = (unsafe { (this as *const Self).as_ref() }) else {
            return efi::Status::INVALID_PARAMETER;
        };
        with_keyboard(context.controller_ref, |keyboard_handler| {
            let mut state = match keyboard_handler.state.checked_lock() {
                Ok(state) => state,
                Err(error) => return EfiError::from(error).into(),
            };
            let kq = &mut state.key_queue;
            if let Some(key) = kq.pop_key() {
                log::trace!(
                    "simple_text_in_ex_read_key_stroke: unicode=0x{:04X} scan=0x{:04X}",
                    key.key.unicode_char,
                    key.key.scan_code,
                );
                // SAFETY: writing through output pointer; null-checked at top of function.
                unsafe { key_data.write_unaligned(key) }
                efi::Status::SUCCESS
            } else {
                let key =
                    protocols::simple_text_input_ex::KeyData { key_state: kq.init_key_state(), ..Default::default() };
                // SAFETY: writing through output pointer; null-checked at top of function.
                unsafe { key_data.write_unaligned(key) };
                efi::Status::NOT_READY
            }
        })
        .unwrap_or_else(efi::Status::from)
    }

    // Sets the keyboard toggle state — part of the simple_text_in_ex protocol interface.
    extern "efiapi" fn simple_text_in_ex_set_state(
        this: *mut protocols::simple_text_input_ex::Protocol,
        key_toggle_state: *mut protocols::simple_text_input_ex::KeyToggleState,
    ) -> efi::Status {
        if this.is_null() || key_toggle_state.is_null() {
            return efi::Status::INVALID_PARAMETER;
        }
        // SAFETY: casting `this` (first field of #[repr(C)] struct) to recover full context; null handled below.
        let Some(context) = (unsafe { (this as *const Self).as_ref() }) else {
            return efi::Status::INVALID_PARAMETER;
        };
        context
            .controller_ref
            .with_shared_protocol(|state, hid_io| {
                let Some(keyboard_handler) = state.receiver::<KeyboardHidHandler>() else {
                    return efi::Status::DEVICE_ERROR;
                };
                // SAFETY: reading through pointer; null-checked at top of function.
                if let Err(status) = keyboard_handler.set_key_toggle_state(unsafe { key_toggle_state.read() }, hid_io) {
                    return status.into();
                }
                log::trace!("simple_text_in_ex_set_state: toggle state set");
                efi::Status::SUCCESS
            })
            .unwrap_or_else(|error| EfiError::from(error).into())
    }

    // Registers a key notification callback — part of the simple_text_in_ex protocol interface.
    extern "efiapi" fn simple_text_in_ex_register_key_notify(
        this: *mut protocols::simple_text_input_ex::Protocol,
        key_data_ptr: *mut protocols::simple_text_input_ex::KeyData,
        key_notification_function: protocols::simple_text_input_ex::KeyNotifyFunction,
        notify_handle: *mut *mut c_void,
    ) -> efi::Status {
        if this.is_null()
            || key_data_ptr.is_null()
            || notify_handle.is_null()
            || key_notification_function as usize == 0
        {
            return efi::Status::INVALID_PARAMETER;
        }

        // SAFETY: casting `this` (first field of #[repr(C)] struct) to recover full context; null handled below.
        let Some(context) = (unsafe { (this as *const Self).as_ref() }) else {
            return efi::Status::INVALID_PARAMETER;
        };
        with_keyboard(context.controller_ref, |keyboard_handler| {
            // SAFETY: reading through pointer; null-checked at top of function.
            let key_data = unsafe { key_data_ptr.read() };
            let handle = match keyboard_handler.insert_key_notify_callback(key_data, key_notification_function) {
                Ok(handle) => handle,
                Err(status) => return status.into(),
            };
            log::trace!("simple_text_in_ex_register_key_notify: handle=0x{:X}", handle);
            // SAFETY: writing through output pointer; null-checked at top of function.
            unsafe { notify_handle.write(handle as *mut c_void) };
            efi::Status::SUCCESS
        })
        .unwrap_or_else(efi::Status::from)
    }

    // Unregisters a key notification callback — part of the simple_text_in_ex protocol interface.
    extern "efiapi" fn simple_text_in_ex_unregister_key_notify(
        this: *mut protocols::simple_text_input_ex::Protocol,
        notification_handle: *mut c_void,
    ) -> efi::Status {
        if this.is_null() {
            return efi::Status::INVALID_PARAMETER;
        }
        // SAFETY: casting `this` (first field of #[repr(C)] struct) to recover full context; null handled below.
        let Some(context) = (unsafe { (this as *const Self).as_ref() }) else {
            return efi::Status::INVALID_PARAMETER;
        };
        with_keyboard(context.controller_ref, |keyboard_handler| {
            match keyboard_handler.remove_key_notify_callback(notification_handle as usize) {
                Ok(()) => {
                    log::trace!("simple_text_in_ex_unregister_key_notify: handle=0x{:X}", notification_handle as usize);
                    efi::Status::SUCCESS
                }
                Err(status) => status.into(),
            }
        })
        .unwrap_or_else(efi::Status::from)
    }

    /// Signals `event` if a (non-partial) key is available, discarding any leading partial keys.
    ///
    /// This is the notify logic for the wait_for_key_ex event.
    fn signal_if_key_available(
        services: &HidServices,
        controller: ControllerStateRef<crate::hid::HidDriver>,
        event: Event,
    ) {
        let _ = with_keyboard(controller, |keyboard_handler| {
            let mut state = match keyboard_handler.state.checked_lock() {
                Ok(state) => state,
                Err(error) => {
                    log::error!("Cannot check wait_for_key_ex: {error}");
                    return;
                }
            };
            let kq = &mut state.key_queue;
            while let Some(key_data) = kq.peek_key() {
                if key_data.key.unicode_char == 0 && key_data.key.scan_code == 0 {
                    let _ = kq.pop_key();
                    continue;
                } else {
                    drop(state);
                    if let Err(error) = services.events.signal_event(event) {
                        log::error!("Failed to signal wait_for_key_ex: {:?}", error);
                    }
                    break;
                }
            }
        });
    }

    /// Dispatches registered key notification callbacks.
    fn process_key_notifies(controller: ControllerStateRef<crate::hid::HidDriver>) {
        let _ = with_keyboard(controller, |keyboard_handler| {
            loop {
                let (pending_key, pending_callbacks) = match keyboard_handler.pending_callbacks() {
                    Ok(pending) => pending,
                    Err(status) => {
                        log::error!("Cannot dispatch key notifications: {status:?}");
                        return;
                    }
                };
                if let Some(mut pending_key) = pending_key {
                    let key_ptr = &mut pending_key as *mut protocols::simple_text_input_ex::KeyData;
                    for callback in pending_callbacks {
                        // SAFETY: key_ptr points to a valid KeyData value for the duration of the callback.
                        let _ = unsafe { callback(key_ptr) };
                    }
                } else {
                    break;
                }
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod test {
    use alloc::rc::Rc;
    use core::{
        cell::Cell,
        ptr::{self, NonNull},
    };

    use alloc::boxed::Box;
    use patina::standard::efi::{self, protocols};

    use core::sync::atomic::{AtomicUsize, Ordering};

    use patina::component::service::uefi_services::{event::EventError, protocol::ProtocolError};

    use super::*;
    use crate::keyboard::test::TestKeyboard;
    use crate::test_stubs::{mock_services, test_event, test_handle};

    fn mock_boot_services() -> HidServices {
        mock_services(|_, _, _| {})
    }

    fn test_context(boot_services: HidServices, handler: &TestKeyboard) -> SimpleTextInExFfi {
        SimpleTextInExFfi {
            simple_text_in_ex: protocols::simple_text_input_ex::Protocol {
                reset: SimpleTextInExFfi::simple_text_in_ex_reset,
                read_key_stroke_ex: SimpleTextInExFfi::simple_text_in_ex_read_key_stroke,
                wait_for_key_ex: ptr::null_mut(),
                set_state: SimpleTextInExFfi::simple_text_in_ex_set_state,
                register_key_notify: SimpleTextInExFfi::simple_text_in_ex_register_key_notify,
                unregister_key_notify: SimpleTextInExFfi::simple_text_in_ex_unregister_key_notify,
            },
            services: boot_services,
            controller_ref: handler.controller_ref(),
        }
    }

    fn installed_context(services: &HidServices, handler: &TestKeyboard) -> InstalledProtocol<SimpleTextInExFfi> {
        let mut ctx = test_context(services.clone(), handler);
        ctx.simple_text_in_ex.wait_for_key_ex = test_event(0x42).as_raw();
        services.protocols.install_protocol_owned(Some(test_handle(0x2)), Box::new(ctx)).unwrap()
    }

    pub(crate) fn set_toggle_state(handler: &TestKeyboard, mut toggle_state: u8) -> efi::Status {
        let mut ctx = test_context(handler.services.clone(), handler);
        SimpleTextInExFfi::simple_text_in_ex_set_state(&mut ctx.simple_text_in_ex, &mut toggle_state)
    }

    // Deliberately violate the locking invariant; checked_lock asserts this failure in debug builds.
    #[cfg(not(debug_assertions))]
    #[test]
    fn protocol_lock_failures_return_access_denied_without_writing_output() {
        let services = mock_boot_services();
        let handler = TestKeyboard::new(services.clone());
        let mut context = test_context(services, &handler);
        let mut key = protocols::simple_text_input_ex::KeyData::default();
        key.key.scan_code = 0x1234;
        let guard = handler.state.checked_lock().unwrap();
        assert_eq!(
            SimpleTextInExFfi::simple_text_in_ex_read_key_stroke(&mut context.simple_text_in_ex, &mut key),
            efi::Status::ACCESS_DENIED
        );
        assert_eq!(key.key.scan_code, 0x1234);
        assert_eq!(
            SimpleTextInExFfi::simple_text_in_ex_reset(&mut context.simple_text_in_ex, false.into()),
            efi::Status::ACCESS_DENIED
        );
        assert_eq!(set_toggle_state(&handler, 0), efi::Status::ACCESS_DENIED);
        drop(guard);
        assert_eq!(
            SimpleTextInExFfi::simple_text_in_ex_read_key_stroke(&mut context.simple_text_in_ex, &mut key),
            efi::Status::NOT_READY
        );
    }

    // --- install/uninstall ---

    #[test]
    fn installed_wait_callback_signals_only_when_key_available() {
        use hidparser::report_data_types::Usage;
        let callback = Rc::new(core::cell::RefCell::new(None));
        let captured = callback.clone();
        let signals = Rc::new(Cell::new(0));
        let counted = signals.clone();
        let services = mock_services(|protocols, events, timers| {
            events.expect_create_wait_event().returning_st(move |tpl, notify| {
                assert_eq!(tpl, ServiceTpl::Notify);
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
        let handler = TestKeyboard::new(services.clone());
        handler.set_layout(Some(crate::keyboard::layout::get_default_keyboard_layout()));
        let installed = SimpleTextInExFfi::install(&services, handler.controller_ref(), &handler).unwrap();
        handler.state.checked_lock().expect("test state lock must be available").simple_text_in_ex = Some(installed);
        let mut notify = callback.borrow_mut().take().unwrap();
        notify(test_event(0x42));
        assert_eq!(signals.get(), 0);
        handler
            .state
            .checked_lock()
            .expect("test state lock must be available")
            .key_queue
            .keystroke(Usage::from(0x00070028u32), super::super::key_queue::KeyAction::KeyDown);
        notify(test_event(0x42));
        assert_eq!(signals.get(), 1);
        handler.pop_key().unwrap();
        notify(test_event(0x42));
        assert_eq!(signals.get(), 1);
        drop(notify);
        handler.uninstall_protocol_interfaces(test_handle(0x2)).unwrap();
    }

    #[test]
    fn install_succeeds() {
        let services = mock_services(|protocols, events, timers| {
            events.expect_create_wait_event().returning(|tpl, _| {
                assert_eq!(tpl, ServiceTpl::Notify);
                Ok(test_event(0x42))
            });
            timers.expect_set_timer().never();
            events.expect_create_event().returning(|tpl, _| {
                assert_eq!(tpl, ServiceTpl::Callback);
                Ok(test_event(0x99))
            });
            protocols.expect_install_interface().returning(|handle, guid, interface| {
                assert_eq!(handle, Some(test_handle(0x2)));
                assert_eq!(guid, protocols::simple_text_input_ex::PROTOCOL_GUID);
                // SAFETY: interface is the SimpleTextInExFfi context created by install.
                let ctx = unsafe { &*(interface.as_raw() as *const SimpleTextInExFfi) };
                assert_eq!(ctx.simple_text_in_ex.wait_for_key_ex, test_event(0x42).as_raw());
                Ok(test_handle(0x2))
            });
            protocols.expect_uninstall_interface().returning(|_, _, _| Ok(()));
        });

        let handler = TestKeyboard::new(services.clone());
        let installed = SimpleTextInExFfi::install(&services, handler.controller_ref(), &handler).unwrap();
        assert_eq!(
            handler.state.checked_lock().expect("test state lock must be available").wait_for_key_ex_event,
            Some(test_event(0x42))
        );
        assert_eq!(
            handler.state.checked_lock().expect("test state lock must be available").key_notify_event,
            Some(test_event(0x99))
        );

        SimpleTextInExFfi::uninstall(&services, installed).unwrap();
    }

    #[test]
    fn install_returns_error_on_wait_event_failure() {
        let services = mock_services(|protocols, events, _| {
            events.expect_create_wait_event().returning(|_, _| Err(EventError::Internal));
            events.expect_create_event().never();
            protocols.expect_install_interface().never();
        });

        let handler = TestKeyboard::new(services.clone());
        let result = SimpleTextInExFfi::install(&services, handler.controller_ref(), &handler);
        assert_eq!(result.err(), Some(EfiError::Unsupported));
    }

    #[test]
    fn install_cleans_up_wait_event_on_key_notify_event_failure() {
        static CLOSED: AtomicUsize = AtomicUsize::new(0);
        let services = mock_services(|protocols, events, _| {
            events.expect_create_event().returning(|_, _| Err(EventError::Internal));
            events.expect_close_event().returning(|_| {
                CLOSED.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
            protocols.expect_install_interface().never();
        });

        let handler = TestKeyboard::new(services.clone());
        let result = SimpleTextInExFfi::install(&services, handler.controller_ref(), &handler);
        assert_eq!(result.err(), Some(EfiError::Unsupported));
        assert_eq!(CLOSED.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn key_notify_creation_failure_retains_wait_event_for_retry() {
        let services = mock_services(|protocols, events, _| {
            events.expect_create_wait_event().returning(|_, _| Ok(test_event(0x42)));
            events.expect_create_event().returning(|_, _| Err(EventError::Internal));
            events
                .expect_close_event()
                .times(1)
                .withf(|event| *event == test_event(0x42))
                .returning(|_| Err(EventError::InvalidParameter));
            events.expect_close_event().times(1).withf(|event| *event == test_event(0x42)).returning(|_| Ok(()));
            protocols.expect_install_interface().never();
            protocols.expect_uninstall_interface().never();
        });
        let handler = TestKeyboard::new(services.clone());
        assert_eq!(
            SimpleTextInExFfi::install(&services, handler.controller_ref(), &handler).err(),
            Some(EfiError::Unsupported)
        );
        assert!(handler.state.checked_lock().expect("test state lock must be available").simple_text_in_ex.is_none());
        assert_eq!(
            handler.state.checked_lock().expect("test state lock must be available").wait_for_key_ex_event,
            Some(test_event(0x42))
        );
        assert!(handler.state.checked_lock().expect("test state lock must be available").key_notify_event.is_none());
        assert!(handler.teardown(test_handle(2)));
        assert!(
            handler.state.checked_lock().expect("test state lock must be available").wait_for_key_ex_event.is_none()
        );
    }

    #[test]
    fn install_cleans_up_events_on_install_protocol_failure() {
        static CLOSED: AtomicUsize = AtomicUsize::new(0);
        let services = mock_services(|protocols, events, _| {
            protocols.expect_install_interface().returning(|_, _, _| Err(ProtocolError::AccessDenied));
            events.expect_close_event().returning(|_| {
                CLOSED.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        });

        let handler = TestKeyboard::new(services.clone());
        let result = SimpleTextInExFfi::install(&services, handler.controller_ref(), &handler);
        assert_eq!(result.err(), Some(EfiError::AccessDenied));
        // Both wait_for_key_ex and key_notify events are closed.
        assert_eq!(CLOSED.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn failed_install_retains_only_pending_events_for_cleanup() {
        let services = mock_services(|protocols, events, _| {
            protocols.expect_install_interface().returning(|_, _, _| Err(ProtocolError::AccessDenied));
            protocols.expect_uninstall_interface().never();
            events.expect_create_wait_event().returning(|_, _| Ok(test_event(0x42)));
            events.expect_create_event().returning(|_, _| Ok(test_event(0x99)));
            events.expect_close_event().times(1).withf(|event| *event == test_event(0x42)).returning(|_| Ok(()));
            events
                .expect_close_event()
                .times(1)
                .withf(|event| *event == test_event(0x99))
                .returning(|_| Err(EventError::InvalidParameter));
            events.expect_close_event().times(1).withf(|event| *event == test_event(0x99)).returning(|_| Ok(()));
        });
        let handler = TestKeyboard::new(services.clone());
        assert!(matches!(
            SimpleTextInExFfi::install(&services, handler.controller_ref(), &handler),
            Err(EfiError::AccessDenied)
        ));
        assert!(handler.state.checked_lock().expect("test state lock must be available").simple_text_in_ex.is_none());
        assert!(
            handler.state.checked_lock().expect("test state lock must be available").wait_for_key_ex_event.is_none()
        );
        assert_eq!(
            handler.state.checked_lock().expect("test state lock must be available").key_notify_event,
            Some(test_event(0x99))
        );
        assert!(handler.teardown(test_handle(2)));
        assert!(handler.state.checked_lock().expect("test state lock must be available").key_notify_event.is_none());
    }

    #[test]
    fn uninstall_succeeds() {
        let services = mock_services(|protocols, events, _| {
            protocols.expect_install_interface().returning(|handle, _, _| Ok(handle.unwrap()));
            protocols.expect_uninstall_interface().returning(|handle, guid, _| {
                assert_eq!(handle, test_handle(0x2));
                assert_eq!(guid, protocols::simple_text_input_ex::PROTOCOL_GUID);
                Ok(())
            });
            events.expect_close_event().never();
        });

        let handler = TestKeyboard::new(services.clone());
        let installed = installed_context(&services, &handler);
        assert!(SimpleTextInExFfi::uninstall(&services, installed).is_ok());
    }

    #[test]
    fn uninstall_failure_preserves_protocol_and_events() {
        let fail_uninstall = Rc::new(Cell::new(true));
        let failure = fail_uninstall.clone();
        let closes = Rc::new(Cell::new(0));
        let counted = closes.clone();
        let services = mock_services(|protocols, events, _| {
            protocols.expect_install_interface().returning(|handle, _, _| Ok(handle.unwrap()));
            protocols
                .expect_uninstall_interface()
                .returning_st(move |_, _, _| if failure.get() { Err(ProtocolError::AccessDenied) } else { Ok(()) });
            events.expect_close_event().returning_st(move |_| {
                counted.set(counted.get() + 1);
                Ok(())
            });
        });

        let handler = TestKeyboard::new(services.clone());
        let installed = installed_context(&services, &handler);
        {
            let mut state = handler.state.checked_lock().expect("test state lock must be available");
            state.simple_text_in_ex = Some(installed);
            state.wait_for_key_ex_event = Some(test_event(0x42));
            state.key_notify_event = Some(test_event(0x99));
        }

        let result = handler.uninstall_protocol_interfaces(test_handle(2));
        assert_eq!(result, Err(EfiError::AccessDenied));
        assert!(handler.state.checked_lock().expect("test state lock must be available").simple_text_in_ex.is_some());
        assert_eq!(
            handler.state.checked_lock().expect("test state lock must be available").wait_for_key_ex_event,
            Some(test_event(0x42))
        );
        assert_eq!(
            handler.state.checked_lock().expect("test state lock must be available").key_notify_event,
            Some(test_event(0x99))
        );
        assert_eq!(closes.get(), 0);

        fail_uninstall.set(false);
        assert_eq!(handler.uninstall_protocol_interfaces(test_handle(2)), Ok(()));
        assert!(handler.state.checked_lock().expect("test state lock must be available").simple_text_in_ex.is_none());
        assert!(
            handler.state.checked_lock().expect("test state lock must be available").wait_for_key_ex_event.is_none()
        );
        assert!(handler.state.checked_lock().expect("test state lock must be available").key_notify_event.is_none());
        assert_eq!(closes.get(), 2);
    }

    #[test]
    fn uninstall_retry_skips_an_already_closed_wait_event() {
        let services = mock_services(|protocols, events, _| {
            protocols.expect_install_interface().returning(|handle, _, _| Ok(handle.unwrap()));
            protocols.expect_uninstall_interface().times(1).returning(|_, _, _| Ok(()));
            events.expect_close_event().times(1).withf(|event| *event == test_event(0x42)).returning(|_| Ok(()));
            events
                .expect_close_event()
                .times(1)
                .withf(|event| *event == test_event(0x99))
                .returning(|_| Err(EventError::InvalidParameter));
            events.expect_close_event().times(1).withf(|event| *event == test_event(0x99)).returning(|_| Ok(()));
        });
        let handler = TestKeyboard::new(services.clone());
        let installed = installed_context(&services, &handler);
        {
            let mut state = handler.state.checked_lock().expect("test state lock must be available");
            state.simple_text_in_ex = Some(installed);
            state.wait_for_key_ex_event = Some(test_event(0x42));
            state.key_notify_event = Some(test_event(0x99));
        }
        assert_eq!(handler.uninstall_protocol_interfaces(test_handle(2)), Err(EfiError::InvalidParameter));
        assert!(handler.state.checked_lock().expect("test state lock must be available").simple_text_in_ex.is_none());
        assert!(
            handler.state.checked_lock().expect("test state lock must be available").wait_for_key_ex_event.is_none()
        );
        assert_eq!(
            handler.state.checked_lock().expect("test state lock must be available").key_notify_event,
            Some(test_event(0x99))
        );
        assert_eq!(handler.uninstall_protocol_interfaces(test_handle(2)), Ok(()));
        assert!(handler.state.checked_lock().expect("test state lock must be available").key_notify_event.is_none());
    }

    #[test]
    fn failed_wait_event_close_keeps_callback_live_without_protocol_context() {
        use hidparser::report_data_types::Usage;
        let callback = Rc::new(core::cell::RefCell::new(None));
        let captured = callback.clone();
        let root = Rc::new(Cell::new(None::<NonNull<KeyboardHidHandler>>));
        let observed = root.clone();
        let fail_close = Rc::new(Cell::new(true));
        let failure = fail_close.clone();
        let signals = Rc::new(Cell::new(0));
        let counted = signals.clone();
        let services = mock_services(|protocols, events, _| {
            events.expect_create_wait_event().returning_st(move |_, notify| {
                *captured.borrow_mut() = Some(notify);
                Ok(test_event(0x42))
            });
            events.expect_create_event().returning(|_, _| Ok(test_event(0x99)));
            events.expect_close_event().returning_st(move |event| {
                // SAFETY: ControllerDriver owns the fixture's handler throughout these event cleanup attempts.
                let handler = unsafe { observed.get().unwrap().as_ref() };
                let state = handler.state.try_lock().expect("event cleanup must not hold the state lock");
                assert!(state.simple_text_in_ex.is_none());
                if event == test_event(0x42) && failure.replace(false) {
                    Err(EventError::InvalidParameter)
                } else {
                    Ok(())
                }
            });
            events.expect_signal_event().returning_st(move |event| {
                assert_eq!(event, test_event(0x42));
                counted.set(counted.get() + 1);
                Ok(())
            });
            protocols.expect_install_interface().times(1).returning(|handle, _, _| Ok(handle.unwrap()));
            protocols.expect_uninstall_interface().times(1).returning(|_, _, _| Ok(()));
        });
        let handler = TestKeyboard::new(services.clone());
        root.set(Some(NonNull::from(&*handler)));
        handler.set_layout(Some(crate::keyboard::layout::get_default_keyboard_layout()));
        let installed = SimpleTextInExFfi::install(&services, handler.controller_ref(), &handler).unwrap();
        handler.state.checked_lock().expect("test state lock must be available").simple_text_in_ex = Some(installed);
        assert_eq!(handler.uninstall_protocol_interfaces(test_handle(2)), Err(EfiError::InvalidParameter));
        assert!(handler.state.checked_lock().expect("test state lock must be available").simple_text_in_ex.is_none());
        assert_eq!(
            handler.state.checked_lock().expect("test state lock must be available").wait_for_key_ex_event,
            Some(test_event(0x42))
        );
        assert!(handler.state.checked_lock().expect("test state lock must be available").key_notify_event.is_none());

        handler
            .state
            .checked_lock()
            .expect("test state lock must be available")
            .key_queue
            .keystroke(Usage::from(0x00070028u32), super::super::key_queue::KeyAction::KeyDown);
        let mut notify = callback.borrow_mut().take().unwrap();
        notify(test_event(0x42));
        assert_eq!(signals.get(), 1);
        drop(notify);

        assert_eq!(handler.uninstall_protocol_interfaces(test_handle(2)), Ok(()));
        assert!(
            handler.state.checked_lock().expect("test state lock must be available").wait_for_key_ex_event.is_none()
        );
    }

    // --- FFI callbacks ---

    #[test]
    fn reset_returns_invalid_parameter_on_null() {
        let status = SimpleTextInExFfi::simple_text_in_ex_reset(ptr::null_mut(), false.into());
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn reset_returns_device_error_when_keyboard_unavailable() {
        let boot_services = mock_boot_services();
        let handler = TestKeyboard::new(boot_services.clone());
        handler.begin_shutdown();
        let mut ctx = SimpleTextInExFfi {
            simple_text_in_ex: protocols::simple_text_input_ex::Protocol {
                reset: SimpleTextInExFfi::simple_text_in_ex_reset,
                read_key_stroke_ex: SimpleTextInExFfi::simple_text_in_ex_read_key_stroke,
                wait_for_key_ex: ptr::null_mut(),
                set_state: SimpleTextInExFfi::simple_text_in_ex_set_state,
                register_key_notify: SimpleTextInExFfi::simple_text_in_ex_register_key_notify,
                unregister_key_notify: SimpleTextInExFfi::simple_text_in_ex_unregister_key_notify,
            },
            services: boot_services,
            controller_ref: handler.controller_ref(),
        };
        let status = SimpleTextInExFfi::simple_text_in_ex_reset(&mut ctx.simple_text_in_ex as *mut _, false.into());
        assert_eq!(status, efi::Status::DEVICE_ERROR);
    }

    #[test]
    fn read_key_stroke_returns_not_ready_on_empty_queue() {
        let boot_services = mock_boot_services();
        let handler = TestKeyboard::new(boot_services.clone());
        let mut ctx = test_context(boot_services, &handler);
        let mut key_data = protocols::simple_text_input_ex::KeyData::default();
        let status =
            SimpleTextInExFfi::simple_text_in_ex_read_key_stroke(&mut ctx.simple_text_in_ex as *mut _, &mut key_data);
        assert_eq!(status, efi::Status::NOT_READY);
    }

    #[test]
    fn read_key_stroke_returns_invalid_parameter_on_null() {
        let status = SimpleTextInExFfi::simple_text_in_ex_read_key_stroke(ptr::null_mut(), ptr::null_mut());
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn set_state_returns_invalid_parameter_on_null() {
        let status = SimpleTextInExFfi::simple_text_in_ex_set_state(ptr::null_mut(), ptr::null_mut());
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn register_key_notify_returns_invalid_parameter_on_null_this() {
        // All parameters must be non-null. Testing with null `this` is sufficient
        // since the first check short-circuits.
        extern "efiapi" fn noop(_key: *mut protocols::simple_text_input_ex::KeyData) -> efi::Status {
            efi::Status::SUCCESS
        }
        let mut key_data = protocols::simple_text_input_ex::KeyData::default();
        let mut handle: *mut c_void = ptr::null_mut();
        let status =
            SimpleTextInExFfi::simple_text_in_ex_register_key_notify(ptr::null_mut(), &mut key_data, noop, &mut handle);
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn unregister_key_notify_returns_invalid_parameter_on_null() {
        let status = SimpleTextInExFfi::simple_text_in_ex_unregister_key_notify(ptr::null_mut(), ptr::null_mut());
        assert_eq!(status, efi::Status::INVALID_PARAMETER);
    }

    #[test]
    fn reset_succeeds_with_valid_handler() {
        let boot_services = mock_boot_services();
        let handler = TestKeyboard::new(boot_services.clone());
        let mut ctx = test_context(boot_services, &handler);
        let status = SimpleTextInExFfi::simple_text_in_ex_reset(&mut ctx.simple_text_in_ex as *mut _, false.into());
        assert_eq!(status, efi::Status::SUCCESS);
    }

    #[test]
    fn read_key_stroke_returns_success_when_key_available() {
        use hidparser::report_data_types::Usage;

        let boot_services = mock_boot_services();
        let handler = TestKeyboard::new(boot_services.clone());
        handler.set_layout(Some(crate::keyboard::layout::get_default_keyboard_layout()));
        // Push an Enter keystroke (usage 0x00070028).
        handler
            .state
            .checked_lock()
            .expect("test state lock must be available")
            .key_queue
            .keystroke(Usage::from(0x00070028u32), super::super::key_queue::KeyAction::KeyDown);
        let mut ctx = test_context(boot_services, &handler);
        let mut key_data = protocols::simple_text_input_ex::KeyData::default();
        let status =
            SimpleTextInExFfi::simple_text_in_ex_read_key_stroke(&mut ctx.simple_text_in_ex as *mut _, &mut key_data);
        assert_eq!(status, efi::Status::SUCCESS);
        assert!(key_data.key.unicode_char != 0 || key_data.key.scan_code != 0);
    }

    #[test]
    fn read_key_stroke_returns_device_error_when_keyboard_unavailable() {
        let boot_services = mock_boot_services();
        let handler = TestKeyboard::new(boot_services.clone());
        handler.begin_shutdown();
        let mut ctx = SimpleTextInExFfi {
            simple_text_in_ex: protocols::simple_text_input_ex::Protocol {
                reset: SimpleTextInExFfi::simple_text_in_ex_reset,
                read_key_stroke_ex: SimpleTextInExFfi::simple_text_in_ex_read_key_stroke,
                wait_for_key_ex: ptr::null_mut(),
                set_state: SimpleTextInExFfi::simple_text_in_ex_set_state,
                register_key_notify: SimpleTextInExFfi::simple_text_in_ex_register_key_notify,
                unregister_key_notify: SimpleTextInExFfi::simple_text_in_ex_unregister_key_notify,
            },
            services: boot_services,
            controller_ref: handler.controller_ref(),
        };
        let mut key_data = protocols::simple_text_input_ex::KeyData::default();
        let status =
            SimpleTextInExFfi::simple_text_in_ex_read_key_stroke(&mut ctx.simple_text_in_ex as *mut _, &mut key_data);
        assert_eq!(status, efi::Status::DEVICE_ERROR);
    }

    #[test]
    fn set_state_succeeds_with_valid_handler() {
        let boot_services = mock_boot_services();
        let handler = TestKeyboard::new(boot_services.clone());
        let mut ctx = test_context(boot_services, &handler);
        let mut toggle_state: protocols::simple_text_input_ex::KeyToggleState =
            protocols::simple_text_input_ex::TOGGLE_STATE_VALID;
        let status =
            SimpleTextInExFfi::simple_text_in_ex_set_state(&mut ctx.simple_text_in_ex as *mut _, &mut toggle_state);
        assert_eq!(status, efi::Status::SUCCESS);
    }

    #[test]
    fn set_state_returns_device_error_when_keyboard_unavailable() {
        let boot_services = mock_boot_services();
        let handler = TestKeyboard::new(boot_services.clone());
        handler.begin_shutdown();
        let mut ctx = SimpleTextInExFfi {
            simple_text_in_ex: protocols::simple_text_input_ex::Protocol {
                reset: SimpleTextInExFfi::simple_text_in_ex_reset,
                read_key_stroke_ex: SimpleTextInExFfi::simple_text_in_ex_read_key_stroke,
                wait_for_key_ex: ptr::null_mut(),
                set_state: SimpleTextInExFfi::simple_text_in_ex_set_state,
                register_key_notify: SimpleTextInExFfi::simple_text_in_ex_register_key_notify,
                unregister_key_notify: SimpleTextInExFfi::simple_text_in_ex_unregister_key_notify,
            },
            services: boot_services,
            controller_ref: handler.controller_ref(),
        };
        let mut toggle_state: protocols::simple_text_input_ex::KeyToggleState =
            protocols::simple_text_input_ex::TOGGLE_STATE_VALID;
        let status =
            SimpleTextInExFfi::simple_text_in_ex_set_state(&mut ctx.simple_text_in_ex as *mut _, &mut toggle_state);
        assert_eq!(status, efi::Status::DEVICE_ERROR);
    }

    #[test]
    fn register_key_notify_succeeds() {
        extern "efiapi" fn noop(_key: *mut protocols::simple_text_input_ex::KeyData) -> efi::Status {
            efi::Status::SUCCESS
        }

        let boot_services = mock_boot_services();
        let handler = TestKeyboard::new(boot_services.clone());
        let mut ctx = test_context(boot_services, &handler);
        let mut key_data = protocols::simple_text_input_ex::KeyData::default();
        let mut handle: *mut c_void = ptr::null_mut();
        let status = SimpleTextInExFfi::simple_text_in_ex_register_key_notify(
            &mut ctx.simple_text_in_ex as *mut _,
            &mut key_data,
            noop,
            &mut handle,
        );
        assert_eq!(status, efi::Status::SUCCESS);
        assert!(!handle.is_null());
    }

    #[test]
    fn register_key_notify_returns_device_error_when_keyboard_unavailable() {
        extern "efiapi" fn noop(_key: *mut protocols::simple_text_input_ex::KeyData) -> efi::Status {
            efi::Status::SUCCESS
        }

        let boot_services = mock_boot_services();
        let handler = TestKeyboard::new(boot_services.clone());
        handler.begin_shutdown();
        let mut ctx = SimpleTextInExFfi {
            simple_text_in_ex: protocols::simple_text_input_ex::Protocol {
                reset: SimpleTextInExFfi::simple_text_in_ex_reset,
                read_key_stroke_ex: SimpleTextInExFfi::simple_text_in_ex_read_key_stroke,
                wait_for_key_ex: ptr::null_mut(),
                set_state: SimpleTextInExFfi::simple_text_in_ex_set_state,
                register_key_notify: SimpleTextInExFfi::simple_text_in_ex_register_key_notify,
                unregister_key_notify: SimpleTextInExFfi::simple_text_in_ex_unregister_key_notify,
            },
            services: boot_services,
            controller_ref: handler.controller_ref(),
        };
        let mut key_data = protocols::simple_text_input_ex::KeyData::default();
        let mut handle: *mut c_void = ptr::null_mut();
        let status = SimpleTextInExFfi::simple_text_in_ex_register_key_notify(
            &mut ctx.simple_text_in_ex as *mut _,
            &mut key_data,
            noop,
            &mut handle,
        );
        assert_eq!(status, efi::Status::DEVICE_ERROR);
    }

    #[test]
    fn unregister_key_notify_returns_device_error_when_keyboard_unavailable() {
        let boot_services = mock_boot_services();
        let handler = TestKeyboard::new(boot_services.clone());
        handler.begin_shutdown();
        let mut ctx = SimpleTextInExFfi {
            simple_text_in_ex: protocols::simple_text_input_ex::Protocol {
                reset: SimpleTextInExFfi::simple_text_in_ex_reset,
                read_key_stroke_ex: SimpleTextInExFfi::simple_text_in_ex_read_key_stroke,
                wait_for_key_ex: ptr::null_mut(),
                set_state: SimpleTextInExFfi::simple_text_in_ex_set_state,
                register_key_notify: SimpleTextInExFfi::simple_text_in_ex_register_key_notify,
                unregister_key_notify: SimpleTextInExFfi::simple_text_in_ex_unregister_key_notify,
            },
            services: boot_services,
            controller_ref: handler.controller_ref(),
        };
        let status = SimpleTextInExFfi::simple_text_in_ex_unregister_key_notify(
            &mut ctx.simple_text_in_ex as *mut _,
            core::ptr::dangling_mut::<c_void>(),
        );
        assert_eq!(status, efi::Status::DEVICE_ERROR);
    }

    #[test]
    fn unregister_key_notify_succeeds_after_register() {
        extern "efiapi" fn noop(_key: *mut protocols::simple_text_input_ex::KeyData) -> efi::Status {
            efi::Status::SUCCESS
        }

        let boot_services = mock_boot_services();
        let handler = TestKeyboard::new(boot_services.clone());
        let mut ctx = test_context(boot_services, &handler);
        let mut key_data = protocols::simple_text_input_ex::KeyData::default();
        let mut handle: *mut c_void = ptr::null_mut();
        let status = SimpleTextInExFfi::simple_text_in_ex_register_key_notify(
            &mut ctx.simple_text_in_ex as *mut _,
            &mut key_data,
            noop,
            &mut handle,
        );
        assert_eq!(status, efi::Status::SUCCESS);

        let status =
            SimpleTextInExFfi::simple_text_in_ex_unregister_key_notify(&mut ctx.simple_text_in_ex as *mut _, handle);
        assert_eq!(status, efi::Status::SUCCESS);
    }

    #[test]
    fn signal_if_key_available_signals_event_when_key_available() {
        use hidparser::report_data_types::Usage;

        static SIGNALS: AtomicUsize = AtomicUsize::new(0);
        let services = mock_services(|_, events, _| {
            events.expect_signal_event().returning(|event| {
                assert_eq!(event, test_event(0x1234));
                SIGNALS.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        });

        let handler = TestKeyboard::new(services.clone());
        handler.set_layout(Some(crate::keyboard::layout::get_default_keyboard_layout()));
        handler
            .state
            .checked_lock()
            .expect("test state lock must be available")
            .key_queue
            .keystroke(Usage::from(0x00070028u32), super::super::key_queue::KeyAction::KeyDown);
        let ctx = test_context(services, &handler);
        SimpleTextInExFfi::signal_if_key_available(&ctx.services, ctx.controller_ref, test_event(0x1234));
        assert_eq!(SIGNALS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn process_key_notifies_ignores_unavailable_keyboard() {
        let services = mock_boot_services();
        let handler = TestKeyboard::new(services);
        handler.begin_shutdown();
        SimpleTextInExFfi::process_key_notifies(handler.controller_ref());
    }
}
