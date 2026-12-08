# Changelog

## Since Last Release

## 0.2.0

- Route keyboard and pointer reports by HID top-level collection, including Precision Touchpads.
- Preserve held keyboard keys across input reports and reject malformed reports without losing key state.
- Add collection-specific mouse, touchscreen, touchpad, and fallback pointer handling, including hybrid touch
  continuation reports.
- Add optional `UefiHidConfig` settings for independent X/Y pointer resolution and Precision Touchpad input mode.
  Defaults preserve the 1024-unit pointer axes and leave the device's input mode unchanged.
- Upgrade to `hidparser` 2 for collection metadata.
- Make the internal dependency-injection interfaces `HidIo`, `HidReportReceiver`, and `ReceiverFactory`,
  and `KeyboardHidHandler::set_key_toggle_state`, crate-private. This is technically a breaking change, but there are
  no known external usages of these traits so no anticipated breakage downstream.

## 0.1.0

- Initial release.
- Add a Patina HID consumer component that produces UEFI keyboard and absolute pointer input protocols.
- Support HII keyboard layouts, queued HID report processing, and optional Ctrl+Alt+Delete reset handling.
