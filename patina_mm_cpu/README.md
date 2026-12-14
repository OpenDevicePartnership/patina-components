# Patina MM CPU Component

[Changelog](CHANGELOG.md)

The Patina MM CPU component produces the PI `EFI_MM_CPU_PROTOCOL` inside the MM User Core. The protocol allows MM
drivers to read architecture-standard registers from a CPU's MM save state, including information about the trapping
I/O instruction that generated a software MMI.

Because the MM save state resides in supervisor-only SMRAM, save-state reads are forwarded to the MM Supervisor. The
supervisor enforces the save-state security policy before returning the requested value.

Writing the save state is not supported: `WriteSaveState` always returns `EFI_UNSUPPORTED`.

## Compatibility

This component is released independently of the Patina SDK. See the `patina` dependency in `Cargo.toml` for the
supported SDK versions. When selecting SDK and core crate versions for a platform, follow the
[Patina version compatibility guide](https://opendevicepartnership.github.io/patina/integrate/platform_integration_and_patching.html#version-compatibility).

## Platform Integration

Register `MmCpuComponent` in the platform's `MmComponentInfo` implementation. This example belongs in the platform
binary, which depends on `patina_mm_user_core`. It replaces the C `MmSupervisedCpu` driver.

```rust,ignore
use patina_mm_cpu::component::MmCpuComponent;
use patina_mm_user_core::component_dispatcher::{Add, Component, MmComponentInfo};

struct MyMmPlatform;

impl MmComponentInfo for MyMmPlatform {
    fn components(mut add: Add<Component>) {
        add.component(MmCpuComponent::new());
    }
}
```

## Stabilization Plan

Imported from the `patina` repository at a stable version.
