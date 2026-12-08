# SBOM Host Tools

These command-line tools capture and inspect the ACPI SBOM table published by firmware. They run on the host
operating system, not in UEFI.

See the [component README](../README.md) for firmware integration and SBOM input requirements.

## Build

From the repository root, build both tools with the `std` feature:

```text
cargo build -p patina-sbom --features std --bins
```

The executables are written to `target/debug` (`target\debug` on Windows). Add `--release` to build optimized
executables in `target/release` instead.

## Capture a Table

```text
sbom-acpi-dump <output.bin>
```

`sbom-acpi-dump` reads the running system's ACPI SBOM table, validates the table and all entries, and saves the
original bytes to a new file.

- **Windows:** Uses `GetSystemFirmwareTable`.
- **Linux:** Reads `/sys/firmware/acpi/tables/SBOM`. Reading this file may require elevated permissions.
- **Other operating systems:** Live capture is not supported.

The system must expose an SBOM ACPI table. The tool does not generate SBOM data or trigger firmware publication.
If the firmware did not publish a table, capture fails. An existing output file is never overwritten; choose a
new path for each capture.

For example, from the repository root on Windows:

```powershell
.\target\debug\sbom-acpi-dump.exe sbom.bin
```

## Decode a Saved Table

```text
sbom-acpi-decode <table.bin>
```

`sbom-acpi-decode` validates a saved ACPI SBOM table and prints:

- The ACPI header, including OEM and creator metadata.
- The number of entries and each entry's offset, length, revision, flags, format, and compression.
- The source GUID when present.
- Each entry's payload bytes in hexadecimal.

Payloads are not decompressed or interpreted as CoSWID, CycloneDX, or SPDX documents. The input must be a complete
ACPI SBOM table, not a standalone entry or raw SBOM document.

Decoding does not require firmware-table access or a local SBOM table. A capture can be copied to another machine
for inspection.

For example, from the repository root on Windows:

```powershell
.\target\debug\sbom-acpi-decode.exe sbom.bin
```

Alternatively, run either tool through Cargo from the repository root:

```text
cargo run -p patina-sbom --features std --bin sbom-acpi-dump -- sbom.bin
cargo run -p patina-sbom --features std --bin sbom-acpi-decode -- sbom.bin
```

## Errors

Both tools accept exactly one positional file path. Invalid arguments, malformed tables, and operating-system
errors are reported to standard error with a nonzero exit status. Valid input must contain exactly one complete
table with no trailing bytes.
