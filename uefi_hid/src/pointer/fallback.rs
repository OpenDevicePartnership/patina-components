//! Fallback handling for pointer-like fields in application collections without a dedicated pointer handler.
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
    BUTTON_MAX, BUTTON_MIN, CursorState, GENERIC_DESKTOP_WHEEL, GENERIC_DESKTOP_X, GENERIC_DESKTOP_Y,
    GENERIC_DESKTOP_Z, PointerInputFieldHandler, ReportHandler, button_field_value,
};

/// Handles unclaimed pointer-like fields from an application collection.
pub(super) struct FallbackHandler {
    reports: BTreeMap<Option<ReportId>, Vec<PointerInputFieldHandler>>,
    active_buttons: u32,
}

impl FallbackHandler {
    /// Registers X/Y/Z/Wheel and Button-page variable fields.
    pub(super) fn register<'a>(
        report_id: Option<ReportId>,
        fields: impl IntoIterator<Item = &'a ReportField>,
        advertised_usages: &mut BTreeSet<Usage>,
    ) -> Option<Self> {
        let mut source_fields = Vec::new();
        for field in fields {
            let ReportField::Variable(field) = field else {
                continue;
            };
            let report_handler = match u32::from(field.usage) {
                GENERIC_DESKTOP_X | GENERIC_DESKTOP_Y | GENERIC_DESKTOP_Z | GENERIC_DESKTOP_WHEEL => {
                    ReportHandler::Axis
                }
                BUTTON_MIN..=BUTTON_MAX => ReportHandler::Button,
                _ => continue,
            };
            advertised_usages.insert(field.usage);
            source_fields.push(PointerInputFieldHandler { field: field.clone(), report_handler });
        }
        if source_fields.is_empty() {
            return None;
        }
        let mut reports = BTreeMap::new();
        reports.insert(report_id, source_fields);
        Some(Self { reports, active_buttons: 0 })
    }

    /// Decodes all fields before applying them so invalid fields cannot partially update pointer state.
    pub(super) fn process(
        &mut self,
        report_id: Option<ReportId>,
        report: &[u8],
        state: &mut CursorState,
    ) -> Result<(), FieldAccessError> {
        let fields = self.reports.get(&report_id).expect("handler registered for routed report ID");
        let mut axes = Vec::new();
        let mut button_mask = 0;
        let mut button_values = 0;
        for field in fields {
            let value = field.field.value(report)?;
            match field.report_handler {
                ReportHandler::Axis => {
                    if let Some(value) = value {
                        axes.push((&field.field, value));
                    }
                }
                ReportHandler::Button => {
                    if let Some((mask, value)) = button_field_value(&field.field, value) {
                        button_mask |= mask;
                        button_values |= value;
                    }
                }
                _ => {}
            }
        }

        for (field, value) in axes {
            state.axis_handler(field, value);
        }
        self.active_buttons = (self.active_buttons & !button_mask) | button_values;
        Ok(())
    }

    pub(super) fn active_buttons(&self) -> u32 {
        self.active_buttons
    }

    pub(super) fn reset(&mut self) {
        self.active_buttons = 0;
    }

    pub(super) fn merge(&mut self, mut other: Self) {
        self.reports.append(&mut other.reports);
    }
}
