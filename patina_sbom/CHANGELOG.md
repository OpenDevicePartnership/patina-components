# Changelog

## Since Last Release

## 0.2.0

- Updated Patina crate dependencies to version 25.
- Migrated `SbomComponent` to Patina 25's `EventServices` and `ProtocolServices` facades and the typed `SbomProtocol`
  lookup.

## 0.1.0

- Added the SBOM component from Patina, collecting pre-DXE GUID HOBs and loaded-image SBOM entries.
- Publish a combined, checksummed ACPI SBOM table at Before ExitBootServices, supporting entry revisions R1 through R5.
- Added the `sbom-acpi` host tool to inspect live or saved ACPI SBOM tables and optionally save captures on Windows and Linux.
