# SBOM Host Tool

`sbom-acpi` reads and decodes the running system's ACPI SBOM table or inspects a saved capture. It runs on the host
operating system, not in UEFI.

See the [component README](../README.md) for firmware integration and SBOM input requirements.

## Build

From the repository root, use the existing build task:

```text
cargo make build patina_sbom
```

The task enables the `std` feature needed by the host tool. This gate keeps the host binary out of firmware builds;
Cargo's `--bins` option selects binaries but does not enable their required features automatically.
For a direct Cargo build, use `cargo build -p patina_sbom --features std --bins`.

The executable is written to `target/debug` (`target\debug` on Windows). Use `cargo make -p release build patina_sbom`
for an optimized executable in `target/release`.

## Usage

```text
sbom-acpi [table.bin] [--save output.bin]
```

- **No input path:** Read the live ACPI SBOM table and print its decoded report.
- **Input path:** Decode that saved table without accessing firmware.
- **`--save output.bin`:** Also save the raw table to a new file.
- **`--help` or `-h`:** Print usage without accessing firmware.

From the repository root on Windows:

```powershell
# Inspect the running system.
.\target\debug\sbom-acpi.exe

# Inspect and save a capture in one command.
.\target\debug\sbom-acpi.exe --save sbom.bin

# Inspect a saved capture, including on a different machine.
.\target\debug\sbom-acpi.exe sbom.bin
```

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
