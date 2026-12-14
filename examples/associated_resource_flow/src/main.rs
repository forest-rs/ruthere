// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Runnable example for direct and associated resources in `ruthere`.

use core::cmp::Ordering;
use std::env;
use std::fmt::Write as _;
use std::io::{self, IsTerminal};
use std::ops::BitOr;

use ruthere::{
    Activity, Availability, Expiry, ExtensionFacet, InMemoryStore, PresenceAddress, PresenceSchema,
    PresenceSnapshot, PresenceUpdate, SubjectPresenceSummary, Timestamp, Visibility,
    by_visibility_label,
};

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct SubjectId(&'static str);

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct ContextId(&'static str);

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct ResourceId(&'static str);

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct OriginId(&'static str);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum SubjectResourceRelationship {
    Owned,
    Associated,
    External,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum ResourceClass {
    Device,
    Tracker,
    Shipment,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum DeliveryStatus {
    OutForDelivery,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum ExampleFacet {
    Relationship(SubjectResourceRelationship),
    ResourceClass(ResourceClass),
    DeliveryStatus(DeliveryStatus),
    TrackerLocation(&'static str),
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum ExampleFacetKind {
    Relationship,
    ResourceClass,
    DeliveryStatus,
    TrackerLocation,
}

impl ExtensionFacet for ExampleFacet {
    type Kind = ExampleFacetKind;

    fn kind(&self) -> Self::Kind {
        match self {
            Self::Relationship(..) => ExampleFacetKind::Relationship,
            Self::ResourceClass(..) => ExampleFacetKind::ResourceClass,
            Self::DeliveryStatus(..) => ExampleFacetKind::DeliveryStatus,
            Self::TrackerLocation(..) => ExampleFacetKind::TrackerLocation,
        }
    }
}

struct TravelSchema;

impl PresenceSchema for TravelSchema {
    type Subject = SubjectId;
    type Context = ContextId;
    type Resource = ResourceId;
    type Origin = OriginId;
    type Visibility = &'static str;
    type Extension = ExampleFacet;
}

type Store = InMemoryStore<TravelSchema>;
type Snapshot = PresenceSnapshot<TravelSchema>;
type Summary = SubjectPresenceSummary<TravelSchema>;

fn main() {
    let ui = Ui::detect();
    let mut store = Store::new();
    let travel = ContextId("travel");

    let laptop = PresenceAddress::new(
        SubjectId("bruce"),
        travel.clone(),
        Some(ResourceId("device:laptop")),
    );
    let keys = PresenceAddress::new(
        SubjectId("bruce"),
        travel.clone(),
        Some(ResourceId("tracker:keys")),
    );
    let package = PresenceAddress::new(
        SubjectId("bruce"),
        travel.clone(),
        Some(ResourceId("shipment:1Z999")),
    );

    let desktop_client = OriginId("desktop-client");
    let tracker_bridge = OriginId("find-my-bridge");
    let courier_bridge = OriginId("courier-bridge");

    let laptop_sequence = store
        .publish(
            PresenceUpdate::new(
                laptop,
                desktop_client,
                Visibility::Restricted("travel-party"),
                Timestamp::new(100),
                Expiry::At(Timestamp::new(160)),
            )
            .set_availability(Availability::Available)
            .set_activity(Activity::Editing)
            .set_extension(ExampleFacet::Relationship(
                SubjectResourceRelationship::Owned,
            ))
            .set_extension(ExampleFacet::ResourceClass(ResourceClass::Device)),
        )
        .sequence()
        .expect("laptop publish should be recorded");

    let keys_sequence = store
        .publish(
            PresenceUpdate::new(
                keys,
                tracker_bridge,
                Visibility::Restricted("travel-party"),
                Timestamp::new(97),
                Expiry::At(Timestamp::new(140)),
            )
            .set_last_seen(Timestamp::new(97))
            .set_extension(ExampleFacet::Relationship(
                SubjectResourceRelationship::Associated,
            ))
            .set_extension(ExampleFacet::ResourceClass(ResourceClass::Tracker))
            .set_extension(ExampleFacet::TrackerLocation("office")),
        )
        .sequence()
        .expect("keys publish should be recorded");

    let package_sequence = store
        .publish(
            PresenceUpdate::new(
                package,
                courier_bridge,
                Visibility::Public,
                Timestamp::new(102),
                Expiry::At(Timestamp::new(220)),
            )
            .set_extension(ExampleFacet::Relationship(
                SubjectResourceRelationship::External,
            ))
            .set_extension(ExampleFacet::ResourceClass(ResourceClass::Shipment))
            .set_extension(ExampleFacet::DeliveryStatus(DeliveryStatus::OutForDelivery)),
        )
        .sequence()
        .expect("package publish should be recorded");

    let travel_party_view = by_visibility_label(|visibility: &Visibility<&'static str>| {
        matches!(
            visibility,
            Visibility::Public | Visibility::Restricted("travel-party")
        )
    });
    let public_only = by_visibility_label(|visibility: &Visibility<&'static str>| {
        matches!(visibility, Visibility::Public)
    });

    ui.banner("🧳", "Associated Resource Presence Flow");
    ui.kv("subject", "bruce");
    ui.kv("context", travel.0);
    ui.kv(
        "published sequences",
        &format!("#{laptop_sequence}, #{keys_sequence}, #{package_sequence}"),
    );

    let travel_party_summary = store
        .subject_summary_in_context_visible(&SubjectId("bruce"), &travel, &travel_party_view)
        .expect("travel-party summary should exist");
    ui.section("👥", "Travel-Party Summary");
    print_summary(&ui, &travel_party_summary);

    let public_summary = store
        .subject_summary_in_context_visible(&SubjectId("bruce"), &travel, &public_only)
        .expect("public summary should exist");
    ui.section("🌍", "Public Summary");
    print_summary(&ui, &public_summary);

    let mut visible_resources = store.snapshots_in_context_visible(&travel, &travel_party_view);
    visible_resources.sort_by(compare_snapshots);
    ui.section("🔎", "Travel-Party Resource Drill-Down");
    for snapshot in &visible_resources {
        print_snapshot(&ui, snapshot);
    }
}

fn compare_snapshots(left: &Snapshot, right: &Snapshot) -> Ordering {
    left.address
        .resource
        .cmp(&right.address.resource)
        .then_with(|| left.origin.cmp(&right.origin))
}

fn print_summary(ui: &Ui, summary: &Summary) {
    let dominant = summary
        .dominant_resource
        .as_ref()
        .map_or("none", |resource| resource.0);

    ui.kv("subject", summary.subject.0);
    ui.kv("context", summary.context.0);
    ui.kv(
        "headline",
        &ui.headline(summary.availability, summary.activity),
    );
    ui.kv("dominant resource", dominant);
    ui.kv("dominant origin", summary.dominant_origin.0);
    ui.kv("raw resources", &summary.resources.len().to_string());
}

fn print_snapshot(ui: &Ui, snapshot: &Snapshot) {
    let resource = snapshot
        .address
        .resource
        .as_ref()
        .map_or("none", |resource| resource.0);

    ui.item(resource);
    ui.detail("origin", snapshot.origin.0);
    ui.detail(
        "visibility",
        &ui.visibility(visibility_label(&snapshot.visibility)),
    );
    let last_seen = snapshot
        .last_seen()
        .map_or_else(|| ui.dim("none"), |ts| format!("t={}", ts.get()));
    ui.detail(
        "headline",
        &format!(
            "{}  {}",
            ui.headline(snapshot.availability(), snapshot.activity()),
            ui.dim(&format!("last_seen={last_seen}"))
        ),
    );
    if let Some(rel) = relationship(snapshot) {
        let color = match rel {
            SubjectResourceRelationship::Owned => COLOR_GREEN,
            SubjectResourceRelationship::Associated => COLOR_CYAN,
            SubjectResourceRelationship::External => COLOR_YELLOW,
        };
        ui.detail(
            "relationship",
            &ui.badge(&relationship_label(rel).to_uppercase(), color),
        );
    }
    ui.detail(
        "class",
        resource_class(snapshot).map_or("none", resource_class_label),
    );
    if let Some(status) = delivery_status(snapshot) {
        ui.detail(
            "delivery status",
            &ui.badge(&delivery_status_label(status).to_uppercase(), COLOR_MAGENTA),
        );
    }
    if let Some(location) = tracker_location(snapshot) {
        ui.detail(
            "tracker location",
            &ui.paint(location, COLOR_CYAN, StyleFlags::BOLD),
        );
    }
}

const COLOR_RED: u8 = 31;
const COLOR_GREEN: u8 = 32;
const COLOR_YELLOW: u8 = 33;
const COLOR_BLUE: u8 = 34;
const COLOR_MAGENTA: u8 = 35;
const COLOR_CYAN: u8 = 36;
const COLOR_WHITE: u8 = 37;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct StyleFlags(u8);

impl StyleFlags {
    const NONE: Self = Self(0);
    const BOLD: Self = Self(1 << 0);
    const DIM: Self = Self(1 << 1);

    const fn contains(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

impl BitOr for StyleFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

#[derive(Clone, Copy, Debug)]
struct Ui {
    color: bool,
}

impl Ui {
    fn detect() -> Self {
        let forced = env::var_os("CLICOLOR_FORCE").is_some_and(|val| val != "0");
        let disabled = env::var_os("NO_COLOR").is_some();
        Self {
            color: !disabled && (forced || io::stdout().is_terminal()),
        }
    }

    fn banner(&self, icon: &str, title: &str) {
        println!(
            "{}",
            self.paint(&format!("{icon} {title}"), COLOR_CYAN, StyleFlags::BOLD)
        );
        println!(
            "{}",
            self.paint(
                "────────────────────────────────────────────────────────────",
                COLOR_CYAN,
                StyleFlags::DIM,
            )
        );
    }

    fn section(&self, icon: &str, title: &str) {
        println!();
        println!(
            "{}",
            self.paint(&format!("{icon} {title}"), COLOR_CYAN, StyleFlags::BOLD)
        );
    }

    fn item(&self, title: &str) {
        println!(
            "  {}",
            self.paint(&format!("• {title}"), COLOR_WHITE, StyleFlags::BOLD)
        );
    }

    fn kv(&self, label: &str, value: &str) {
        println!(
            "  {} {}",
            self.paint(&format!("{label:>24}:"), COLOR_WHITE, StyleFlags::DIM),
            value
        );
    }

    fn detail(&self, label: &str, value: &str) {
        println!(
            "    {} {}",
            self.paint(&format!("{label:>20}:"), COLOR_WHITE, StyleFlags::DIM),
            value
        );
    }

    fn badge(&self, label: &str, color: u8) -> String {
        self.paint(&format!("[{label}]"), color, StyleFlags::BOLD)
    }

    fn dim(&self, value: &str) -> String {
        self.paint(value, COLOR_WHITE, StyleFlags::DIM)
    }

    fn visibility(&self, value: &str) -> String {
        self.paint(value, COLOR_BLUE, StyleFlags::BOLD)
    }

    fn availability(&self, value: Option<Availability>) -> String {
        match value {
            Some(Availability::Available) => self.paint("available", COLOR_GREEN, StyleFlags::BOLD),
            Some(Availability::Busy) => self.paint("busy", COLOR_RED, StyleFlags::BOLD),
            Some(Availability::Away) => self.paint("away", COLOR_YELLOW, StyleFlags::BOLD),
            Some(Availability::Offline) => self.paint("offline", COLOR_WHITE, StyleFlags::DIM),
            Some(Availability::Unknown) => String::from("unknown"),
            None => self.dim("none"),
        }
    }

    fn activity(&self, value: Option<Activity>) -> String {
        match value {
            Some(Activity::Editing) => self.paint("editing", COLOR_MAGENTA, StyleFlags::BOLD),
            Some(Activity::Presenting) => self.paint("presenting", COLOR_BLUE, StyleFlags::BOLD),
            Some(Activity::Acting) => self.paint("acting", COLOR_CYAN, StyleFlags::BOLD),
            Some(Activity::Observing) => self.paint("observing", COLOR_GREEN, StyleFlags::NONE),
            Some(Activity::Navigating) => String::from("navigating"),
            Some(Activity::Idle) => self.dim("idle"),
            Some(Activity::Custom(code)) => {
                self.paint(&format!("custom({code})"), COLOR_YELLOW, StyleFlags::BOLD)
            }
            None => self.dim("none"),
        }
    }

    fn headline(&self, availability: Option<Availability>, activity: Option<Activity>) -> String {
        format!(
            "{} {} {}",
            self.availability(availability),
            self.dim("•"),
            self.activity(activity),
        )
    }

    fn paint(&self, value: &str, color: u8, flags: StyleFlags) -> String {
        if !self.color {
            return value.to_owned();
        }
        let mut codes = String::new();
        if flags.contains(StyleFlags::BOLD) {
            codes.push('1');
        }
        if flags.contains(StyleFlags::DIM) {
            if !codes.is_empty() {
                codes.push(';');
            }
            codes.push('2');
        }
        if !codes.is_empty() {
            codes.push(';');
        }
        let _ = write!(&mut codes, "{color}");
        format!("\u{1b}[{codes}m{value}\u{1b}[0m")
    }
}

fn relationship(snapshot: &Snapshot) -> Option<SubjectResourceRelationship> {
    snapshot.extension_facets().find_map(|facet| match facet {
        ExampleFacet::Relationship(value) => Some(*value),
        ExampleFacet::ResourceClass(..)
        | ExampleFacet::DeliveryStatus(..)
        | ExampleFacet::TrackerLocation(..) => None,
    })
}

fn resource_class(snapshot: &Snapshot) -> Option<ResourceClass> {
    snapshot.extension_facets().find_map(|facet| match facet {
        ExampleFacet::ResourceClass(value) => Some(*value),
        ExampleFacet::Relationship(..)
        | ExampleFacet::DeliveryStatus(..)
        | ExampleFacet::TrackerLocation(..) => None,
    })
}

fn delivery_status(snapshot: &Snapshot) -> Option<DeliveryStatus> {
    snapshot.extension_facets().find_map(|facet| match facet {
        ExampleFacet::DeliveryStatus(value) => Some(*value),
        ExampleFacet::Relationship(..)
        | ExampleFacet::ResourceClass(..)
        | ExampleFacet::TrackerLocation(..) => None,
    })
}

fn tracker_location(snapshot: &Snapshot) -> Option<&'static str> {
    snapshot.extension_facets().find_map(|facet| match facet {
        ExampleFacet::TrackerLocation(value) => Some(*value),
        ExampleFacet::Relationship(..)
        | ExampleFacet::ResourceClass(..)
        | ExampleFacet::DeliveryStatus(..) => None,
    })
}

fn relationship_label(value: SubjectResourceRelationship) -> &'static str {
    match value {
        SubjectResourceRelationship::Owned => "owned",
        SubjectResourceRelationship::Associated => "associated",
        SubjectResourceRelationship::External => "external",
    }
}

fn resource_class_label(value: ResourceClass) -> &'static str {
    match value {
        ResourceClass::Device => "device",
        ResourceClass::Tracker => "tracker",
        ResourceClass::Shipment => "shipment",
    }
}

fn delivery_status_label(value: DeliveryStatus) -> &'static str {
    match value {
        DeliveryStatus::OutForDelivery => "out-for-delivery",
    }
}

fn visibility_label(value: &Visibility<&'static str>) -> &'static str {
    match value {
        Visibility::Public => "public",
        Visibility::Restricted(label) => label,
        Visibility::Private => "private",
    }
}
