# UEFI HID

[Changelog](https://github.com/OpenDevicePartnership/patina-components/blob/main/patina_uefi_hid/CHANGELOG.md)

## Overview

This Patina component provides Human Interface Device (HID) support for UEFI. It consumes the
[HidIo](https://docs.rs/patina/latest/patina/vendor_protocols/hid_io/struct.HidIoProtocol.html) protocol and
produces standard UEFI input protocols for keyboard and pointer HID devices:

- **SimpleTextInput** (`EFI_SIMPLE_TEXT_INPUT_PROTOCOL`)
- **SimpleTextInputEx** (`EFI_SIMPLE_TEXT_INPUT_EX_PROTOCOL`)
- **AbsolutePointer** (`EFI_ABSOLUTE_POINTER_PROTOCOL`)

## Architecture

The component installs a UEFI Driver Binding that manages HID device instances. When the driver is
started on a controller that exposes the HidIo protocol, it:

1. Opens the HidIo protocol on the controller.
2. Parses the HID report descriptor to identify keyboard and pointer usages.
3. Creates the appropriate input protocol handlers (keyboard and/or pointer).
4. Installs the corresponding UEFI input protocols on the controller handle:
   - **SimpleTextInput** and **SimpleTextInputEx** for keyboard devices.
   - **AbsolutePointer** for pointer and touch devices.
5. Registers a report callback to receive asynchronous HID input reports.

### Report Processing

Incoming HID reports are buffered through a `ReportQueue` rather than being processed inline from the
HidIo producer's callback. This ensures all report processing occurs at a consistent `TPL_CALLBACK`
regardless of the producer's calling TPL:

1. **Report callback** (any TPL): pushes raw HID report bytes onto a queue and signals a `TPL_CALLBACK` event.
2. **Event handler** (`TPL_CALLBACK`): dequeues all pending reports and dispatches them to receivers.

## Modules

| Module | Description |
|---|---|
| `hid` | Driver binding implementation that manages HID instances on controllers. |
| `hid_io` | HidIo protocol FFI bindings, report queue, and receiver traits (`HidIo`, `HidReportReceiver`). |
| `keyboard` | Keyboard HID handler — translates HID key reports into UEFI keystrokes using HII keyboard layouts, and produces SimpleTextInput / SimpleTextInputEx protocol interfaces. |
| `pointer` | Pointer HID handler — translates HID pointer/touch reports into absolute pointer state and produces the AbsolutePointer protocol interface. |

## Features

| Feature | Default | Description |
|---|---|---|
| `ctrl-alt-del` | ✅ | Enables Ctrl+Alt+Delete to trigger a system reset via UEFI Runtime Services. |

## Dependencies

Key crate dependencies (see `Cargo.toml` for the full list):

- [`hidparser`](https://crates.io/crates/hidparser) — HID report descriptor parsing.
- [`patina`](https://crates.io/crates/patina) — Patina component SDK (UEFI services: protocol, event, timer, and TPL services;
  driver binding), including UEFI type definitions through `patina::standard::efi`.

## Platform Integration

To include `patina_uefi_hid` in a Patina binary, add the crate as a dependency and register the component
in the platform's `ComponentInfo` implementation.

1. Add `patina_uefi_hid = "0.4.0"` as a dependency to the binary crate's `Cargo.toml`.

2. Register the component in the `components` function:

   ```rust
   use patina_dxe_core::{Add, Component, ComponentInfo};

   struct MyPlatform;

   impl ComponentInfo for MyPlatform {
       fn components(mut add: Add<Component>) {
           // ...other components...
           add.component(patina_uefi_hid::UefiHidComponent);
       }
   }
   ```

The driver binding will automatically attach to any controller that exposes the HidIo protocol. A
HidIo producer (e.g. a USB HID driver) must be present in the platform firmware for this component
to be functional.

### Configuration

`UefiHidComponent` reads an optional `patina_uefi_hid::UefiHidConfig`. If the platform does not register
one, the defaults are used. `pointer_x_resolution` and `pointer_y_resolution` set the
AbsolutePointer `AbsoluteMaxX` and `AbsoluteMaxY` values independently (default `1024` each; must be
non-zero). The Z axis always uses `1024`.

`touchpad_mode` optionally selects the input mode requested from Precision Touchpads through the
Device Configuration collection's Input Mode feature: `TouchpadMode::Mouse` (Input Mode 0) or
`TouchpadMode::Ptp` (Input Mode 3). When `None` (the default), the driver leaves the device's mode
unchanged. Only Input Mode is changed: if its feature report also carries other fields (such as the
Surface and Button switches), the driver reads the current report first and leaves the mode unchanged
if that read fails. Mouse and Touchpad collection reports are handled in either mode, so input continues if a
device rejects or ignores the request. The mode is not restored when the driver stops.

Add `configs` to the same `ComponentInfo` implementation:

```rust
use patina_dxe_core::{Add, ComponentInfo, Config};

struct MyPlatform;

impl ComponentInfo for MyPlatform {
    fn configs(mut add: Add<Config>) {
        add.config(patina_uefi_hid::UefiHidConfig {
            pointer_x_resolution: 1920,
            pointer_y_resolution: 1080,
            touchpad_mode: Some(patina_uefi_hid::TouchpadMode::Ptp),
        });
    }
}
```

The `ctrl-alt-del` feature is enabled by default. To disable it:

```toml
patina_uefi_hid = { version = "0.4.0", default-features = false }
```

The `WaitForKey` (SimpleTextIn), `WaitForKeyEx` (SimpleTextInEx), and `WaitForInput` (AbsolutePointer)
events use `EventServices` NOTIFY_WAIT callbacks at TPL_NOTIFY to signal when input is available.
Consumers can use `WaitForEvent()` before calling `ReadKeyStroke`/`GetState`.

## Testing

Unit tests use `mockall` and `patina`'s mock UEFI services:

```sh
cargo test -p patina_uefi_hid
```

## Migrating from `uefi_hid`

The crate is now published as `patina_uefi_hid` to follow Patina's crate naming convention. Version `0.2.0`
is retained under the new package name. Replace `uefi_hid` with `patina_uefi_hid` in dependency declarations
and Rust imports. The source directory is also renamed to `patina_uefi_hid`; update path dependencies
accordingly. The component API and features are unchanged by the rename.

## Stabilization Plan

Before an initial `1.0.0` release:

- Add `patina_test` test cases to verify runtime handling (especially asynchronous report handling)
  in a live environment. This is contingent on patina feature request [OpenDevicePartnership/patina#2012](https://github.com/OpenDevicePartnership/patina/issues/2012)

A release date has not been set; these milestones determine readiness.
