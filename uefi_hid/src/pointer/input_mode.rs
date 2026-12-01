//! Precision Touchpad input mode selection.
//!
//! This module requests the configured [`TouchpadMode`] through the Input Mode feature of a Device Configuration
//! collection.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use alloc::vec;

use hidparser::{Report, ReportField, VariableField};

use crate::{
    TouchpadMode,
    descriptor::{CollectionKind, DescriptorRouting},
    hid_io::HidIo,
};

const DIGITIZER_DEVICE_CONFIGURATION: u32 = 0x000d000e;
const DIGITIZER_INPUT_MODE: u32 = 0x000d0052;

impl TouchpadMode {
    // Input Mode values defined for Windows Precision Touchpad device configuration collections.
    fn input_mode(self) -> i64 {
        match self {
            Self::Mouse => 0,
            Self::Ptp => 3,
        }
    }
}

/// Requests `mode` from a device that has a Touchpad collection and a Device Configuration Input Mode feature.
///
/// Only the Input Mode field is changed: when the feature report carries other data fields (such as the Surface and
/// Button switches), the current report is read first and written back with just Input Mode updated. Failures are
/// logged and leave the device in its current mode; the pointer handler continues to process whichever collection the
/// device reports through.
pub(super) fn apply(routing: &DescriptorRouting<'_>, hid_io: &dyn HidIo, mode: Option<TouchpadMode>) {
    let Some(mode) = mode else { return };
    if !routing.input_reports.values().any(|plan| plan.kind == CollectionKind::Touchpad) {
        return;
    }
    let Some((report, field)) = find_input_mode(routing) else {
        log::warn!("touchpad mode {mode:?} requested, but the device has no Device Configuration Input Mode feature");
        return;
    };
    let value = mode.input_mode();
    if !(i64::from(i32::from(field.logical_minimum))..=i64::from(i32::from(field.logical_maximum))).contains(&value) {
        log::warn!("touchpad mode {mode:?} is outside the Input Mode feature's logical range");
        return;
    }
    let report_id = report.report_id.map(|id| u32::from(id) as u8);
    let mut buffer = vec![0u8; report.size_in_bits.div_ceil(8)];
    if has_other_data(report, field)
        && let Err(error) = hid_io.get_feature_report(report_id, &mut buffer)
    {
        log::warn!("failed to read the Input Mode feature report; leaving touchpad mode unchanged: {error:?}");
        return;
    }
    if let Err(error) = field.set_field_value(value, &mut buffer) {
        log::warn!("failed to encode touchpad mode {mode:?} in the Input Mode feature: {error:?}");
        return;
    }
    match hid_io.set_feature_report(report_id, &buffer) {
        Ok(()) => log::info!("touchpad input mode set to {mode:?}"),
        Err(error) => log::warn!("failed to set touchpad input mode to {mode:?}: {error:?}"),
    }
}

// Returns true if `report` has non-constant fields other than `input_mode` whose values must be preserved.
fn has_other_data(report: &Report, input_mode: &VariableField) -> bool {
    report.fields.iter().any(|field| match field {
        ReportField::Variable(field) => field.bits != input_mode.bits && !field.attributes.constant,
        ReportField::Array(field) => !field.attributes.constant,
        ReportField::Padding(_) => false,
    })
}

fn find_input_mode<'a>(routing: &DescriptorRouting<'a>) -> Option<(&'a Report, &'a VariableField)> {
    routing.application_features.values().find_map(|plan| {
        plan.fields.iter().copied().find_map(|field| match field {
            ReportField::Variable(field)
                if u32::from(field.usage) == DIGITIZER_INPUT_MODE
                    && field
                        .top_level_collection()
                        .is_some_and(|collection| u32::from(collection.usage) == DIGITIZER_DEVICE_CONFIGURATION) =>
            {
                Some((plan.report, field))
            }
            _ => None,
        })
    })
}

#[cfg(test)]
mod test {
    use alloc::vec::Vec;

    use patina::error::EfiError;

    use super::*;
    use crate::hid_io::MockHidIo;

