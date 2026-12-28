# USB HID

[Changelog](https://github.com/OpenDevicePartnership/patina-components/blob/main/patina_usb_hid/CHANGELOG.md)

## Overview

This Patina component provides USB Human Interface Device support for UEFI by consuming the
`EFI_USB_IO_PROTOCOL` on USB HID device controllers and producing the
[HidIo](https://docs.rs/patina/latest/patina/vendor_protocols/hid_io/struct.HidIoProtocol.html) protocol for
each managed device.

The HidIo protocol is then consumed by downstream components (e.g. `patina_uefi_hid`) to provide keyboard, pointer, and
other HID input support.

## Architecture

The component installs a UEFI Driver Binding that manages USB HID device instances. The driver follows the standard
UEFI Driver Model:

1. **Supported** — checks if a controller has USB IO with HID interface class.
2. **Start** — reads USB descriptors, configures report protocol mode for boot devices, and installs the HidIo
   protocol on the controller handle.
3. **Stop** — shuts down async transfers, uninstalls the protocol, and frees resources.

Asynchronous input reports are delivered via USB interrupt-in transfers. A timer-based delayed recovery mechanism
handles USB transfer errors.

## Modules

| Module | Description |
| --- | --- |
| `control_transfers` | USB control transfer helpers for HID devices (set protocol, set/get report). |
| `descriptors` | USB descriptor reading for HID devices (HID descriptor, report descriptor). |
| `device` | Per-device state for USB HID devices. |
| `driver` | Driver binding implementation that manages USB HID device instances on controllers. |
| `hid_io_impl` | HidIoProtocol function pointer implementations — delegates to USB IO operations. |
| `interrupt_transfers` | Async interrupt transfer management and error recovery. |

## Dependencies

Key crate dependencies (see `Cargo.toml` for the full list):

- [`patina`](https://crates.io/crates/patina) — Patina component SDK (UEFI services: protocol, event, timer, and TPL services;
  driver binding), including UEFI type definitions through `patina::standard::efi`.

## Platform Integration

To include `patina_usb_hid` in a Patina binary, add the crate as a dependency and register the component
in the platform's `ComponentInfo` implementation.

1. Add `patina_usb_hid = "0.3.0"` as a dependency to the binary crate's `Cargo.toml`.

2. Register the component in the `components` function:

   ```rust
   use patina_dxe_core::{Add, Component, ComponentInfo};

   struct MyPlatform;

   impl ComponentInfo for MyPlatform {
       fn components(mut add: Add<Component>) {
           // ...other components...
           add.component(patina_usb_hid::UsbHidComponent);
       }
   }
   ```

The driver binding will automatically attach to any controller that exposes the USB IO protocol with a HID interface
class. A HidIo consumer (e.g. [`patina_uefi_hid`](https://docs.rs/patina_uefi_hid)) must be
present in the platform firmware for the produced HidIo protocol to be functional.

## Testing

Unit tests use `mockall` and `patina`'s mock UEFI services:

```sh
cargo test -p patina_usb_hid
```

## Migrating from `usb_hid`

The crate is now published as `patina_usb_hid` to follow Patina's crate naming convention. Version `0.1.0`
is retained under the new package name. Replace `usb_hid` with `patina_usb_hid` in dependency declarations
and Rust imports. The source directory is also renamed to `patina_usb_hid`; update path dependencies
accordingly. The component API and features are unchanged by the rename.

## Stabilization Plan

Before an initial `1.0.0` release:

- No interface or design changes are currently planned. Stabilization depends on validating compatibility with
  `patina_uefi_hid` once its report-handling changes are complete.

A release date has not been set.
