# Changelog

## Since Last Release

## 26.0.0

- Updated the `patina` dependency to version 25.
- Updated the UEFI service, timer, driver model, and protocol dependency sample components to use the UEFI service
  facades, `uefi_services::driver_model`, `TimerEventContext::close`, and explicit `Protocol::resolve` calls.

## 25.0.0

- Moved the sample components from the Patina repository to independent releases.
- Moved the SMBIOS platform sample to `patina_smbios`. Replace `patina_samples::smbios_platform` imports with
  `patina_smbios::smbios_platform` imports.
