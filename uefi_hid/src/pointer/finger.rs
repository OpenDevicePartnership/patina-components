//! Shared Finger collection decoding for touchscreen and touchpad reports.
//!
//! ## License
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0
//!
use alloc::{vec, vec::Vec};

use hidparser::{CollectionId, FieldAccessError, VariableField};

use super::{
    DIGITIZER_TIP_SWITCH, GENERIC_DESKTOP_X, GENERIC_DESKTOP_Y, PointerInputFieldHandler, ReportHandler,
    button_field_value,
};

pub(super) struct FingerInputCollection {
    pub(super) collection_id: CollectionId,
    pub(super) fields: Vec<PointerInputFieldHandler>,
}

/// Groups report fields by the ID of their containing Finger collection.
pub(super) fn group_field(
    groups: &mut Vec<FingerInputCollection>,
    collection_id: CollectionId,
    field: PointerInputFieldHandler,
) {
    if let Some(group) = groups.iter_mut().find(|group| group.collection_id == collection_id) {
        group.fields.push(field);
    } else {
        groups.push(FingerInputCollection { collection_id, fields: vec![field] });
    }
}

#[derive(Clone, Copy, Default)]
pub(super) enum FieldSample<T> {
    #[default]
    Absent,
    Null,
    Value(T),
}

pub(super) struct AxisSample {
    pub(super) field: VariableField,
    pub(super) value: i64,
}

#[derive(Default)]
pub(super) struct FingerReportSample {
    pub(super) contact_id: Option<i64>,
    pub(super) tip_switch: FieldSample<bool>,
    pub(super) x: FieldSample<AxisSample>,
    pub(super) y: FieldSample<AxisSample>,
}

pub(super) struct FingerReport {
    pub(super) contacts: Vec<(CollectionId, FingerReportSample)>,
    contact_count: Option<usize>,
    scan_time: Option<i64>,
    pub(super) button_mask: u32,
    pub(super) button_values: u32,
}

impl FingerReport {
    /// Keeps the previous active contact when possible; otherwise selects the first active contact.
    pub(super) fn active_finger(
        &self,
        previous_contact_id: Option<i64>,
    ) -> Option<&(CollectionId, FingerReportSample)> {
        let is_active = |sample: &FingerReportSample| match sample.tip_switch {
            FieldSample::Absent => sample.contact_id.is_some(),
            FieldSample::Null => false,
            FieldSample::Value(tip_switch) => tip_switch,
        };
        let previous_primary = previous_contact_id
            .and_then(|contact_id| self.contacts.iter().find(|(_, sample)| sample.contact_id == Some(contact_id)));
        previous_primary
            .filter(|(_, sample)| is_active(sample))
            .or_else(|| self.contacts.iter().find(|(_, sample)| is_active(sample)))
    }
}

/// Assembles collection-local hybrid frames before either handler applies contact state.
#[derive(Default)]
pub(super) struct FrameAssembler {
    pending: Option<FingerReport>,
}

impl FrameAssembler {
    pub(super) fn push(&mut self, mut report: FingerReport) -> Option<FingerReport> {
        // Separate button-only reports must not interrupt a pending contact frame.
        if report.contacts.is_empty() {
            return Some(report);
        }
        match report.contact_count {
            Some(0) => {
                let Some(mut pending) = self.pending.take() else {
                    report.contacts.clear();
                    return Some(report);
                };
                if pending.scan_time != report.scan_time {
                    return None;
                }
                let count = pending.contact_count.expect("pending frame has a contact count");
                report.contacts.truncate(count - pending.contacts.len());
                pending.contacts.append(&mut report.contacts);
                pending.button_values = (pending.button_values & !report.button_mask) | report.button_values;
                pending.button_mask |= report.button_mask;
                if pending.contacts.len() < count {
                    self.pending = Some(pending);
                    None
                } else {
                    Some(pending)
                }
            }
            Some(count) => {
                self.pending = None;
                report.contacts.truncate(count);
                if report.contacts.len() < count {
                    self.pending = Some(report);
                    None
                } else {
                    Some(report)
                }
            }
            None => {
                self.pending = None;
                Some(report)
            }
        }
    }

    pub(super) fn reset(&mut self) {
        self.pending = None;
    }
}

/// Decodes all contact and source-wide button fields without applying or truncating contact state.
pub(super) fn decode(
    source_fields: &[PointerInputFieldHandler],
    groups: &[FingerInputCollection],
    report: &[u8],
) -> Result<FingerReport, FieldAccessError> {
    let contact_count_field =
        source_fields.iter().find(|field| matches!(field.report_handler, ReportHandler::ContactCount));
    let contact_count = match contact_count_field {
        Some(field) => field.field.value(report)?.and_then(|count| match usize::try_from(count) {
            Ok(count) => Some(count),
            Err(_) => {
                log::debug!("Ignoring negative contact_count: {}", count);
                None
            }
        }),
        None => None,
    };
    let scan_time = match source_fields.iter().find(|field| matches!(field.report_handler, ReportHandler::ScanTime)) {
        Some(field) => field.field.value(report)?,
        None => None,
    };
    let mut button_mask = 0;
    let mut button_values = 0;
    for field in source_fields {
        if matches!(field.report_handler, ReportHandler::Button) {
            let value = field.field.value(report)?;
            if let Some((mask, value)) = button_field_value(&field.field, value) {
                button_mask |= mask;
                button_values |= value;
            }
        }
    }
    let mut contacts = Vec::with_capacity(groups.len());
    for group in groups {
        let mut sample = FingerReportSample::default();
        for field in &group.fields {
            let value = field.field.value(report)?;
            match field.report_handler {
                ReportHandler::Axis => match u32::from(field.field.usage) {
                    GENERIC_DESKTOP_X => set_axis_sample(&mut sample.x, &field.field, value),
                    GENERIC_DESKTOP_Y => set_axis_sample(&mut sample.y, &field.field, value),
                    _ => {}
                },
                ReportHandler::Button if u32::from(field.field.usage) == DIGITIZER_TIP_SWITCH => {
                    sample.tip_switch = match value {
                        Some(value) => FieldSample::Value(value != 0),
                        None => FieldSample::Null,
                    };
                }
                ReportHandler::Button | ReportHandler::ContactCount | ReportHandler::ScanTime => {}
                ReportHandler::ContactIdentifier => sample.contact_id = value,
            }
        }
        contacts.push((group.collection_id, sample));
    }
    Ok(FingerReport { contacts, contact_count, scan_time, button_mask, button_values })
}

/// Keeps the first axis sample, including NULL, so duplicate usages cannot replace it.
fn set_axis_sample(sample: &mut FieldSample<AxisSample>, field: &VariableField, value: Option<i64>) {
    if matches!(sample, FieldSample::Absent) {
        *sample = match value {
            Some(value) => FieldSample::Value(AxisSample { field: field.clone(), value }),
            None => FieldSample::Null,
        };
    }
}
