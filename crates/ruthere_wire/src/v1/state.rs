// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use alloc::vec::Vec;
use core::fmt::{self, Debug};
use core::hash::{Hash, Hasher};
use core::marker::PhantomData;

use hashbrown::HashSet;
use ruthere::{EntryView, SubjectPresenceSummary};
use ruthere_core::{
    Activity, Availability, BuiltinFacet, Expiry, ExtensionFacet, FacetChange, PresenceAddress,
    PresenceFacet, PresenceFacetKind, PresenceSchema, PresenceSnapshot, PresenceUpdate, Timestamp,
    Visibility,
};
use serde::{Deserialize, Serialize};

use crate::v1::core::tagged_optional_resource;
use crate::v1::{
    WireActivity, WireAddress, WireAvailability, WireBuiltinFacet, WireExpiry, WireFacet,
    WireFacetChange, WireSchemaAddress, WireTimestamp, WireVisibility,
};
use crate::{WireError, WireExtension, WireLimitKind, WireLimits};

/// Portable wire representation of [`ruthere_core::PresenceUpdate`].
///
/// Application servers typically derive `origin` and `visibility` from the
/// authenticated session rather than trusting client-supplied identity fields.
/// `WireUpdate` preserves all six schema axes for server-to-server replication,
/// bridge ingress, and incremental watch deltas.
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "Sc::Subject: Serialize, Sc::Context: Serialize, Sc::Resource: Serialize, Sc::Origin: Serialize, Sc::Visibility: Serialize, Sc::Extension: WireExtension",
    deserialize = "Sc::Subject: Deserialize<'de>, Sc::Context: Deserialize<'de>, Sc::Resource: Deserialize<'de>, Sc::Origin: Deserialize<'de>, Sc::Visibility: Deserialize<'de>, Sc::Extension: WireExtension"
))]
pub struct WireUpdate<Sc>
where
    Sc: PresenceSchema,
{
    /// Scope of the asserted presence.
    pub address: WireSchemaAddress<Sc>,
    /// Origin that observed or published this update.
    pub origin: Sc::Origin,
    /// Visibility label carried by the update.
    pub visibility: WireVisibility<Sc::Visibility>,
    /// Observation timestamp in the negotiated [`ClockDomain`](crate::ClockDomain).
    pub observed_at: WireTimestamp,
    /// Expiry attached to the update.
    pub expiry: WireExpiry,
    /// Ordered facet changes carried by this update.
    pub changes: Vec<WireFacetChange<Sc::Extension>>,
    #[serde(skip)]
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> WireUpdate<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates a wire update from explicit parts.
    #[must_use]
    pub fn new(
        address: WireSchemaAddress<Sc>,
        origin: Sc::Origin,
        visibility: WireVisibility<Sc::Visibility>,
        observed_at: WireTimestamp,
        expiry: WireExpiry,
        changes: Vec<WireFacetChange<Sc::Extension>>,
    ) -> Self {
        Self {
            address,
            origin,
            visibility,
            observed_at,
            expiry,
            changes,
            schema: PhantomData,
        }
    }

    /// Converts a canonical [`PresenceUpdate`] into its `v1` wire form.
    #[must_use]
    pub fn from_canonical(update: &PresenceUpdate<Sc>) -> Self {
        Self {
            address: WireAddress::from_canonical(&update.address),
            origin: update.origin.clone(),
            visibility: WireVisibility::from_canonical(&update.visibility),
            observed_at: WireTimestamp::from(update.observed_at),
            expiry: WireExpiry::from(update.expiry),
            changes: update
                .changes
                .iter()
                .map(WireFacetChange::from_canonical)
                .collect(),
            schema: PhantomData,
        }
    }

    /// Validates this wire update against `limits` without consuming it.
    pub fn validate(&self, limits: &WireLimits) -> Result<(), WireError> {
        limits.check(
            WireLimitKind::ChangesPerUpdate,
            self.changes.len(),
            limits.max_changes_per_update,
        )
    }

    /// Validates this wire update against `limits` and converts it into a
    /// canonical [`PresenceUpdate`].
    pub fn try_into_canonical(self, limits: &WireLimits) -> Result<PresenceUpdate<Sc>, WireError> {
        self.validate(limits)?;
        let mut update = PresenceUpdate::new(
            PresenceAddress::from(self.address),
            self.origin,
            Visibility::from(self.visibility),
            Timestamp::from(self.observed_at),
            Expiry::from(self.expiry),
        );
        update.changes = self.changes.into_iter().map(FacetChange::from).collect();
        Ok(update)
    }
}

