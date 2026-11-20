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

use super::{DIGITIZER_TIP_SWITCH, GENERIC_DESKTOP_X, GENERIC_DESKTOP_Y, PointerInputFieldHandler, ReportHandler};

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

#[derive(Clone, Copy)]
pub(super) struct AxisSample<'a> {
    pub(super) field: &'a VariableField,
    pub(super) value: i64,
}

#[derive(Default)]
pub(super) struct FingerReportSample<'a> {
    pub(super) contact_id: Option<i64>,
    pub(super) tip_switch: FieldSample<bool>,
    pub(super) x: FieldSample<AxisSample<'a>>,
    pub(super) y: FieldSample<AxisSample<'a>>,
}

pub(super) struct FingerReport<'a> {
    pub(super) contacts: Vec<(CollectionId, FingerReportSample<'a>)>,
}

impl FingerReport<'_> {
    /// Keeps the previous active contact when possible; otherwise selects the first active contact.
    pub(super) fn active_finger(
        &self,
        previous_contact_id: Option<i64>,
    ) -> Option<&(CollectionId, FingerReportSample<'_>)> {
        let is_active = |sample: &FingerReportSample<'_>| match sample.tip_switch {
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

/// Decodes report-level contact count and the fields belonging to each Finger collection, keeping only the contacts
/// within Contact Count when it is present.
pub(super) fn decode<'a>(
    source_fields: &[PointerInputFieldHandler],
    groups: &'a [FingerInputCollection],
    report: &[u8],
) -> Result<FingerReport<'a>, FieldAccessError> {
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
                ReportHandler::Button | ReportHandler::ContactCount => {}
                ReportHandler::ContactIdentifier => sample.contact_id = value,
            }
        }
        contacts.push((group.collection_id, sample));
    }
    if let Some(contact_count) = contact_count {
        contacts.truncate(contact_count);
    }

    Ok(FingerReport { contacts })
}

/// Keeps the first axis sample, including NULL, so duplicate usages cannot replace it.
fn set_axis_sample<'a>(sample: &mut FieldSample<AxisSample<'a>>, field: &'a VariableField, value: Option<i64>) {
    if matches!(sample, FieldSample::Absent) {
        *sample = match value {
            Some(value) => FieldSample::Value(AxisSample { field, value }),
            None => FieldSample::Null,
        };
    }
}
