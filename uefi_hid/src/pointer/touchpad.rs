//! Touchpad TLC report handling.
//!
//! This module registers Touchpad collection fields and applies contact motion and button state.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};

use hidparser::{
    FieldAccessError, ReportField, VariableField,
    report_data_types::{ReportId, Usage},
};

use super::{
    BUTTON_MAX, BUTTON_MIN, CursorState, DIGITIZER_CONTACT_COUNT, DIGITIZER_CONTACT_IDENTIFIER, DIGITIZER_FINGER,
    DIGITIZER_SCAN_TIME, DIGITIZER_SWITCH_MAX, DIGITIZER_SWITCH_MIN, DIGITIZER_TIP_SWITCH, GENERIC_DESKTOP_WHEEL,
    GENERIC_DESKTOP_X, GENERIC_DESKTOP_Y, GENERIC_DESKTOP_Z, PointerInputFieldHandler, PointerInputSource,
    ReportHandler, finger,
};

#[derive(Default, Debug)]
pub(super) struct TouchpadState {
    pub(super) primary_contact_id: Option<i64>,
    pub(super) scaled_position: Option<(i64, i64)>,
}

/// Decodes Touchpad TLC fields and applies relative motion and button state.
pub(super) struct TouchpadHandler {
    reports: BTreeMap<Option<ReportId>, PointerInputSource>,
    active_buttons: u32,
    tracking: TouchpadState,
    frame: finger::FrameAssembler,
}