impl<Sc> Clone for WireUpdate<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            address: self.address.clone(),
            origin: self.origin.clone(),
            visibility: self.visibility.clone(),
            observed_at: self.observed_at,
            expiry: self.expiry,
            changes: self.changes.clone(),
            schema: PhantomData,
        }
    }
}

impl<Sc> Debug for WireUpdate<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireUpdate")
            .field("address", &self.address)
            .field("origin", &self.origin)
            .field("visibility", &self.visibility)
            .field("observed_at", &self.observed_at)
            .field("expiry", &self.expiry)
            .field("changes", &self.changes)
            .finish()
    }
}

impl<Sc> PartialEq for WireUpdate<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        self.address == other.address
            && self.origin == other.origin
            && self.visibility == other.visibility
            && self.observed_at == other.observed_at
            && self.expiry == other.expiry
            && self.changes == other.changes
    }
}

impl<Sc> Eq for WireUpdate<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
    Sc::Extension: Eq,
{
}

impl<Sc> Hash for WireUpdate<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Hash,
    Sc::Extension: Hash,
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.address.hash(state);
        self.origin.hash(state);
        self.visibility.hash(state);
        self.observed_at.hash(state);
        self.expiry.hash(state);
        self.changes.hash(state);
    }
}

/// Portable wire representation of a materialized [`ruthere_core::PresenceSnapshot`].
///
/// Converting an untrusted `WireSnapshot` into a canonical [`PresenceSnapshot`]
/// via [`Self::try_into_canonical`] enforces [`WireLimits::max_facets_per_snapshot`]
/// and rejects duplicate facet kinds.
///
/// When transmitted to remote watchers, [`Self::expiry`] is informational
/// server-clock metadata only; remote consumers must rely on server-emitted
/// [`WireChangeKind::Expired`](crate::v1::WireChangeKind::Expired) events rather than local TTL timers.
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "Sc::Subject: Serialize, Sc::Context: Serialize, Sc::Resource: Serialize, Sc::Origin: Serialize, Sc::Visibility: Serialize, Sc::Extension: WireExtension",
    deserialize = "Sc::Subject: Deserialize<'de>, Sc::Context: Deserialize<'de>, Sc::Resource: Deserialize<'de>, Sc::Origin: Deserialize<'de>, Sc::Visibility: Deserialize<'de>, Sc::Extension: WireExtension"
))]
pub struct WireSnapshot<Sc>
where
    Sc: PresenceSchema,
{
    /// Scope of the materialized presence.
    pub address: WireSchemaAddress<Sc>,
    /// Origin whose published facts materialized into this snapshot.
    pub origin: Sc::Origin,
    /// Carried visibility label.
    pub visibility: WireVisibility<Sc::Visibility>,
    /// Most recent observation timestamp represented by the snapshot.
    pub observed_at: WireTimestamp,
    /// Informational expiry attached to the snapshot on the server.
    pub expiry: WireExpiry,
    /// Materialized facets (at most one per facet kind).
    pub facets: Vec<WireFacet<Sc::Extension>>,
    #[serde(skip)]
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> WireSnapshot<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates a wire snapshot from explicit parts.
    #[must_use]
    pub fn new(
        address: WireSchemaAddress<Sc>,
        origin: Sc::Origin,
        visibility: WireVisibility<Sc::Visibility>,
        observed_at: WireTimestamp,
        expiry: WireExpiry,
        facets: Vec<WireFacet<Sc::Extension>>,
    ) -> Self {
        Self {
            address,
            origin,
            visibility,
            observed_at,
            expiry,
            facets,
            schema: PhantomData,
        }
    }

    /// Converts a canonical [`PresenceSnapshot`] into its `v1` wire form.
    #[must_use]
    pub fn from_canonical(snapshot: &PresenceSnapshot<Sc>) -> Self {
        Self {
            address: WireAddress::from_canonical(&snapshot.address),
            origin: snapshot.origin.clone(),
            visibility: WireVisibility::from_canonical(&snapshot.visibility),
            observed_at: WireTimestamp::from(snapshot.observed_at),
            expiry: WireExpiry::from(snapshot.expiry),
            facets: snapshot
                .facets
                .iter()
                .map(WireFacet::from_canonical)
                .collect(),
            schema: PhantomData,
        }
    }

    /// Builds a wire snapshot directly in the store's canonical facet order.
    pub(crate) fn from_entry(entry: EntryView<'_, Sc>) -> Self {
        let mut facets = Vec::with_capacity(entry.facet_count());
        if let Some(value) = entry.availability() {
            facets.push(WireFacet::Builtin(WireBuiltinFacet::Availability(
                value.into(),
            )));
        }
        if let Some(value) = entry.activity() {
            facets.push(WireFacet::Builtin(WireBuiltinFacet::Activity(value.into())));
        }
        if let Some(value) = entry.last_seen() {
            facets.push(WireFacet::Builtin(WireBuiltinFacet::LastSeen(value.into())));
        }
        facets.extend(entry.extension_facets().cloned().map(WireFacet::Extension));
        Self::new(
            WireAddress::from_canonical(entry.address()),
            entry.origin().clone(),
            WireVisibility::from_canonical(entry.visibility()),
            entry.observed_at().into(),
            entry.expiry().into(),
            facets,
        )
    }

    /// Validates this wire snapshot against `limits` (including facet-kind
    /// uniqueness) without consuming it.
    pub fn validate(&self, limits: &WireLimits) -> Result<(), WireError> {
        limits.check(
            WireLimitKind::FacetsPerSnapshot,
            self.facets.len(),
            limits.max_facets_per_snapshot,
        )?;

        let mut seen_kinds = HashSet::with_capacity(self.facets.len());
        for wire_facet in &self.facets {
            let kind = match wire_facet {
                WireFacet::Builtin(b) => PresenceFacetKind::Builtin(BuiltinFacet::from(*b).kind()),
                WireFacet::Extension(ext) => PresenceFacetKind::Extension(ext.kind()),
            };
            if !seen_kinds.insert(kind) {
                return Err(WireError::DuplicateSnapshotFacet);
            }
        }
        Ok(())
    }

    /// Validates this wire snapshot against `limits` (including facet-kind
    /// uniqueness) and converts it into a canonical [`PresenceSnapshot`].
    pub fn try_into_canonical(
        self,
        limits: &WireLimits,
    ) -> Result<PresenceSnapshot<Sc>, WireError> {
        limits.check(
            WireLimitKind::FacetsPerSnapshot,
            self.facets.len(),
            limits.max_facets_per_snapshot,
        )?;

        let mut seen_kinds = HashSet::with_capacity(self.facets.len());
        let mut canonical_facets = Vec::with_capacity(self.facets.len());
        for wire_facet in self.facets {
            let facet = PresenceFacet::from(wire_facet);
            if !seen_kinds.insert(facet.kind()) {
                return Err(WireError::DuplicateSnapshotFacet);
            }
            canonical_facets.push(facet);
        }

        Ok(PresenceSnapshot::new(
            PresenceAddress::from(self.address),
            self.origin,
            Visibility::from(self.visibility),
            Timestamp::from(self.observed_at),
            Expiry::from(self.expiry),
        )
        .with_facets(canonical_facets))
    }
}

