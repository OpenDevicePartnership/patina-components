# Patina SMBIOS Component

[Changelog](CHANGELOG.md)

The Patina SMBIOS component provides type-safe SMBIOS table management for
Patina-based firmware. It offers both a modern Rust service API and legacy
C/EDKII protocol compatibility for managing SMBIOS records throughout the
boot process.

## Compatibility

This component is released independently of the Patina SDK. See the `patina` dependency in `Cargo.toml` for the
supported SDK versions. When selecting SDK and core crate versions for a platform, follow the
[Patina version compatibility guide](https://opendevicepartnership.github.io/patina/integrate/platform_integration_and_patching.html#version-compatibility).

## Stabilization Plan

Imported from the `patina` repository at a stable version.

## Capabilities

- Produces the `Smbios` service for adding, updating, and publishing SMBIOS
  records with type-safe structured record types.
- Installs the EDKII-compatible `EFI_SMBIOS_PROTOCOL` for C drivers that
  need to interact with SMBIOS tables.
- Manages SMBIOS record handles with automatic allocation, reuse, and PI
  specification compliance.
- Validates and serializes structured SMBIOS records with proper string
  pool handling.
- Publishes SMBIOS tables to the UEFI Configuration Table with proper
  entry point structures and checksums.
- Emits focused log output to aid in debugging record addition, string
  updates, and table publication.

## Components and Services

- **SmbiosProvider component**: Creates the SMBIOS manager and registers the
  `Service<dyn Smbios>` that platform components use to add and publish
  records.
- **SmbiosProtocolPublisher component**: Installs the protocol for C driver
  compatibility. Depends on the `Service<dyn Smbios>` that `SmbiosProvider`
  registers, so both components must be added together if C driver compatibility
  is needed.
- **Smbios trait**: Defines core operations (`version`, `publish_table`,
  `update_string`, `remove`, `add_from_bytes`) accessible through trait
  object dynamic dispatch.
- **SmbiosExt trait**: Provides the type-safe `add_record<T>()` generic
  method for adding structured records without manual serialization.

## Architecture

The registered SMBIOS service owns a manager protected by a `TplMutex` at `TPL_NOTIFY` to guard against reentry
from timer interrupts. The C protocol shim stores a reference to that same service with the installed interface.
Rust components and C drivers operate on the same record data without a separate global manager.

## Platform Integration

To integrate the `patina_smbios` component into your platform, remove the
`SmbiosDxe` driver and add the `SmbiosProvider` and `SmbiosProtocolPublisher`
components. Together they replace `SmbiosDxe` as the producer of the
`EFI_SMBIOS_PROTOCOL`.

### Step 1: Remove the SmbiosDxe Driver

Remove `SmbiosDxe.inf` from your platform's DSC file (e.g.,
`YourPlatform.dsc` or `YourPlatformCommon.dsc.inc`):

```diff
-  #
-  # SMBIOS Support
-  #
-  MdeModulePkg/Universal/SmbiosDxe/SmbiosDxe.inf {
-    <LibraryClasses>
-      NULL|YourPlatform/Library/SmbiosVersionLib/DetectSmbiosVersionLib.inf
-  }
```

Remove the corresponding entry from your platform's FDF file (e.g.,
`YourPlatform.fdf`):

```diff
-INF  MdeModulePkg/Universal/SmbiosDxe/SmbiosDxe.inf
```

Existing C drivers can locate and use the `EFI_SMBIOS_PROTOCOL` produced by the
Patina SMBIOS component to add their records.

### Step 2: Add the Patina SMBIOS Components

In your Patina DXE core configuration (e.g., `your_platform_dxe_core.rs`), add
the `SmbiosProvider` and `SmbiosProtocolPublisher` components:

```rust
use patina_dxe_core::{Add, Component, ComponentInfo};
use patina_smbios::component::{protocol_publisher::SmbiosProtocolPublisher, provider::SmbiosProvider};

# struct YourPlatform;
impl ComponentInfo for YourPlatform {
    fn components(mut add: Add<Component>) {
        add.component(SmbiosProvider::new(3, 9));
        add.component(SmbiosProtocolPublisher::new());
    }
}
```

The version parameters represent the SMBIOS specification version (major, minor).
The provider rejects unsupported major versions during dispatch. Omit `SmbiosProtocolPublisher` if your platform
has no C drivers that need `EFI_SMBIOS_PROTOCOL`.

### Step 3 (Optional): Create a Platform SMBIOS Component

If you want to develop your own Patina-based platform SMBIOS component, remove
your platform's existing SMBIOS driver (e.g., `SmbiosPlatformDxe`,
`ProcessorSubClassDxe`) from your DSC and FDF files, then create a
platform-specific component that populates your SMBIOS tables. This component
uses the `#[component]` macro and takes a `Service<dyn Smbios>` parameter.
Register the component alongside `SmbiosProvider` in the platform's `ComponentInfo`.