impl TouchpadHandler {
    /// Registers Touchpad fields and records the usages advertised in Absolute Pointer mode.
    pub(super) fn register<'a>(
        report_id: Option<ReportId>,
        fields: impl IntoIterator<Item = &'a ReportField>,
        advertised_usages: &mut BTreeSet<Usage>,
    ) -> Option<Self> {
        let mut source_fields = Vec::new();
        let mut finger_groups = Vec::new();
        for field in fields {
            let ReportField::Variable(field) = field else {
                continue;
            };
            let report_handler = match u32::from(field.usage) {
                DIGITIZER_CONTACT_COUNT => ReportHandler::ContactCount,
                DIGITIZER_SCAN_TIME => ReportHandler::ScanTime,
                DIGITIZER_CONTACT_IDENTIFIER => ReportHandler::ContactIdentifier,
                GENERIC_DESKTOP_X | GENERIC_DESKTOP_Y | GENERIC_DESKTOP_Z | GENERIC_DESKTOP_WHEEL => {
                    ReportHandler::Axis
                }
                BUTTON_MIN..=BUTTON_MAX | DIGITIZER_SWITCH_MIN..=DIGITIZER_SWITCH_MAX => ReportHandler::Button,
                _ => continue,
            };
            let finger_collection = if matches!(report_handler, ReportHandler::ContactCount | ReportHandler::ScanTime) {
                None
            } else {
                field
                    .member_of
                    .iter()
                    .rev()
                    .find(|collection| u32::from(collection.usage) == DIGITIZER_FINGER)
                    .map(|collection| collection.id)
            };
            // Contact axes and identifiers are meaningful only within a Finger collection.
            if matches!(report_handler, ReportHandler::Axis | ReportHandler::ContactIdentifier)
                && finger_collection.is_none()
            {
                continue;
            }
            // Tip Switch is the only switch used within a Finger collection.
            if finger_collection.is_some()
                && matches!(report_handler, ReportHandler::Button)
                && u32::from(field.usage) != DIGITIZER_TIP_SWITCH
            {
                continue;
            }

            let entry = PointerInputFieldHandler { field: field.clone(), report_handler };
            if let Some(collection_id) = finger_collection {
                // Touchpad Finger switches describe contact state, not pointer buttons.
                if matches!(u32::from(field.usage), GENERIC_DESKTOP_X | GENERIC_DESKTOP_Y) {
                    advertised_usages.insert(field.usage);
                }
                finger::group_field(&mut finger_groups, collection_id, entry);
            } else {
                if matches!(entry.report_handler, ReportHandler::Button) {
                    advertised_usages.insert(field.usage);
                }
                source_fields.push(entry);
            }
        }
        if finger_groups.is_empty()
            && source_fields.iter().all(|field| matches!(field.report_handler, ReportHandler::ScanTime))
        {
            return None;
        }
        let mut reports = BTreeMap::new();
        reports.insert(report_id, PointerInputSource { fields: source_fields, fingers: finger_groups });
        Some(Self {
            reports,
            active_buttons: 0,
            tracking: TouchpadState::default(),
            frame: finger::FrameAssembler::default(),
        })
    }

    /// Decodes all fields before applying them so invalid fields cannot partially update pointer state.
    pub(super) fn process(
        &mut self,
        report_id: Option<ReportId>,
        report: &[u8],
        state: &mut CursorState,
    ) -> Result<(), FieldAccessError> {
        let source = self.reports.get(&report_id).expect("handler registered for routed report ID");
        let has_fingers = !source.fingers.is_empty();
        let fingers = match finger::decode(&source.fields, &source.fingers, report) {
            Ok(fingers) => fingers,
            Err(error) => {
                self.frame.reset();
                return Err(error);
            }
        };
        let Some(fingers) = self.frame.push(fingers) else { return Ok(()) };
        self.active_buttons = (self.active_buttons & !fingers.button_mask) | fingers.button_values;
        if !has_fingers {
            return Ok(());
        }

        let active_finger = fingers.active_finger(self.tracking.primary_contact_id);

        if let Some((_, sample)) = active_finger
            && let Some(contact_id) = sample.contact_id
            && contact_id >= 0
            && let (finger::FieldSample::Value(x), finger::FieldSample::Value(y)) = (&sample.x, &sample.y)
        {
            update_touchpad_position(&mut self.tracking, state, contact_id, &x.field, x.value, &y.field, y.value);
        } else {
            self.tracking.clear_tracking();
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn source_mut(&mut self, report_id: Option<ReportId>) -> Option<&mut PointerInputSource> {
        self.reports.get_mut(&report_id)
    }

    pub(super) fn active_buttons(&self) -> u32 {
        self.active_buttons
    }

    pub(super) fn reset(&mut self) {
        self.active_buttons = 0;
        self.tracking.clear_tracking();
        self.frame.reset();
    }

    pub(super) fn merge(&mut self, mut other: Self) {
        self.reports.append(&mut other.reports);
    }
}

fn normalized_touchpad_position(field: &VariableField, value: i64, resolution: u64) -> Option<i64> {
    // i128 keeps the product exact for any i64 report value and u32-range configured resolution.
    let value = i128::from(value) - i128::from(i32::from(field.logical_minimum));
    let range = i128::from(field.field_range().filter(|range| *range > 0)?);
    i64::try_from(value * i128::from(resolution) / range).ok()
}

fn update_touchpad_position(
    tracking: &mut TouchpadState,
    state: &mut CursorState,
    contact_id: i64,
    x_field: &VariableField,
    x_value: i64,
    y_field: &VariableField,
    y_value: i64,
) {
    let Some(x) = normalized_touchpad_position(x_field, x_value, state.resolution.x) else {
        tracking.clear_tracking();
        return;
    };
    let Some(y) = normalized_touchpad_position(y_field, y_value, state.resolution.y) else {
        tracking.clear_tracking();
        return;
    };

    let mut delta = None;
    {
        if tracking.primary_contact_id == Some(contact_id)
            && let Some((previous_x, previous_y)) = tracking.scaled_position
        {
            let Some(delta_x) = x.checked_sub(previous_x) else {
                tracking.clear_tracking();
                return;
            };
            let Some(delta_y) = y.checked_sub(previous_y) else {
                tracking.clear_tracking();
                return;
            };
            delta = Some((delta_x, delta_y));
        }
        tracking.primary_contact_id = Some(contact_id);
        tracking.scaled_position = Some((x, y));
    }
    if let Some((delta_x, delta_y)) = delta {
        state.apply_touchpad_delta(delta_x, delta_y);
    }
}

impl CursorState {
    fn apply_touchpad_delta(&mut self, delta_x: i64, delta_y: i64) {
        let apply = |current: u64, delta: i64, max: u64| {
            (i128::from(current) + i128::from(delta)).clamp(0, i128::from(max)) as u64
        };
        let current_x = apply(self.current_state.current_x, delta_x, self.resolution.x);
        let current_y = apply(self.current_state.current_y, delta_y, self.resolution.y);
        if self.current_state.current_x != current_x || self.current_state.current_y != current_y {
            self.current_state.current_x = current_x;
            self.current_state.current_y = current_y;
            self.state_changed = true;
        }
    }
}

impl TouchpadState {
    fn clear_tracking(&mut self) {
        self.primary_contact_id = None;
        self.scaled_position = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_touchpad_position_supports_full_u32_resolution_on_wide_fields() {
        // Unsigned 32-bit logical range: value * resolution exceeds i64::MAX here.
        let field = VariableField { logical_minimum: 0.into(), logical_maximum: (-1).into(), ..Default::default() };
        let resolution = u64::from(u32::MAX);

        assert_eq!(normalized_touchpad_position(&field, i64::from(u32::MAX), resolution), Some(i64::from(u32::MAX)));
        assert_eq!(normalized_touchpad_position(&field, 0, resolution), Some(0));
        assert_eq!(normalized_touchpad_position(&field, 1 << 31, resolution), Some(1 << 31));
    }
}