    // Touchpad collection with a Contact Count input, optionally followed by a Device Configuration collection whose
    // feature report 3 holds Input Mode (logical 0..=`input_mode_max`), then either the Surface/Button switches and
    // constant padding (`switches`) or constant padding only.
    fn descriptor(touchpad: bool, input_mode_max: u8, switches: bool) -> Vec<u8> {
        let mut descriptor = Vec::new();
        if touchpad {
            #[rustfmt::skip]
            descriptor.extend_from_slice(&[
                0x05, 0x0d,       // USAGE_PAGE (Digitizers)
                0x09, 0x05,       // USAGE (Touch Pad)
                0xa1, 0x01,       // COLLECTION (Application)
                0x85, 0x01,       //   REPORT_ID (1)
                0x09, 0x54,       //   USAGE (Contact Count)
                0x15, 0x00,       //   LOGICAL_MINIMUM (0)
                0x25, 0x05,       //   LOGICAL_MAXIMUM (5)
                0x75, 0x08,       //   REPORT_SIZE (8)
                0x95, 0x01,       //   REPORT_COUNT (1)
                0x81, 0x02,       //   INPUT (Data,Var,Abs)
                0xc0,             // END_COLLECTION
            ]);
        }
        #[rustfmt::skip]
        descriptor.extend_from_slice(&[
            0x05, 0x0d,           // USAGE_PAGE (Digitizers)
            0x09, 0x0e,           // USAGE (Device Configuration)
            0xa1, 0x01,           // COLLECTION (Application)
            0x85, 0x03,           //   REPORT_ID (3)
            0x09, 0x22,           //   USAGE (Finger)
            0xa1, 0x02,           //   COLLECTION (Logical)
            0x09, 0x52,           //     USAGE (Input Mode)
            0x15, 0x00,           //     LOGICAL_MINIMUM (0)
            0x25, input_mode_max, //     LOGICAL_MAXIMUM
            0x75, 0x08,           //     REPORT_SIZE (8)
            0x95, 0x01,           //     REPORT_COUNT (1)
            0xb1, 0x02,           //     FEATURE (Data,Var,Abs)
        ]);
        if switches {
            #[rustfmt::skip]
            descriptor.extend_from_slice(&[
                0x09, 0x57,       //     USAGE (Surface Switch)
                0x09, 0x58,       //     USAGE (Button Switch)
                0x25, 0x01,       //     LOGICAL_MAXIMUM (1)
                0x75, 0x01,       //     REPORT_SIZE (1)
                0x95, 0x02,       //     REPORT_COUNT (2)
                0xb1, 0x02,       //     FEATURE (Data,Var,Abs)
                0x95, 0x06,       //     REPORT_COUNT (6)
                0xb1, 0x03,       //     FEATURE (Cnst,Var,Abs)
            ]);
        } else {
            #[rustfmt::skip]
            descriptor.extend_from_slice(&[
                0x75, 0x08,       //     REPORT_SIZE (8)
                0x95, 0x01,       //     REPORT_COUNT (1)
                0xb1, 0x03,       //     FEATURE (Cnst,Var,Abs)
            ]);
        }
        #[rustfmt::skip]
        descriptor.extend_from_slice(&[
            0xc0,                 //   END_COLLECTION
            0xc0,                 // END_COLLECTION
        ]);
        descriptor
    }

    fn apply_to(descriptor: &[u8], hid_io: &MockHidIo, mode: Option<TouchpadMode>) {
        let descriptor = hidparser::parse_report_descriptor(descriptor).unwrap();
        apply(&DescriptorRouting::new(&descriptor), hid_io, mode);
    }

    #[test]
    fn sets_input_mode_preserving_other_feature_fields() {
        for (mode, value) in [(TouchpadMode::Mouse, 0), (TouchpadMode::Ptp, 3)] {
            let mut hid_io = MockHidIo::new();
            let mut sequence = mockall::Sequence::new();
            // The device reports Input Mode 5 with Surface Switch off and Button Switch on.
            hid_io
                .expect_get_feature_report()
                .withf(|id, report| *id == Some(3) && report.len() == 2)
                .times(1)
                .in_sequence(&mut sequence)
                .returning(|_, report| {
                    report.copy_from_slice(&[5, 0b10]);
                    Ok(())
                });
            hid_io
                .expect_set_feature_report()
                .withf(move |id, report| *id == Some(3) && report == [value, 0b10])
                .times(1)
                .in_sequence(&mut sequence)
                .returning(|_, _| Ok(()));
            apply_to(&descriptor(true, 10, true), &hid_io, Some(mode));
        }
    }

    #[test]
    fn sets_input_mode_without_reading_when_no_other_fields() {
        let mut hid_io = MockHidIo::new();
        hid_io.expect_get_feature_report().never();
        hid_io
            .expect_set_feature_report()
            .withf(|id, report| *id == Some(3) && report == [3, 0])
            .times(1)
            .returning(|_, _| Ok(()));
        apply_to(&descriptor(true, 10, false), &hid_io, Some(TouchpadMode::Ptp));
    }

    #[test]
    fn leaves_input_mode_unchanged_when_feature_read_fails() {
        let mut hid_io = MockHidIo::new();
        hid_io.expect_get_feature_report().times(1).returning(|_, _| Err(EfiError::DeviceError));
        hid_io.expect_set_feature_report().never();
        apply_to(&descriptor(true, 10, true), &hid_io, Some(TouchpadMode::Ptp));
    }

    #[test]
    fn leaves_input_mode_unchanged_when_not_applicable() {
        // An unspecified mode, a device without a Touchpad collection, and a mode outside the Input Mode range must
        // not access the feature report; MockHidIo panics on any unexpected call.
        let hid_io = MockHidIo::new();
        apply_to(&descriptor(true, 10, true), &hid_io, None);
        apply_to(&descriptor(false, 10, true), &hid_io, Some(TouchpadMode::Ptp));
        apply_to(&descriptor(true, 1, true), &hid_io, Some(TouchpadMode::Ptp));
    }
}