impl<Sc> Clone for WireSnapshot<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            address: self.address.clone(),
            origin: self.origin.clone(),
            visibility: self.visibility.clone(),
            observed_at: self.observed_at,
            expiry: self.expiry,
            facets: self.facets.clone(),
            schema: PhantomData,
        }
    }
}

impl<Sc> Debug for WireSnapshot<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireSnapshot")
            .field("address", &self.address)
            .field("origin", &self.origin)
            .field("visibility", &self.visibility)
            .field("observed_at", &self.observed_at)
            .field("expiry", &self.expiry)
            .field("facets", &self.facets)
            .finish()
    }
}

impl<Sc> PartialEq for WireSnapshot<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        self.address == other.address
            && self.origin == other.origin
            && self.visibility == other.visibility
            && self.observed_at == other.observed_at
            && self.expiry == other.expiry
            && self.facets == other.facets
    }
}

impl<Sc> Eq for WireSnapshot<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
    Sc::Extension: Eq,
{
}

impl<Sc> Hash for WireSnapshot<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Hash,
    Sc::Extension: Hash,
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.address.hash(state);
        self.origin.hash(state);
        self.visibility.hash(state);
        self.observed_at.hash(state);
        self.expiry.hash(state);
        self.facets.hash(state);
    }
}

