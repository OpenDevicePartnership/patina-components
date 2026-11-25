//! Touchscreen TLC report handling.
//!
//! This module registers Touchscreen collection fields and applies contact and button state.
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
    FieldAccessError, ReportField,
    report_data_types::{ReportId, Usage},
};

use super::{
    BUTTON_MAX, BUTTON_MIN, CursorState, DIGITIZER_CONTACT_COUNT, DIGITIZER_CONTACT_IDENTIFIER, DIGITIZER_FINGER,
    DIGITIZER_SCAN_TIME, DIGITIZER_SWITCH_MAX, DIGITIZER_SWITCH_MIN, DIGITIZER_TIP_SWITCH, GENERIC_DESKTOP_WHEEL,
    GENERIC_DESKTOP_X, GENERIC_DESKTOP_Y, GENERIC_DESKTOP_Z, PointerInputFieldHandler, PointerInputSource,
    ReportHandler, finger,
};

/// Decodes Touchscreen TLC fields and applies their pointer state.
pub(super) struct TouchscreenHandler {
    reports: BTreeMap<Option<ReportId>, PointerInputSource>,
    active_buttons: u32,
    primary_contact_id: Option<i64>,
    frame: finger::FrameAssembler,
}

impl TouchscreenHandler {
    /// Registers Touchscreen fields and records the usages advertised in Absolute Pointer mode.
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

            if matches!(report_handler, ReportHandler::Button)
                || matches!(u32::from(field.usage), GENERIC_DESKTOP_X | GENERIC_DESKTOP_Y)
            {
                advertised_usages.insert(field.usage);
            }
            let entry = PointerInputFieldHandler { field: field.clone(), report_handler };
            if let Some(collection_id) = finger_collection {
                finger::group_field(&mut finger_groups, collection_id, entry);
            } else {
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
        Some(Self { reports, active_buttons: 0, primary_contact_id: None, frame: finger::FrameAssembler::default() })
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
        let mut button_mask = fingers.button_mask;
        let mut button_values = fingers.button_values;
        for (_, sample) in &fingers.contacts {
            if let finger::FieldSample::Value(tip_switch) = sample.tip_switch {
                button_mask |= 1;
                button_values |= u32::from(tip_switch);
            }
        }

        self.active_buttons = (self.active_buttons & !button_mask) | button_values;
        if !has_fingers {
            return Ok(());
        }
        let active_finger = fingers.active_finger(self.primary_contact_id);
        self.primary_contact_id = active_finger.and_then(|(_, sample)| sample.contact_id);

        if let Some((_, sample)) = active_finger {
            if let finger::FieldSample::Value(axis) = &sample.x {
                state.axis_handler(&axis.field, axis.value);
            }
            if let finger::FieldSample::Value(axis) = &sample.y {
                state.axis_handler(&axis.field, axis.value);
            }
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
        self.primary_contact_id = None;
        self.frame.reset();
    }

    pub(super) fn merge(&mut self, mut other: Self) {
        self.reports.append(&mut other.reports);
    }
}
