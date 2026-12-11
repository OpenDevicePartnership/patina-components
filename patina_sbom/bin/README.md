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
- **`--save output.bin`:** Also save the validated raw table to a new file. Existing files are never overwritten.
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

## Live Table Access

- **Windows:** Uses
  [`GetSystemFirmwareTable`](https://learn.microsoft.com/en-us/windows/win32/api/sysinfoapi/nf-sysinfoapi-getsystemfirmwaretable).
  Standard desktop applications do not normally need an elevated terminal to read ACPI tables.
- **Linux:** Opens `/sys/firmware/acpi/tables/SBOM` before reading or decoding. The file is normally restricted to
  root; use `sudo` or grant the required read permission. Permission failures produce an explicit error suggesting
  elevated permissions. The tool checks actual file access rather than requiring root when read access is available.
- **Other operating systems:** Live capture is not supported; saved captures can still be decoded.

The system must expose an SBOM ACPI table. The tool does not generate SBOM data or trigger firmware publication.
If firmware did not publish a table, live inspection fails. Offline decoding does not require elevation or a local
SBOM table.

## Report

The tool validates the complete table and all entries before printing a report containing:

- The ACPI header, including OEM and creator metadata.
- The number of entries and each entry's offset, length, revision, flags, format, and compression.
- The source GUID when present.
- Each entry's payload bytes in hexadecimal.

Report lines use CRLF line endings. Payloads are not decompressed or interpreted as CoSWID, CycloneDX, or SPDX
documents. Input must contain exactly one complete ACPI SBOM table with no trailing bytes, not a standalone entry
or raw SBOM document.

## Errors

Invalid arguments, malformed tables, and operating-system errors are reported to standard error with a nonzero exit
status. An inaccessible live table is reported before decoding or creating a capture file. Malformed input does not
produce a partial report or a new capture file.