/// Portable wire representation of a server-projected
/// [`ruthere::SubjectPresenceSummary`].
///
/// Because [`ruthere::DefaultSubjectProjectionPolicy`] breaks ties using
/// private store-local recorded sequences that are absent from plain
/// [`PresenceSnapshot`] values, servers can transmit authoritative projected
/// summaries directly using `WireSubjectSummary` alongside (or instead of)
/// application-specific roster types.
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "Sc::Subject: Serialize, Sc::Context: Serialize, Sc::Resource: Serialize, Sc::Origin: Serialize, Sc::Visibility: Serialize, Sc::Extension: WireExtension",
    deserialize = "Sc::Subject: Deserialize<'de>, Sc::Context: Deserialize<'de>, Sc::Resource: Deserialize<'de>, Sc::Origin: Deserialize<'de>, Sc::Visibility: Deserialize<'de>, Sc::Extension: WireExtension"
))]
pub struct WireSubjectSummary<Sc>
where
    Sc: PresenceSchema,
{
    /// Subject represented by the summary.
    pub subject: Sc::Subject,
    /// Context where the summary is meaningful.
    pub context: Sc::Context,
    /// Resource that won headline dominance on the authoritative server.
    ///
    /// Serialized with an explicit `None` / `Some(resource)` tag so nullable
    /// resource types such as `()` or `Option<T>` never collapse on the wire.
    #[serde(with = "tagged_optional_resource")]
    pub dominant_resource: Option<Sc::Resource>,
    /// Origin that won headline dominance on the authoritative server.
    pub dominant_origin: Sc::Origin,
    /// Most recent observation time across all contributing resources.
    pub observed_at: WireTimestamp,
    /// Projected availability.
    pub availability: Option<WireAvailability>,
    /// Projected activity.
    pub activity: Option<WireActivity>,
    /// Most recent explicit last-seen timestamp across contributing resources.
    pub last_seen: Option<WireTimestamp>,
    /// Contributing resource snapshots.
    pub resources: Vec<WireSnapshot<Sc>>,
    #[serde(skip)]
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> WireSubjectSummary<Sc>
where
    Sc: PresenceSchema,
{
    /// Converts a canonical [`SubjectPresenceSummary`] into its `v1` wire form.
    #[must_use]
    pub fn from_canonical(summary: &SubjectPresenceSummary<Sc>) -> Self {
        Self {
            subject: summary.subject.clone(),
            context: summary.context.clone(),
            dominant_resource: summary.dominant_resource.clone(),
            dominant_origin: summary.dominant_origin.clone(),
            observed_at: WireTimestamp::from(summary.observed_at),
            availability: summary.availability.map(WireAvailability::from),
            activity: summary.activity.map(WireActivity::from),
            last_seen: summary.last_seen.map(WireTimestamp::from),
            resources: summary
                .resources
                .iter()
                .map(WireSnapshot::from_canonical)
                .collect(),
            schema: PhantomData,
        }
    }

    /// Validates structural and policy-independent aggregate invariants against
    /// `limits`, returning a canonical [`SubjectPresenceSummary`].
    ///
    /// Rejects:
    /// - empty resource lists or counts exceeding [`WireLimits::max_snapshots_per_summary`];
    /// - contributing snapshots whose `(subject, context)` disagrees with the summary header;
    /// - duplicate `(resource, origin)` entries;
    /// - headers whose `(dominant_resource, dominant_origin)` does not match any contributing snapshot;
    /// - `observed_at` that does not equal the maximum `observed_at` across contributing snapshots;
    /// - `last_seen` that does not equal the maximum `last_seen` across contributing snapshots;
    /// - `availability` or `activity` that contradicts the dominant snapshot's asserted facet, or
    ///   (when the dominant snapshot omits that facet) does not match any contributing snapshot.
    pub fn try_into_canonical(
        self,
        limits: &WireLimits,
    ) -> Result<SubjectPresenceSummary<Sc>, WireError> {
        limits.check(
            WireLimitKind::SnapshotsPerSummary,
            self.resources.len(),
            limits.max_snapshots_per_summary,
        )?;
        if self.resources.is_empty() {
            return Err(WireError::InvalidSummary(
                "summary must contain at least one contributing resource snapshot",
            ));
        }

        let mut seen_entries = HashSet::with_capacity(self.resources.len());
        let mut resources = Vec::with_capacity(self.resources.len());
        let mut dominant_index: Option<usize> = None;

        for wire_snapshot in self.resources {
            let snapshot = wire_snapshot.try_into_canonical(limits)?;
            if snapshot.address.subject != self.subject || snapshot.address.context != self.context
            {
                return Err(WireError::InvalidSummary(
                    "contributing snapshot address does not match summary subject and context",
                ));
            }
            if !seen_entries.insert((snapshot.address.resource.clone(), snapshot.origin.clone())) {
                return Err(WireError::InvalidSummary(
                    "summary contains duplicate (resource, origin) snapshot",
                ));
            }
            if snapshot.origin == self.dominant_origin
                && snapshot.address.resource == self.dominant_resource
            {
                dominant_index = Some(resources.len());
            }
            resources.push(snapshot);
        }

        let Some(dominant_idx) = dominant_index else {
            return Err(WireError::InvalidSummary(
                "dominant_origin and dominant_resource do not match any contributing snapshot",
            ));
        };

        let expected_observed_at = resources
            .iter()
            .map(|snapshot| snapshot.observed_at)
            .max()
            .expect("resources verified non-empty");
        let observed_at = Timestamp::from(self.observed_at);
        if observed_at != expected_observed_at {
            return Err(WireError::InvalidSummary(
                "summary observed_at must equal the maximum observed_at across contributing snapshots",
            ));
        }

        let expected_last_seen = resources
            .iter()
            .filter_map(PresenceSnapshot::last_seen)
            .max();
        let last_seen = self.last_seen.map(Timestamp::from);
        if last_seen != expected_last_seen {
            return Err(WireError::InvalidSummary(
                "summary last_seen must equal the maximum last_seen across contributing snapshots",
            ));
        }

        let dominant = &resources[dominant_idx];
        let availability = self.availability.map(Availability::from);
        match dominant.availability() {
            Some(dom_avail) => {
                if availability != Some(dom_avail) {
                    return Err(WireError::InvalidSummary(
                        "summary availability must match the dominant snapshot's availability",
                    ));
                }
            }
            None => {
                let any_avail = resources
                    .iter()
                    .any(|snapshot| snapshot.availability().is_some());
                match (any_avail, availability) {
                    (false, None) => {}
                    (true, Some(claimed))
                        if resources
                            .iter()
                            .any(|snapshot| snapshot.availability() == Some(claimed)) => {}
                    _ => {
                        return Err(WireError::InvalidSummary(
                            "summary fallback availability must match a contributing snapshot",
                        ));
                    }
                }
            }
        }

        let activity = self.activity.map(Activity::from);
        match dominant.activity() {
            Some(dom_act) => {
                if activity != Some(dom_act) {
                    return Err(WireError::InvalidSummary(
                        "summary activity must match the dominant snapshot's activity",
                    ));
                }
            }
            None => {
                let any_act = resources
                    .iter()
                    .any(|snapshot| snapshot.activity().is_some());
                match (any_act, activity) {
                    (false, None) => {}
                    (true, Some(claimed))
                        if resources
                            .iter()
                            .any(|snapshot| snapshot.activity() == Some(claimed)) => {}
                    _ => {
                        return Err(WireError::InvalidSummary(
                            "summary fallback activity must match a contributing snapshot",
                        ));
                    }
                }
            }
        }

        Ok(SubjectPresenceSummary {
            subject: self.subject,
            context: self.context,
            dominant_resource: self.dominant_resource,
            dominant_origin: self.dominant_origin,
            observed_at,
            availability,
            activity,
            last_seen,
            resources,
        })
    }
}

impl<Sc> Clone for WireSubjectSummary<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            subject: self.subject.clone(),
            context: self.context.clone(),
            dominant_resource: self.dominant_resource.clone(),
            dominant_origin: self.dominant_origin.clone(),
            observed_at: self.observed_at,
            availability: self.availability,
            activity: self.activity,
            last_seen: self.last_seen,
            resources: self.resources.clone(),
            schema: PhantomData,
        }
    }
}

