# Changelog

## Since Last Release

## 25.0.0

- Updated Patina crate dependencies to version 25.
- Migrated `SmbiosProvider`, `SmbiosProtocolPublisher`, `SmbiosImpl`, and `SmbiosManager` to Patina 25's UEFI service
  facades and `PageAllocation::into_uninit_bytes`.

## 24.8.0

- Moved the SMBIOS components from the Patina repository to independent releases.
- Added the SMBIOS platform sample previously in `patina_samples`.
