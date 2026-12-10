# Patina SBOM Component

The Patina SBOM component collects Software Bill of Materials (SBOM) entries from
pre-DXE firmware and loaded UEFI images. It publishes a combined ACPI SBOM table at
Before ExitBootServices so the operating system can discover the firmware's SBOM data.

See the [changelog](CHANGELOG.md) for release notes.

## Stabilization Plan

The initial `1.0.0` release depends on completing the code-first process to incorporate the SBOM table and entry
definitions into the ACPI specification. Until those definitions are standardized, the implementation and wire
formats may change to reflect specification feedback.

## Capabilities

- Collects single-entry SBOM GUID HOBs produced before DXE.
- Discovers SBOM protocols associated with loaded images at Before ExitBootServices.
- Builds an ACPI SBOM table with platform-provided OEM and creator metadata.
- Publishes the checksummed table through `EFI_ACPI_TABLE_PROTOCOL.InstallAcpiTable`.
- Supports SBOM entry revisions R1 through R5.

## Components and Services

- **SbomComponent**: Collects SBOM entries and publishes the combined ACPI table.
  Requires `Service<dyn EventServices>` and `Service<dyn ProtocolServices>`, and
  optionally consumes SBOM GUID HOBs through an internal parser.

This component does not produce a Rust service or install the per-image discovery protocols.

## Platform Integration

### Build Integration

Add the component to the platform crate's dependencies:

```toml
[dependencies]
patina-sbom = "0.1"
```

#### Configuration

`SbomComponent::new()` accepts the OEM ID, OEM table ID, OEM revision, creator ID,
and creator revision for the generated ACPI table. Pass the platform's values explicitly:

```rust
use patina_sbom::component::SbomComponent;

let component = SbomComponent::new(*b"OEMID ", *b"PLATFORM", 1, u32::from_le_bytes(*b"TOOL"), 1);
```

#### Component Initialization

Add the component to the platform's `ComponentInfo::components()` implementation. The following excerpt belongs in
the platform crate, where `YourPlatform` and its Patina DXE Core integration are defined:

```rust
use patina_dxe_core::{Add, Component, ComponentInfo};
use patina_sbom::component::SbomComponent;

# struct YourPlatform;
impl ComponentInfo for YourPlatform {
    fn components(mut add: Add<Component>) {
        add.component(SbomComponent::new(
            *b"OEMID ",
            *b"PLATFORM",
            1,
            u32::from_le_bytes(*b"TOOL"),
            1,
        ));
    }
}
```

### EDK II Platform Changes

Ensure the platform provides `EFI_ACPI_TABLE_PROTOCOL` before ExitBootServices. If a provider is already present, use it.
Otherwise, add EDK II's
`MdeModulePkg/Universal/Acpi/AcpiTableDxe/AcpiTableDxe.inf` to the platform DSC:

```ini
[Components]
  MdeModulePkg/Universal/Acpi/AcpiTableDxe/AcpiTableDxe.inf
```

Also include the driver in the platform FDF's DXE firmware volume:

```ini
INF MdeModulePkg/Universal/Acpi/AcpiTableDxe/AcpiTableDxe.inf
```

Use the platform's existing library mappings and ACPI PCD settings, and ensure the driver dispatches before
the Before ExitBootServices notification.

### SBOM Data Sources

Supply at least one SBOM entry through either of the following sources.

Pre-DXE firmware can supply entries through GUID HOBs with GUID `16797303-315f-41d3-bf33-3df925756f05`.
An EDK II PEIM can use `BuildGuidDataHob` from `HobLib` with that GUID and one serialized SBOM entry as its data.
Declare the GUID in the platform package and add the package and `HobLib` dependencies to the producing PEIM.
The payload is an SBOM entry header and payload, not a complete ACPI table or a uSWID blob with its magic.
Multiple HOBs can contribute multiple entries; normal HOB alignment padding is accepted.

Loaded UEFI images can supply an SBOM entry in a `.sbom` PE section. Patina DXE Core
validates the section and publishes the
[SBOM discovery protocol](https://github.com/OpenDevicePartnership/patina/blob/main/sdk/patina/src/vendor_protocols/sbom.rs)
on the image's handle.
These entries use uSWID-compatible headers without the 16-byte magic. To convert a complete uSWID
blob, remove the magic and subtract 16 from its little-endian `HeaderLength`. Raw CoSWID `.sbom`
sections produced by some tools do not contain this header and are not accepted as entries.

Preserve the `.sbom` section through the image build and firmware packaging steps. Either source can be used
independently: platforms supplying only image entries do not need an SBOM HOB producer, and HOB-only platforms do not
need per-image sections.

## Table Publication

During dispatch, the component copies the HOB entries and registers an `EFI_EVENT_GROUP_BEFORE_EXIT_BOOT_SERVICES`
notification at TPL Callback. On the first signal, while Boot Services allocations are available, it collects
the image protocols and deduplicates entries based on their raw bytes before constructing
the table. Malformed protocol entries are logged and skipped.

`InstallAcpiTable` owns the installed copy, allowing the component to release its temporary
construction buffer. No table is published when there are no entries.

Publication is attempted only once. The notification closes its event after the attempt, and
repeated signals are ignored even if publication failed. Discovery, event-registration, and
installation errors are reported. The component does not replace an existing SBOM table.
Collection includes images loaded after ReadyToBoot but before the Before ExitBootServices notification.
Entries discovered after this notification are not included; ordering among callbacks in the same event group is
not guaranteed.

## Host Tool

Build the `sbom-acpi` host tool using the repository's build task, which enables the required `std` feature:

```text
cargo make build patina-sbom
```

Run `sbom-acpi` without arguments to inspect the running system's table, or pass a saved table to decode it offline.
Add `--save <output.bin>` to preserve the validated raw table without overwriting an existing file.
The report includes the ACPI header, entry metadata, and payload bytes in hexadecimal; payloads are not decompressed.

For example, after building on Windows:

```text
target\debug\sbom-acpi.exe
target\debug\sbom-acpi.exe --save sbom.bin
target\debug\sbom-acpi.exe sbom.bin
```

Windows live reads do not normally require elevation. Linux live reads require permission to read
`/sys/firmware/acpi/tables/SBOM`, which may require `sudo`. Offline decoding does not require firmware access.
The tool reports malformed tables and operating-system errors with a nonzero exit status.
See the [host tool README](bin/README.md) for details.

## Platform Verification

1. Build the platform with this component registered.
2. Ensure an ACPI table protocol provider is in the firmware image and prepare at least one valid HOB or image entry.
3. Boot into the operating system through ExitBootServices and check firmware logs for discovery or ACPI installation errors.
4. Use `sbom-acpi` to confirm that the published table has the expected OEM metadata and
   entries. If no valid entries are supplied, no SBOM table is expected.

These platform checks complement the crate's unit tests; host tests alone do not validate DSC/FDF integration or
firmware event ordering.