impl<Sc> Debug for WireSubjectSummary<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireSubjectSummary")
            .field("subject", &self.subject)
            .field("context", &self.context)
            .field("dominant_resource", &self.dominant_resource)
            .field("dominant_origin", &self.dominant_origin)
            .field("observed_at", &self.observed_at)
            .field("availability", &self.availability)
            .field("activity", &self.activity)
            .field("last_seen", &self.last_seen)
            .field("resources", &self.resources)
            .finish()
    }
}

impl<Sc> PartialEq for WireSubjectSummary<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        self.subject == other.subject
            && self.context == other.context
            && self.dominant_resource == other.dominant_resource
            && self.dominant_origin == other.dominant_origin
            && self.observed_at == other.observed_at
            && self.availability == other.availability
            && self.activity == other.activity
            && self.last_seen == other.last_seen
            && self.resources == other.resources
    }
}

impl<Sc> Eq for WireSubjectSummary<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
    Sc::Extension: Eq,
{
}

impl<Sc> Hash for WireSubjectSummary<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Hash,
    Sc::Extension: Hash,
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.subject.hash(state);
        self.context.hash(state);
        self.dominant_resource.hash(state);
        self.dominant_origin.hash(state);
        self.observed_at.hash(state);
        self.availability.hash(state);
        self.activity.hash(state);
        self.last_seen.hash(state);
        self.resources.hash(state);
    }
}
