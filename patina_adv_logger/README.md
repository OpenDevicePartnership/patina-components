# Patina Advanced Logger

[Changelog](CHANGELOG.md)

The Patina Advanced Logger crate provides a [log::Log](https://crates.io/crates/log) implementation including in-memory
and serial logging capabilities and a component for producing the Advanced Logger protocol. The in-memory logging is
written to the Advanced Logger memory buffer, whose address is provided by the guided HOB described below. The crate
also provides a command-line tool and a public parser for reading logs captured from a device.

## Compatibility

This crate is released independently of the Patina SDK. See the `patina` dependency in `Cargo.toml` for the
supported SDK versions. When selecting SDK and core crate versions for a platform, follow the
[Patina version compatibility guide](https://opendevicepartnership.github.io/patina/integrate/platform_integration_and_patching.html#version-compatibility).

## Stabilization Plan

Imported from the `patina` repository at a stable version.

## Memory Log Behavior

The crate stores records in a shared memory buffer that begins with an `ADVANCED_LOGGER_INFO` header.

- Aligned entries follow in the memory buffer after the header.
- Each entry records the boot phase identifier, EFI debug level mask, timestamp counter, and message bytes.

## Hardware Port Behavior

In addition to the memory log, records may be emitted through the logger's `SerialIO` implementation. The logger
applies the memory log's `HwPrintLevel` / `HwPortDisabled` filtering, including any per-target `hw_filter_override`,
before writing to the serial port.

Platforms that need dynamic filtering, such as gating hardware output on a debug jumper or GPIO, can configure
`AdvancedLogger::with_hw_print_level_override`. The callback receives the effective hardware print level
selected from the memory log header or matching target filter and returns the level to use for that log message.
Without a callback, the selected hardware print level is used unchanged.

The callback applies to both Rust log records and incoming Advanced Logger protocol writes from C drivers.
Suppressing hardware output does not suppress memory logging, and `HwPortDisabled` remains authoritative.

For example, a platform can suppress all hardware output when its debug port is disabled:

```rust
use patina::{
   debug::log::Format,
   peripheral::serial::uart::UartNull,
};
use patina_adv_logger::logger::AdvancedLogger;

static LOGGER: AdvancedLogger<UartNull> = AdvancedLogger::new(
   Format::Standard,
   &[],
   log::LevelFilter::Info,
   UartNull {},
).with_hw_print_level_override(|log_level| {
   if platform_debug_port_enabled() {
      log_level
   } else {
      0
   }
});
# fn platform_debug_port_enabled() -> bool { true }
```

## Parser Support

This crate includes a bare-bones log parser executable for parsing the logs produced via the logger, and a public log
parser struct (`patina_adv_logger::parser::Parser`) that can be used to create custom tooling. Both are available via
the `std` feature. The default `component` feature is not required for host parsing.

The command line executable accesses the buffer, prints header metadata, and emits log lines with optional level and
timestamp context. This parser underpins host utilities and remains version-aligned with the memory layout implemented
in `memory_log.rs`.

From the repository root, parse a captured buffer and include the header and entry metadata:

```sh
cargo run -p patina_adv_logger --no-default-features --features std --bin advlog_parser -- --header --entry-metadata log.bin
```

## Integration Instructions

### Patina DXE Core Integration

Below are the instructions for setting up and configuring the patina component and logger implementations inside of
your platform's Patina DXE Core binary. Additional setup will be required for your Platform, which is discussed further
below.

1. Instantiate `AdvancedLogger` with the desired format, filters, level, and serial implementation.
   Register it with `log::set_logger` as early as possible.
2. Call `AdvancedLogger::init` with the physical HOB list pointer.
   This allows the logger to adopt the buffer and record its address for later protocol publication.
3. Register the advanced logger component (`AdvancedLoggerComponent`) to be dispatched by the Patina DXE Core so it
   can install the Advanced Logger protocol via boot services.

#### Example

```rust
# #[cfg(feature = "component")]
# {
use patina_dxe_core::{Add, Component, ComponentInfo};
use patina::{debug::log::Format, peripheral::serial::uart::UartNull};
use patina_adv_logger::{
   component::AdvancedLoggerComponent,
   logger::{AdvancedLogger, TargetFilter},
};

use log::LevelFilter;
use core::ffi::c_void;

static LOGGER: AdvancedLogger<UartNull> = AdvancedLogger::new(
   Format::Standard, // How logs are formatted
   &[TargetFilter { target: "allocations", log_level: LevelFilter::Off, hw_filter_override: None }], // set custom log levels per module
   log::LevelFilter::Info, // Default log level
   UartNull { }, // Serial writer instance
);

struct ExamplePlatform;

impl ComponentInfo for ExamplePlatform {
   fn components(mut add: Add<Component>) {
      add.component(AdvancedLoggerComponent::<UartNull>::new(&LOGGER));
   }
}

#[cfg_attr(target_os = "uefi", unsafe(export_name = "efi_main"))]
pub extern "efiapi" fn _start(physical_hob_list: *const c_void) -> ! {
   log::set_logger(&LOGGER).map(|()| log::set_max_level(log::LevelFilter::Trace)).unwrap();

   // SAFETY: The physical_hob_list pointer is assumed to be valid as it is provided to the entry_point from an
   // external caller.
   if let Err(error) = unsafe { LOGGER.init(physical_hob_list) } {
      log::error!("Cannot initialize the Advanced Logger memory log: {error:?}");
   }

   # loop { }
}
# }
```

### Platform Integration

The platform must create the log buffer before Patina DXE Core runs and supply its physical address in a GUID HOB.
An EDK II platform can use the [Project Mu PEI Core library][pei-core], or produce the GUID HOB directly:

- GUID: `4d60cfb5-f481-4a98-9c81-bff86460c43e`
- Payload: 8-byte physical address of the log buffer

UEFI drivers can write to the buffer through the Advanced Logger Protocol directly or through
[BaseDebugLibAdvancedLogger][debug-lib] on EDK II platforms.

[pei-core]: https://github.com/microsoft/mu_plus/blob/d0d305b620baced42adf16b2387af9412fdc0ef9/AdvLoggerPkg/Library/AdvancedLoggerLib/PeiCore/AdvancedLoggerLib.inf
[debug-lib]: https://github.com/microsoft/mu_plus/blob/release/202502/AdvLoggerPkg/Library/BaseDebugLibAdvancedLogger/BaseDebugLibAdvancedLogger.inf
