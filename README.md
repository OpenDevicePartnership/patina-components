# Patina Components

This repository hosts independently developed and released [Patina](https://github.com/OpenDevicePartnership/patina)
components. Each component declares its own dependencies and releases independently of other components.

## Components

- [patina_adv_logger](patina_adv_logger/README.md): Advanced logging integration for Patina components.
- [patina_mm](patina_mm/README.md): Management Mode communication and software MMI services.
- [patina_mm_cpu](patina_mm_cpu/README.md): MM CPU protocol for save-state reads in the MM User Core.
- [patina_pcd](patina_pcd/README.md): Dynamic PCD access through the platform's PCD protocol.
- [patina_performance](patina_performance/README.md): Performance monitoring and optimization tools for Patina
  components.
- [patina_samples](patina_samples/README.md): Reference components for Patina and UEFI services.
- [patina_sbom](patina_sbom/README.md): ACPI SBOM table publication for UEFI firmware.
- [patina_smbios](patina_smbios/README.md): SMBIOS table management and protocol support.
- [patina_uefi_hid](patina_uefi_hid/README.md): UEFI input protocols for HID devices.
- [patina_usb_hid](patina_usb_hid/README.md): USB HID driver that produces the HidIo protocol.

## Rationale

Patina components are ultimately pieces of functionality largely authored by the ecosystem that extend the base set of
functionalities provided by Patina core code while leveraging [Patina SDK code](https://github.com/OpenDevicePartnership/patina/tree/main/sdk).
As today's firmware code is a mix of open and closed source, so will be Patina components.

The primary purpose for this repo split is to better reflect the reality of detached repo component development within
the Patina project itself so shared challenges with downstream code are readily apparent to Patina maintainers.

Because Patina components are maintained as separate crates, the crate boundary makes repo placement less important
from a code sharing perspective, but independent versioning to Patina SDK changes, the ability to individually version
components, etc. better reflect how components will be maintained outside the patina repo.

## Resources

- [Patina](https://github.com/OpenDevicePartnership/patina)
- [Patina Documentation](https://opendevicepartnership.github.io/patina/)
- [Getting Started with Patina Components](https://opendevicepartnership.github.io/patina/component/getting_started.html)
- [Maintainer Guide: Releasing a Component](https://opendevicepartnership.github.io/patina-components/releases.html)

## Quick Start

### Build

See the [First-Time Tool Setup Instructions](https://github.com/OpenDevicePartnership/patina#first-time-tool-setup-instructions)
in the patina repository for instructions on setting up your development environment.
