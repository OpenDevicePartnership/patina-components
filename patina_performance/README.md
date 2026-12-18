# Patina Performance Component

[Changelog](CHANGELOG.md)

The Patina performance crate connects the core's performance implementation to UEFI and ACPI consumers. It provides
three components:

- `MeasurementProtocolPublisher` produces the EDK II measurement protocol (`EdkiiPerformanceMeasurement`) for C
  drivers that need to log performance data.
- `PropertyPublisher` publishes performance properties through a configuration table.
- `FbptPublisher` publishes the Firmware Basic Boot Performance Table (FBPT) at End of DXE.

## Compatibility

This crate is released independently of the Patina SDK. See the `patina` dependency in `Cargo.toml` for the
supported SDK versions. When selecting SDK and core crate versions for a platform, follow the
[Patina version compatibility guide](https://opendevicepartnership.github.io/patina/integrate/platform_integration_and_patching.html#version-compatibility).

## Stabilization Plan

Imported from the `patina` repository at a stable version.

## Configuration

Whether performance measurement is enabled is decided by the DXE Core, not by these components. The core resolves
the performance configuration from a `PerformanceConfigHob`, falling back to the platform-provided
`PlatformInfo::DEFAULT_PERFORMANCE_CONFIG` when no such HOB is present. When performance is enabled the core
publishes the `PerformanceManager` service; when it is disabled that service is absent, so every component in this
crate depends on it (directly or purely for dispatch gating) and none of them dispatch.

A platform therefore enables performance in one of two ways:

1. Production of the `PerformanceConfigHob` prior to Patina DXE Core execution (this takes priority), or
2. Setting `PlatformInfo::DEFAULT_PERFORMANCE_CONFIG` to an enabled configuration with the desired `Measurement` values.

```rust
use patina::performance::{Measurement, config::PerformanceConfig};
use patina_dxe_core::{Add, Component, ComponentInfo, CpuInfo, MemoryInfo, PlatformInfo};
use patina_ffs_extractors::NullSectionExtractor;
use patina_performance::component::{
    fbpt::FbptPublisher,
    property::PropertyPublisher,
    protocol::MeasurementProtocolPublisher,
};

struct ExamplePlatform;

impl MemoryInfo for ExamplePlatform {}
impl CpuInfo for ExamplePlatform {}

impl PlatformInfo for ExamplePlatform {
    type MemoryInfo = Self;
    type CpuInfo = Self;
    type ComponentInfo = Self;
    type Extractor = NullSectionExtractor;
    const UEFI_SPEC_VERSION: patina::UefiSpecVersion = patina::UefiSpecVersion::V2_11;

    // Optional override if the platform does not publish the performance configuration HOB.
    const DEFAULT_PERFORMANCE_CONFIG: PerformanceConfig = PerformanceConfig::new()
        .with_measurement(Measurement::DriverBindingStart)
        .with_measurement(Measurement::DriverBindingStop)
        .with_measurement(Measurement::LoadImage)
        .with_measurement(Measurement::StartImage);
}

impl ComponentInfo for ExamplePlatform {
    fn components(mut add: Add<Component>) {
        add.component(MeasurementProtocolPublisher::new());
        add.component(PropertyPublisher::new());
        add.component(FbptPublisher::new());
    }
}
```

### Collecting MM Performance Records

The optional MM collector moved to `patina_mm::component::mm_records::MmRecordCollector`. Platforms with
MM performance measurement can register it separately. See the
[MM performance integration guide][mm-performance] for its service and communication buffer requirements.

[mm-performance]: https://github.com/OpenDevicePartnership/patina-components/tree/main/patina_mm#collecting-mm-performance-records

## API

The functions below are provided by the `PerformanceManager` service (produced by the DXE Core) and the core
internals; this component makes them reachable from external C modules through the `EdkiiPerformanceMeasurement`
protocol.

| Macro name in EDK II                                                  | Function name in Patina                                                  | Description                                                     |
| --------------------------------------------------------------------- | ------------------------------------------------------------------------ | --------------------------------------------------------------- |
| `PERF_START_IMAGE_BEGIN` <br>`PERF_START_IMAGE_END`                   | `perf_image_start_begin`<br>`perf_image_start_end`                       | Measure the performance of start image in core.                 |
| `PERF_LOAD_IMAGE_BEGIN`<br>`PERF_LOAD_IMAGE_END`                      | `perf_load_image_begin`<br>`perf_load_image_end`                         | Measure the performance of load image in core.                  |
| `PERF_DRIVER_BINDING_SUPPORT_BEGIN` `PERF_DRIVER_BINDING_SUPPORT_END` | `perf_driver_binding_support_begin`<br>`perf_driver_binding_support_end` | Measure the performance of driver binding support in core.      |
| `PERF_DRIVER_BINDING_START_BEGIN`<br>`PERF_DRIVER_BINDING_START_END`  | `perf_driver_binding_start_begin`<br>`perf_driver_binding_start_end`     | Measure the performance of driver binding start in core.        |
| `PERF_DRIVER_BINDING_STOP_BEGIN`<br>`PERF_DRIVER_BINDING_STOP_END`    | `perf_driver_binding_stop_begin`<br>`perf_driver_binding_stop_end`       | Measure the performance of driver binding stop in core.         |
| `PERF_EVENT`                                                          | `perf_event`                                                             | Measure the time from power-on to this function execution.      |
| `PERF_EVENT_SIGNAL_BEGIN`<br>`PERF_EVENT_SIGNAL_END`                  | `perf_event_signal_begin`<br>`perf_event_signal_end`                     | Measure the performance of event signal behavior in any module. |
| `PERF_CALLBACK_BEGIN`<br>`PERF_CALLBACK_END`                          | `perf_callback_begin`<br>`perf_callback_end`                             | Measure the performance of a callback function in any module.   |
| `PERF_FUNCTION_BEGIN`<br>`PERF_FUNCTION_END`                          | `perf_function_begin`<br>`perf_function_end`                             | Measure the performance of a general function in any module.    |
| `PERF_INMODULE_BEGIN`<br>`PERF_INMODULE_END`                          | `perf_in_module_begin`<br>`perf_in_module_end`<br>                       | Measure the performance of a behavior within one module.        |
| `PERF_CROSSMODULE_BEGIN`<br>`PERF_CROSSMODULE_END`                    | `perf_cross_module_begin`<br>`perf_cross_module_end`                     | Measure the performance of a behavior in different modules.     |
| `PERF_START`<br>`PERF_START_EX`<br>`PERF_END`<br>`PERF_END_EX`        | `perf_start`<br>`perf_start_ex`<br>`perf_end`<br>`perf_end_ex`           | Make a performance measurement.                                 |

### Logging Performance Measurements

Performance measurements are recorded through the `PerformanceManager` service, which is produced by the DXE
Core and consumed both internally by the core and by components via dependency injection.

*Example of recording a measurement through the service:*

```rust,no_run
# extern crate patina;
use patina::component::service::{Service, performance::PerformanceManager};
use patina::guid::CALLER_ID;

fn record(perf: Service<dyn PerformanceManager>) {
    perf.perf_cross_module_begin("DXE", CALLER_ID.as_efi_guid());
}
```

`PerformanceManager`: `patina::component::service::performance::PerformanceManager`

## Performance Component Overview

The performance measurement API is provided by the `PerformanceManager` service, which is produced by the DXE
Core. This crate contributes the UEFI-facing pieces on top of it:

- The EDK II Performance Measurement protocol, produced by `MeasurementProtocolPublisher`, for use by external (C)
  modules.
- Publishing of the FBPT and performance properties, by `FbptPublisher` and `PropertyPublisher` respectively.

Patina code (core or components) records measurements through the `PerformanceManager` service. External modules
use the function returned by the `EdkiiPerformanceMeasurement` protocol, which routes back into the same service.

---

### Initialization and Setup

The DXE Core initializes the FBPT, seeds it with any pre-DXE performance HOB data, and applies the measurement mask
before these components run. Each component performs one part of the following:

1. **Install the `EdkiiPerformanceMeasurement` Protocol** (`MeasurementProtocolPublisher`)
   - Enables external modules to log performance data through the measurement service.

2. **Register the End of DXE Event** (`FbptPublisher`)
   - `FbptPublisher` publishes the FBPT to reserved memory at End of DXE.

3. **Install Performance Properties** (`PropertyPublisher`)
   - Exposes performance-related properties through a configuration table for use by other components.

---

### Scope and Limitations

This crate's `FbptPublisher` **only publishes the FBPT**, as it specifically manages the additional record fields
within it. Other tables, such as the `Firmware Performance Data Table (FPDT)`, are published by separate
components.
