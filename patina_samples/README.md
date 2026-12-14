# Patina Samples Crate

[Changelog](CHANGELOG.md)

This crate contains sample components that demonstrate how to build or use other Patina components. These example
components are meant to serve as references for developers looking to create their own Patina components or understand
and modify working component examples when developing new code.

The crate is `no_std` by default and has coverage instrumentation disabled.

## Compatibility

This crate is released independently of the Patina SDK. See the `patina` dependency in `Cargo.toml` for the supported
SDK versions. When selecting SDK and core crate versions for a platform, follow the
[Patina version compatibility guide](https://opendevicepartnership.github.io/patina/integrate/platform_integration_and_patching.html#version-compatibility).

## Stabilization Plan

Imported from the `patina` repository at a stable version.

## Contents

### Basic Components

Located in `component/hello_world.rs`.

- `HelloStruct`: A struct-based component that uses the default entry point and reads a `Config<i32>` value.
- `GreetingsEnum`: An enum-based component with a custom entry point.

### UEFI Services Samples

Located in `component/uefi_services/`. These show how to use the Patina UEFI Services from
`patina::component::service::uefi_services`. `UefiServicesSample` is re-exported from the module root.

| Module                                  | Description                                                         |
|-----------------------------------------|---------------------------------------------------------------------|
| `overview`                              | A quick tour of timer, event, and protocol usage in one component.  |
| `component_name_producer`               | Produces the component name protocols for a driver.                 |
| `configuration_table`                   | Installs a vendor configuration table and reads it back.            |
| `driver_connect`                        | Discovers controllers by protocol and connects drivers to them.     |
| `driver_binding_producer`               | Manages controllers through the UEFI Driver Model.                  |
| `driver_supported_efi_version_producer` | Produces the driver supported EFI version protocol.                 |
| `end_of_dxe_protocol_consumer`          | Defers protocol consumption to End-of-DXE.                          |
| `media_watcher`                         | Updates per-controller driver state from a timer callback.          |
| `protocol_consumer`                     | Shows different ways to consume a protocol.                         |
| `protocol_dependency`                   | Gates component dispatch on a protocol using `Protocol<P>`.         |
| `protocol_publisher`                    | Publishes a protocol from one component and consumes it in another. |
| `timers`                                | Drives work from one-shot and periodic timers using Rust closures.  |
| `tpl_critical_section`                  | Serializes access to shared state with TPL.                         |

### SMBIOS Platform Sample

The SMBIOS platform sample moved to the
[`patina_smbios` crate](https://github.com/OpenDevicePartnership/patina-components/tree/main/patina_smbios).
Import `patina_smbios::smbios_platform::SmbiosExampleComponent` to register it with the SMBIOS provider.

## Testing

Run `cargo make test -p patina_samples` from the repository root. The host test dispatches the basic samples using
Patina's component storage without platform services.
