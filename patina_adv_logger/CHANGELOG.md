# Changelog

## Since Last Release

## 25.0.0

- Updated Patina crate dependencies to version 25 and migrated `AdvancedLoggerComponent` to the
  `ProtocolServices` facade.
- Updated `AdvancedLogger::init` to parse the physical HOB list with `HobListView::from_ptr`, that will return
  `EfiError::InvalidParameter` for invalid HOB list layouts.

## 24.7.3

- Moved the Advanced Logger component and `advlog_parser` executable from the Patina repository to independent releases.
