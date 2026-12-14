# SBOM Host Tool

`sbom-acpi` reads and decodes the running system's ACPI SBOM table or inspects a saved capture. It runs on the host
operating system, not in UEFI.

See the [component README](../README.md) for firmware integration and SBOM input requirements.

## Usage

From the repository root, inspect the running system's SBOM table:

```text
cargo run --bin sbom-acpi
```

To save a capture, run `cargo run --bin sbom-acpi -- --save sbom.bin`.
To decode it offline, run `cargo run --bin sbom-acpi -- sbom.bin`.

## Example Report

```text
Signature: SBOM
Length: 0x32
Revision: 0x1
Checksum: 0x8C (valid)
OEM ID: PATINA
OEM table ID: FIRMWARE
OEM revision: 0x00000001
Creator ID: TOOL
Creator revision: 0x00000001
Entries: 1
Entry 0: offset=0x24 length=0xE
  revision=0x4 header_length=0xA payload_length=0x4
  flags=0x00
  format=Vendor-defined (0xFF) compression=None (0x00)
  64 65 6D 6F
```
