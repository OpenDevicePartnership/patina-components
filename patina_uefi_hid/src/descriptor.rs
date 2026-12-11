//! Collection-aware routing of HID report fields.
//!
//! Copyright (c) Microsoft Corporation.
//!
//! SPDX-License-Identifier: Apache-2.0

use alloc::{collections::BTreeMap, vec::Vec};

use hidparser::report_data_types::ReportId;
use hidparser::{CollectionId, CollectionType, Report, ReportCollection, ReportDescriptor, ReportField};

/// Top-level HID application collection classifications used for routing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollectionKind {
    /// Generic Desktop Keyboard.
    Keyboard,
    /// Generic Desktop Mouse.
    Mouse,
    /// Digitizers Touch Screen.
    Touchscreen,
    /// Digitizers Touch Pad.
    Touchpad,
    /// An application collection without a dedicated handler.
    Other,
}

impl CollectionKind {
    fn classify(collection: &ReportCollection) -> Option<Self> {
        if collection.collection_type != CollectionType::Application {
            return None;
        }
        match u32::from(collection.usage) {
            0x00010006 => Some(Self::Keyboard),
            0x00010002 => Some(Self::Mouse),
            0x000d0004 => Some(Self::Touchscreen),
            0x000d0005 => Some(Self::Touchpad),
            _ => Some(Self::Other),
        }
    }
}

/// Fields belonging to one collection within an original, unmodified report layout.
pub struct ReportPlan<'a> {
    /// Classification of the owning top-level application.
    pub kind: CollectionKind,
    /// Complete source report, including its original ID and length.
    pub report: &'a Report,
    /// Source fields selected by collection membership, with unchanged bit offsets.
    pub fields: Vec<&'a ReportField>,
}

/// Descriptor-derived plans keyed by collection identity and report ID.
///
/// Input, output, and feature namespaces remain separate. Fields keep their original bit offsets;
/// multiple collections may contribute to the same report.
pub struct DescriptorRouting<'a> {
    descriptor: &'a ReportDescriptor,
    /// Input-report fields for each supported collection and report ID.
    pub input_reports: BTreeMap<(CollectionId, Option<ReportId>), ReportPlan<'a>>,
    /// Input-report fields for all application collections, including those without dedicated handlers.
    pub application_input_reports: BTreeMap<(CollectionId, Option<ReportId>), ReportPlan<'a>>,
    /// Output-report fields for each supported collection and report ID.
    pub output_reports: BTreeMap<(CollectionId, Option<ReportId>), ReportPlan<'a>>,
    /// Feature-report fields for each supported collection and report ID.
    pub features: BTreeMap<(CollectionId, Option<ReportId>), ReportPlan<'a>>,
    /// Feature-report fields for all application collections, including those without dedicated handlers.
    pub application_features: BTreeMap<(CollectionId, Option<ReportId>), ReportPlan<'a>>,
}

impl<'a> DescriptorRouting<'a> {
    /// Classifies top-level applications and builds plans without re-parsing the descriptor.
    pub fn new(descriptor: &'a ReportDescriptor) -> Self {
        let application_collections: BTreeMap<_, _> = descriptor
            .top_level_collections()
            .filter_map(|collection| CollectionKind::classify(collection).map(|kind| (collection.id, kind)))
            .collect();
        let collections = application_collections
            .iter()
            .filter_map(|(&id, &kind)| (kind != CollectionKind::Other).then_some((id, kind)))
            .collect();
        Self {
            descriptor,
            input_reports: Self::plan_reports(&descriptor.input_reports, &collections),
            application_input_reports: Self::plan_reports(&descriptor.input_reports, &application_collections),
            output_reports: Self::plan_reports(&descriptor.output_reports, &collections),
            features: Self::plan_reports(&descriptor.features, &collections),
            application_features: Self::plan_reports(&descriptor.features, &application_collections),
        }
    }

