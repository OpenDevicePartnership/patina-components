# Changelog

## Since Last Release

## 0.3.0

- Updated the `patina` dependency to version 25.
- Migrated `UsbHidComponent` and `UsbHidDriver` to Patina 25's UEFI service facades and `uefi_services::driver_model`.

## 0.2.0

- Access UEFI definitions through `patina::standard::efi` instead of depending directly on `r-efi`.

## 0.1.0

- Publish as `patina_usb_hid`, retaining version `0.1.0` under the new package name. Replace `usb_hid` with
  `patina_usb_hid` in dependency declarations and Rust imports. Rename the source directory to `patina_usb_hid`
  and update path dependencies accordingly. The rename does not change the component API or features.
- Initial release.
- Add a Patina USB HID driver that produces the SDK HidIo protocol.
- Support HID descriptor discovery, control and interrupt transfers, and delayed transfer error recovery.
