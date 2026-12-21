# Changelog

## Since Last Release

## 26.0.0

- Updated Patina crate dependencies to version 25.
- Migrated `FbptPublisher`, `PropertyPublisher`, and `MeasurementProtocolPublisher` to Patina 25's UEFI service facades
  and `PageAllocation::into_zeroed_bytes`.

## 25.0.0

- Moved the performance measurement components from the Patina repository to independent releases.
- Moved the MM performance record collector to `patina_mm`. Register
  `patina_mm::component::mm_records::MmRecordCollector` in place of the former `patina_performance` component.