    fn plan_reports(
        reports: &'a [Report],
        collections: &BTreeMap<CollectionId, CollectionKind>,
    ) -> BTreeMap<(CollectionId, Option<ReportId>), ReportPlan<'a>> {
        let mut plans = BTreeMap::new();
        for report in reports {
            for field in &report.fields {
                let collection = match field {
                    ReportField::Variable(field) => field.top_level_collection(),
                    ReportField::Array(field) => field.top_level_collection(),
                    ReportField::Padding(_) => None,
                };
                let Some(collection) = collection else { continue };
                let Some(&kind) = collections.get(&collection.id) else { continue };
                plans
                    .entry((collection.id, report.report_id))
                    .or_insert_with(|| ReportPlan { kind, report, fields: Vec::new() })
                    .fields
                    .push(field);
            }
        }
        plans
    }

    /// Selects collection fields while preserving original report IDs, sizes, and bit offsets.
    ///
    /// Reports with no fields from the selected kinds are omitted.
    ///
    /// Collection/report plans remain available for subsequent per-collection processing.
    pub fn descriptor_for(&self, kinds: &[CollectionKind]) -> ReportDescriptor {
        ReportDescriptor {
            collections: self.descriptor.collections.clone(),
            input_reports: Self::select_reports(&self.descriptor.input_reports, &self.input_reports, kinds),
            output_reports: Self::select_reports(&self.descriptor.output_reports, &self.output_reports, kinds),
            features: Self::select_reports(&self.descriptor.features, &self.features, kinds),
            bad_input_reports: self.descriptor.bad_input_reports.clone(),
            bad_output_reports: self.descriptor.bad_output_reports.clone(),
            bad_features: self.descriptor.bad_features.clone(),
        }
    }

    fn select_reports(
        reports: &[Report],
        plans: &BTreeMap<(CollectionId, Option<ReportId>), ReportPlan<'_>>,
        kinds: &[CollectionKind],
    ) -> Vec<Report> {
        reports
            .iter()
            .filter_map(|report| {
                let mut fields: Vec<_> = plans
                    .iter()
                    .filter(|((_, report_id), plan)| *report_id == report.report_id && kinds.contains(&plan.kind))
                    .flat_map(|(_, plan)| plan.fields.iter().map(|field| (*field).clone()))
                    .collect();
                if fields.is_empty() {
                    return None;
                }
                fields.sort_by_key(|field| match field {
                    ReportField::Variable(field) => field.bits.start,
                    ReportField::Array(field) => field.bits.start,
                    ReportField::Padding(field) => field.bits.start,
                });
                Some(Report { report_id: report.report_id, size_in_bits: report.size_in_bits, fields })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hidparser::parse_report_descriptor;

    fn composite_descriptor() -> ReportDescriptor {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x75, 0x08,                   // REPORT_SIZE (8)
            0x95, 0x01,                   // REPORT_COUNT (1)
            0x15, 0x00,                   // LOGICAL_MINIMUM (0)
            0x26, 0xff, 0x00,             // LOGICAL_MAXIMUM (255)
            0x05, 0x01,                   // USAGE_PAGE (Generic Desktop)
            0x09, 0x06,                   // USAGE (Keyboard)
            0xa1, 0x01,                   // COLLECTION (Application)
            0x85, 0x01,                   //   REPORT_ID (1)
            0x05, 0x07,                   //   USAGE_PAGE (Keyboard/Keypad)
            0x09, 0xe0,                   //   USAGE (Keyboard Left Control)
            0x81, 0x02,                   //   INPUT (Data,Var,Abs)
            0x05, 0x08,                   //   USAGE_PAGE (LEDs)
            0x09, 0x01,                   //   USAGE (Num Lock)
            0x91, 0x02,                   //   OUTPUT (Data,Var,Abs)
            0x09, 0x01,                   //   USAGE (Num Lock)
            0xb1, 0x02,                   //   FEATURE (Data,Var,Abs)
            0xc0,                         // END_COLLECTION
            0x05, 0x01,                   // USAGE_PAGE (Generic Desktop)
            0x09, 0x02,                   // USAGE (Mouse)
            0xa1, 0x01,                   // COLLECTION (Application; shares report ID 1)
            0x09, 0x30,                   //   USAGE (X)
            0x81, 0x06,                   //   INPUT (Data,Var,Rel)
            0x09, 0x31,                   //   USAGE (Y)
            0x81, 0x06,                   //   INPUT (Data,Var,Rel)
            0xc0,                         // END_COLLECTION
            0x06, 0x00, 0xff,             // USAGE_PAGE (Vendor Defined 0xff00)
            0x09, 0x01,                   // USAGE (Vendor Usage 1)
            0xa1, 0x01,                   // COLLECTION (Application)
            0x0b, 0x30, 0x00, 0x01, 0x00, //   USAGE (Generic Desktop X; explicit page)
            0x81, 0x02,                   //   INPUT (Data,Var,Abs)
            0xc0,                         // END_COLLECTION
            0x05, 0x0d,                   // USAGE_PAGE (Digitizers)
            0x09, 0x04,                   // USAGE (Touch Screen)
            0xa1, 0x01,                   // COLLECTION (Application)
            0x85, 0x02,                   //   REPORT_ID (2)
            0x0b, 0x30, 0x00, 0x01, 0x00, //   USAGE (Generic Desktop X; explicit page)
            0x81, 0x02,                   //   INPUT (Data,Var,Abs)
            0xc0,                         // END_COLLECTION
            0x09, 0x05,                   // USAGE (Touch Pad)
            0xa1, 0x01,                   // COLLECTION (Application)
            0x85, 0x52,                   //   REPORT_ID (82)
            0x0b, 0x30, 0x00, 0x01, 0x00, //   USAGE (Generic Desktop X; explicit page)
            0x81, 0x02,                   //   INPUT (Data,Var,Abs)
            0xc0,                         // END_COLLECTION
        ];
        parse_report_descriptor(DESCRIPTOR).unwrap()
    }

    #[test]
    fn routes_supported_collections_without_changing_shared_report_layouts() {
        let descriptor = composite_descriptor();
        let routing = DescriptorRouting::new(&descriptor);
        assert_eq!(routing.input_reports.len(), 4);
        assert_eq!(routing.output_reports.len(), 1);
        let id = Some(ReportId::from(1u32));
        let keyboard = &routing.input_reports[&(CollectionId::from(0), id)];
        let mouse = &routing.input_reports[&(CollectionId::from(1), id)];
        assert_eq!(keyboard.kind, CollectionKind::Keyboard);
        assert_eq!(mouse.kind, CollectionKind::Mouse);
        assert_eq!(keyboard.report.size_in_bits, 32);
        assert_eq!(mouse.report.size_in_bits, 32);
        assert_eq!(mouse.fields.len(), 2);
        assert!(!routing.input_reports.contains_key(&(CollectionId::from(2), id)));
        let unclassified = &routing.application_input_reports[&(CollectionId::from(2), id)];
        assert_eq!(unclassified.kind, CollectionKind::Other);
        assert_eq!(unclassified.report.size_in_bits, 32);
        assert_eq!(unclassified.fields.len(), 1);
        let ReportField::Variable(vendor_x) = unclassified.fields[0] else { panic!("expected X field") };
        assert_eq!(vendor_x.bits, 24..32);
        assert_eq!(
            routing.input_reports[&(CollectionId::from(3), Some(ReportId::from(2u32)))].kind,
            CollectionKind::Touchscreen
        );
        assert_eq!(
            routing.input_reports[&(CollectionId::from(4), Some(ReportId::from(82u32)))].kind,
            CollectionKind::Touchpad
        );
        let selected = routing.descriptor_for(&[CollectionKind::Mouse]);
        assert_eq!(selected.input_reports.len(), 1);
        assert_eq!(selected.input_reports[0].report_id, id);
        assert_eq!(selected.input_reports[0].size_in_bits, 32);
        let fields = &selected.input_reports[0].fields;
        let ReportField::Variable(x) = &fields[0] else { panic!("expected X field") };
        let ReportField::Variable(y) = &fields[1] else { panic!("expected Y field") };
        assert_eq!(x.bits, 8..16);
        assert_eq!(y.bits, 16..24);
        assert!(selected.output_reports.is_empty());
        assert!(selected.features.is_empty());
        let keyboard = routing.descriptor_for(&[CollectionKind::Keyboard]);
        assert_eq!(keyboard.input_reports.len(), 1);
        assert_eq!(keyboard.input_reports[0].report_id, id);
        assert_eq!(keyboard.input_reports[0].size_in_bits, 32);
        assert_eq!(keyboard.output_reports, descriptor.output_reports);
        assert_eq!(keyboard.features, descriptor.features);
    }

    #[test]
    fn never_falls_back_to_field_usages_without_supported_top_level_metadata() {
        let mut descriptor = composite_descriptor();
        for report in &mut descriptor.input_reports {
            for field in &mut report.fields {
                if let ReportField::Variable(field) = field {
                    field.member_of.clear();
                }
            }
        }
        assert!(DescriptorRouting::new(&descriptor).input_reports.is_empty());
        assert!(DescriptorRouting::new(&descriptor).application_input_reports.is_empty());
        for collection in &mut descriptor.collections {
            collection.collection_type = CollectionType::Physical;
        }
        assert!(DescriptorRouting::new(&descriptor).output_reports.is_empty());
    }

    #[test]
    fn keeps_identical_sibling_collections_and_multiple_report_ids_distinct() {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x75, 0x08,       // REPORT_SIZE (8)
            0x95, 0x01,       // REPORT_COUNT (1)
            0x15, 0x00,       // LOGICAL_MINIMUM (0)
            0x26, 0xff, 0x00, // LOGICAL_MAXIMUM (255)
            0x05, 0x01,       // USAGE_PAGE (Generic Desktop)
            0x09, 0x02,       // USAGE (Mouse)
            0xa1, 0x01,       // COLLECTION (Application)
            0x85, 0x01,       //   REPORT_ID (1)
            0x09, 0x30,       //   USAGE (X)
            0x81, 0x06,       //   INPUT (Data,Var,Rel)
            0x85, 0x02,       //   REPORT_ID (2)
            0x09, 0x31,       //   USAGE (Y)
            0x81, 0x06,       //   INPUT (Data,Var,Rel)
            0xc0,             // END_COLLECTION
            0x09, 0x02,       // USAGE (Mouse)
            0xa1, 0x01,       // COLLECTION (Application)
            0x85, 0x01,       //   REPORT_ID (1)
            0x09, 0x30,       //   USAGE (X)
            0x81, 0x06,       //   INPUT (Data,Var,Rel)
            0xc0,             // END_COLLECTION
        ];
        let descriptor = parse_report_descriptor(DESCRIPTOR).unwrap();
        let routing = DescriptorRouting::new(&descriptor);
        assert_eq!(routing.input_reports.len(), 3);
        for key in [(0, 1), (0, 2), (1, 1)] {
            assert_eq!(
                routing.input_reports[&(CollectionId::from(key.0), Some(ReportId::from(key.1)))].kind,
                CollectionKind::Mouse
            );
        }
        let selected = routing.descriptor_for(&[CollectionKind::Mouse]);
        assert_eq!(selected.input_reports[0].fields, descriptor.input_reports[0].fields);
        assert_eq!(selected.input_reports[1].fields, descriptor.input_reports[1].fields);
    }

    #[test]
    fn routes_keyboard_arrays_but_not_supported_applications_inside_unrelated_roots() {
        #[rustfmt::skip]
        const DESCRIPTOR: &[u8] = &[
            0x75, 0x08,       // REPORT_SIZE (8)
            0x95, 0x01,       // REPORT_COUNT (1)
            0x15, 0x00,       // LOGICAL_MINIMUM (0)
            0x26, 0xff, 0x00, // LOGICAL_MAXIMUM (255)
            0x05, 0x01,       // USAGE_PAGE (Generic Desktop)
            0x09, 0x06,       // USAGE (Keyboard)
            0xa1, 0x01,       // COLLECTION (Application)
            0x05, 0x07,       //   USAGE_PAGE (Keyboard/Keypad)
            0x19, 0x00,       //   USAGE_MINIMUM (No Event)
            0x29, 0x65,       //   USAGE_MAXIMUM (Keyboard Application)
            0x81, 0x00,       //   INPUT (Data,Ary,Abs)
            0xc0,             // END_COLLECTION
            0x06, 0x00, 0xff, // USAGE_PAGE (Vendor Defined 0xff00)
            0x09, 0x01,       // USAGE (Vendor Usage 1)
            0xa1, 0x01,       // COLLECTION (Application)
            0x05, 0x01,       //   USAGE_PAGE (Generic Desktop)
            0x09, 0x06,       //   USAGE (Keyboard)
            0xa1, 0x01,       //   COLLECTION (Application)
            0x05, 0x07,       //     USAGE_PAGE (Keyboard/Keypad)
            0x19, 0x00,       //     USAGE_MINIMUM (No Event)
            0x29, 0x65,       //     USAGE_MAXIMUM (Keyboard Application)
            0x81, 0x00,       //     INPUT (Data,Ary,Abs)
            0xc0,             //   END_COLLECTION
            0xc0,             // END_COLLECTION
        ];
        let descriptor = parse_report_descriptor(DESCRIPTOR).unwrap();
        let routing = DescriptorRouting::new(&descriptor);
        assert_eq!(routing.input_reports.len(), 1);
        let selected = routing.descriptor_for(&[CollectionKind::Keyboard]);
        assert_eq!(selected.input_reports[0].size_in_bits, 16);
        assert_eq!(selected.input_reports[0].fields.len(), 1);
        let ReportField::Array(field) = &selected.input_reports[0].fields[0] else { panic!("expected keyboard array") };
        assert_eq!(field.bits, 0..8);
    }
}