The [SMBIOS platform sample](src/smbios_platform.rs) shows the complete registration and record creation pattern,
including Types 0 through 3 and a custom vendor record defined with `#[derive(SmbiosRecord)]`. The sample now lives at
`patina_smbios::smbios_platform::SmbiosExampleComponent` rather than in `patina_samples`.

## Integration Guidance

### Adding SMBIOS Records

Platform components should use the type-safe `add_record<T>()` method from `SmbiosExt`:

```rust
use patina::{component::service::Service, error::Result};
use patina_smbios::{
    service::{SMBIOS_HANDLE_PI_RESERVED, Smbios, SmbiosExt, SmbiosTableHeader},
    smbios_record::Type0PlatformFirmwareInformation,
    smbios_types::{BiosCharacteristics, BiosCharacteristicsExt1, BiosCharacteristicsExt2, ExtendedBiosRomSize},
};

fn platform_init(smbios: Service<dyn Smbios>) -> Result<()> {
    // Create a Type 0 BIOS Information record
    let bios_info = Type0PlatformFirmwareInformation {
        header: SmbiosTableHeader::new(0, 0, SMBIOS_HANDLE_PI_RESERVED),
        vendor: 1,
        firmware_version: 2,
        bios_starting_address_segment: 0xE800,
        firmware_release_date: 3,
        firmware_rom_size: 0xFF,
        characteristics: BiosCharacteristics::new().with_pci_supported(true),
        characteristics_ext1: BiosCharacteristicsExt1::new(),
        characteristics_ext2: BiosCharacteristicsExt2::new().with_uefi_spec_supported(true),
        system_bios_major_release: 1,
        system_bios_minor_release: 0,
        embedded_controller_major_release: 0xFF,
        embedded_controller_minor_release: 0xFF,
        extended_bios_rom_size: ExtendedBiosRomSize::new(),
        string_pool: vec![
            String::from("Patina Firmware"),
            String::from("1.0.0"),
            String::from("10/31/2025")
        ],
    };

    // Add the record and get the assigned handle
    let handle = smbios.add_record(None, &bios_info)?;
    log::info!("Added BIOS Info record with handle: 0x{:04X}", handle);

    // Publish the table when all records are added
    smbios.publish_table()?;
    Ok(())
}
```

### Available Record Types

The crate provides structured types for common SMBIOS records:

- **Type0PlatformFirmwareInformation**: BIOS/firmware information
- **Type1SystemInformation**: System manufacturer, product name, UUID, SKU
- **Type2BaseboardInformation**: Baseboard/motherboard information
- **Type3SystemEnclosure**: Chassis/enclosure information
- **Type127EndOfTable**: End-of-table marker, maintained by the SMBIOS service

Each record type implements `SmbiosRecordStructure` and handles
serialization automatically, including proper string pool conversion and
length calculations.

### String Pool Handling

SMBIOS strings are stored in a `Vec<String>` field marked with
`#[string_pool]`. String indices in record fields are 1-based. The
serialization process automatically converts the string pool to
null-terminated SMBIOS format:

```rust
let string_pool = vec![
    String::from("Vendor"),      // Index 1
    String::from("Product"),     // Index 2
    String::from("Version"),     // Index 3
];
```

### Updating Existing Records

Records can be updated after creation using `update_string`:

```rust
use patina::component::service::Service;
use patina_smbios::{
    error::SmbiosError,
    service::{Smbios, SmbiosHandle},
};

fn update_firmware_version(smbios: Service<dyn Smbios>, handle: SmbiosHandle) -> Result<(), SmbiosError> {
    // Update the firmware version string in the Type 0 record.
    smbios.update_string(handle, 2, "2.0.0")
}
```

### C/EDKII Protocol Compatibility

The `SmbiosProtocolPublisher` component installs the `EFI_SMBIOS_PROTOCOL` with functions:

- `Add`: Add SMBIOS records from raw bytes
- `UpdateString`: Update strings in existing records
- `Remove`: Remove records by handle
- `GetNext`: Iterate through SMBIOS records

C drivers can locate and use this protocol as they would in traditional EDKII firmware.

## Testing

The crate includes unit tests covering:

- Record creation and serialization
- Handle allocation and reuse
- String pool validation
- Mock service patterns using `Service::mock()`
- Integration with the service system

Run tests with:

```bash
cargo make test -p patina_smbios
```

## Documentation

For detailed implementation and architectural information, see the inline
documentation and:

- [SMBIOS Specification](https://www.dmtf.org/standards/smbios)
