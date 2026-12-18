// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Incremental, dominance-invariant bounded admission accounting for
//! [`PresenceHub`](crate::server::PresenceHub).
//!
//! Rather than replaying and serializing the entire store on every publish,
//! [`AdmissionTracker`] maintains exact structural counts and provably sound,
//! monotonic JSON byte upper bounds for:
//!
//! - per-snapshot facet counts (`max_facets_per_snapshot`),
//! - per-`(room, subject)` summary counts (`max_snapshots_per_summary`),
//! - full-store baseline counts and frame size (`max_snapshots_per_baseline`,
//!   `max_frame_bytes`),
//! - single-change `Published` / `Revealed` delta frame sizes, and
//! - worst-case per-room roster frame sizes (`max_frame_bytes`) across **any**
//!   dominance tie-break, expiry, retraction, or visibility filter.
//!
//! Because every per-entry byte bound uses `u64::MAX` for timestamps and every
//! per-subject summary header budgets the longest contributing resource and
//! origin identifiers alongside the longest built-in facet encodings, pure
//! liveness heartbeats complete in **O(1)** work with zero JSON serialization,
//! existing-key updates never scan remaining entries (since resource and origin
//! identifiers are immutable parts of the entry key), and removing or hiding
//! any entry can never increase the budgeted upper bound (so the actual encoded
//! roster and baseline always stay within the admitted `max_frame_bytes` budget
//! even if a shorter dominant resource disappears and promotes a longer
//! resource identifier).

use std::collections::{BTreeMap, HashMap};

use ruthere::{
    Activity, Availability, Expiry, FacetChange, InMemoryStore, PresenceAddress, PresenceFacet,
    PresenceSnapshot, PresenceUpdate, SchemaEntryKey, Timestamp, Visibility,
};
use ruthere_wire::v1::{
    ViewToken, WatchPosition, WireBaseline, WireBuiltinFacet, WireDeltaBatch, WireExpiry,
    WireFacet, WireSnapshot, WireSubjectSummary, WireTimestamp, WireUpdate, WireWatchEvent,
};
use ruthere_wire::{ClockDomain, WireLimits};

use crate::protocol::{RpcResponse, encoded_envelope_len};
use crate::schema::{NetSchema, PrincipalId, ResourceId, RoomId};

/// Per-entry cached worst-case wire budget.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EntryBudget {
    worst_snap_bytes: usize,
    resource_json_bytes: usize,
    origin_json_bytes: usize,
}

/// Prepared admission delta returned by [`AdmissionTracker::check_publish`] and
/// committed via [`AdmissionTracker::commit_publish`] after `WatchHost::receive`
/// succeeds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AdmissionPlan {
    /// Entry is unchanged structurally and in worst-case byte size (for
    /// example, a pure liveness heartbeat or an ignored stale update).
    NoChange,
    /// Commit a new or updated [`EntryBudget`] for `key`.
    Upsert {
        key: SchemaEntryKey<NetSchema>,
        budget: EntryBudget,
    },
}

#[derive(Clone, Debug, Default)]
struct SubjectRoomBudget {
    entries: HashMap<SchemaEntryKey<NetSchema>, EntryBudget>,
    sum_worst_snap_bytes: usize,
    resource_len_counts: BTreeMap<usize, usize>,
    origin_len_counts: BTreeMap<usize, usize>,
    subject_json_bytes: usize,
    room_json_bytes: usize,
}

impl SubjectRoomBudget {
    fn max_resource_json_bytes(&self) -> usize {
        self.resource_len_counts
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
    }

    fn max_origin_json_bytes(&self) -> usize {
        self.origin_len_counts
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
    }

    fn worst_summary_bytes(&self, summary_fixed_bytes: usize) -> usize {
        if self.entries.is_empty() {
            return 0;
        }
        summary_fixed_bytes
            .saturating_add(self.subject_json_bytes)
            .saturating_add(self.room_json_bytes)
            .saturating_add(self.max_resource_json_bytes())
            .saturating_add(self.max_origin_json_bytes())
            .saturating_add(self.sum_worst_snap_bytes)
            .saturating_add(self.entries.len().saturating_sub(1))
    }

    fn projected_summary_bytes(
        &self,
        summary_fixed_bytes: usize,
        key: &SchemaEntryKey<NetSchema>,
        new_budget: EntryBudget,
        subject: &PrincipalId,
        room: &RoomId,
    ) -> Result<(usize, usize), String> {
        let existing = self.entries.get(key).copied();
        let new_count = self.entries.len() + usize::from(existing.is_none());
        let old_snap = existing.map_or(0, |b| b.worst_snap_bytes);
        let new_sum_snap = self
            .sum_worst_snap_bytes
            .saturating_sub(old_snap)
            .saturating_add(new_budget.worst_snap_bytes);
        let new_max_res = self
            .max_resource_json_bytes()
            .max(new_budget.resource_json_bytes);
        let new_max_origin = self
            .max_origin_json_bytes()
            .max(new_budget.origin_json_bytes);

        let subject_json_bytes = if self.entries.is_empty() {
            json_len(subject)?
        } else {
            self.subject_json_bytes
        };
        let room_json_bytes = if self.entries.is_empty() {
            json_len(room)?
        } else {
            self.room_json_bytes
        };

        let bytes = summary_fixed_bytes
            .saturating_add(subject_json_bytes)
            .saturating_add(room_json_bytes)
            .saturating_add(new_max_res)
            .saturating_add(new_max_origin)
            .saturating_add(new_sum_snap)
            .saturating_add(new_count.saturating_sub(1));
        Ok((new_count, bytes))
    }

    fn record_lengths(&mut self, budget: EntryBudget) {
        *self
            .resource_len_counts
            .entry(budget.resource_json_bytes)
            .or_insert(0) += 1;
        *self
            .origin_len_counts
            .entry(budget.origin_json_bytes)
            .or_insert(0) += 1;
    }

    fn remove_lengths(&mut self, budget: EntryBudget) {
        decrement_count(&mut self.resource_len_counts, budget.resource_json_bytes);
        decrement_count(&mut self.origin_len_counts, budget.origin_json_bytes);
    }
}

fn decrement_count(counts: &mut BTreeMap<usize, usize>, len: usize) {
    if let Some(count) = counts.get_mut(&len) {
        if *count <= 1 {
            counts.remove(&len);
        } else {
            *count -= 1;
        }
    }
}

#[derive(Clone, Debug, Default)]
struct RoomBudget {
    subjects: BTreeMap<PrincipalId, SubjectRoomBudget>,
    sum_worst_summary_bytes: usize,
}

impl RoomBudget {
    fn projected_roster_bytes(
        &self,
        roster_envelope_overhead: usize,
        summary_fixed_bytes: usize,
        subject: &PrincipalId,
        new_subject_bytes: usize,
    ) -> usize {
        let (old_subject_bytes, added_subject) = match self.subjects.get(subject) {
            Some(existing) if !existing.entries.is_empty() => {
                (existing.worst_summary_bytes(summary_fixed_bytes), 0)
            }
            _ => (0, 1),
        };
        let new_subject_count = self.subjects.len() + added_subject;
        let new_sum_summaries = self
            .sum_worst_summary_bytes
            .saturating_sub(old_subject_bytes)
            .saturating_add(new_subject_bytes);
        roster_envelope_overhead
            .saturating_add(new_sum_summaries)
            .saturating_add(new_subject_count.saturating_sub(1))
    }
}

/// Incremental bounded-admission tracker synchronized with `WatchHost`.
#[derive(Clone, Debug)]
pub(crate) struct AdmissionTracker {
    clock_domain: ClockDomain,
    limits: WireLimits,
    max_frame_bytes: usize,
    baseline_envelope_overhead: usize,
    roster_envelope_overhead: usize,
    summary_fixed_bytes: usize,
    total_entries: usize,
    total_worst_snap_bytes: usize,
    rooms: BTreeMap<RoomId, RoomBudget>,
}

impl AdmissionTracker {
    /// Creates an empty tracker calibrated to `clock_domain`, `limits`, and
    /// `max_frame_bytes`.
    #[must_use]
    pub(crate) fn new(
        clock_domain: ClockDomain,
        limits: WireLimits,
        max_frame_bytes: usize,
    ) -> Self {
        let worst_pos = WatchPosition::new(u64::MAX, ViewToken::new(u64::MAX), u64::MAX);
        let empty_baseline = WireWatchEvent::<NetSchema>::Baseline(WireBaseline::from_canonical(
            u64::MAX,
            worst_pos,
            clock_domain,
            &[],
        ));
        let baseline_envelope_overhead =
            encoded_envelope_len(&empty_baseline).expect("empty baseline serializes");

        let empty_roster = RpcResponse::Roster {
            observed_at: u64::MAX,
            entries: Vec::new(),
        };
        let roster_envelope_overhead =
            encoded_envelope_len(&empty_roster).expect("empty roster serializes");

        // Calibrate exact fixed JSON overhead for one `WireSubjectSummary` with
        // worst-case numeric timestamps and longest built-in enum variants.
        let mut cal_store = InMemoryStore::<NetSchema>::new();
        let _ = cal_store.publish(
            PresenceUpdate::<NetSchema>::new(
                PresenceAddress::new(
                    PrincipalId::new(""),
                    RoomId::new(""),
                    Some(ResourceId::new("")),
                ),
                PrincipalId::new(""),
                Visibility::Public,
                Timestamp::new(u64::MAX),
                Expiry::Never,
            )
            .set_availability(Availability::Available)
            .set_activity(Activity::Custom(u16::MAX))
            .set_last_seen(Timestamp::new(u64::MAX)),
        );
        let template_summary = cal_store
            .subject_summary_in_context(&PrincipalId::new(""), &RoomId::new(""))
            .expect("calibration summary exists");
        let mut wire_template = WireSubjectSummary::from_canonical(&template_summary);
        wire_template.resources.clear();
        let template_len = serde_json::to_vec(&wire_template)
            .expect("template summary serializes")
            .len();
        // Subtract the 4 empty JSON string literals `""` (2 bytes each) for
        // `subject`, `context`, `dominant_resource`'s inner string, and
        // `dominant_origin`.
        let summary_fixed_bytes = template_len.saturating_sub(8);

        Self {
            clock_domain,
            limits,
            max_frame_bytes,
            baseline_envelope_overhead,
            roster_envelope_overhead,
            summary_fixed_bytes,
            total_entries: 0,
            total_worst_snap_bytes: 0,
            rooms: BTreeMap::new(),
        }
    }

    /// Validates whether accepting `update` for `key` (given its optional
    /// current materialized `existing` snapshot) preserves all structural
    /// `WireLimits` and worst-case `max_frame_bytes` invariants.
    ///
    /// Pure liveness heartbeats on an existing entry complete in O(1) with zero
    /// JSON serialization.
    pub(crate) fn check_publish(
        &self,
        key: &SchemaEntryKey<NetSchema>,
        existing: Option<&PresenceSnapshot<NetSchema>>,
        update: &PresenceUpdate<NetSchema>,
    ) -> Result<AdmissionPlan, String> {
        // Stale observations never mutate the store or extend leases.
        if let Some(prev) = existing
            && update.observed_at < prev.observed_at
        {
            return Ok(AdmissionPlan::NoChange);
        }

        // Fast O(1) path for pure liveness heartbeats: no facet mutations and
        // unchanged visibility mean structural counts and worst-case byte
        // bounds (which already budget `u64::MAX` timestamps) cannot grow.
        if let Some(prev) = existing
            && update.changes.is_empty()
            && update.visibility == prev.visibility
        {
            return Ok(AdmissionPlan::NoChange);
        }

        // 1. Validate incoming sparse update against `max_changes_per_update`.
        let wire_update = WireUpdate::from_canonical(update);
        wire_update
            .validate(&self.limits)
            .map_err(|err| err.to_string())?;

        // 2. Materialize the single target post-update snapshot in O(facets).
        let post_snap = materialize_post_snapshot(existing, update);
        let wire_snap = WireSnapshot::from_canonical(&post_snap);
        wire_snap
            .validate(&self.limits)
            .map_err(|err| err.to_string())?;

        // 3. Measure single-entry worst-case snapshot bytes (with u64::MAX
        // timestamps so future heartbeats can never grow it).
        let worst_wire_snap = worst_case_wire_snapshot(wire_snap);
        let worst_snap_bytes = serde_json::to_vec(&worst_wire_snap)
            .map_err(|err| err.to_string())?
            .len();
        let resource_json_bytes = match &key.address.resource {
            Some(res) => json_len(res)?,
            None => 0,
        };
        let origin_json_bytes = json_len(&key.origin)?;
        let new_budget = EntryBudget {
            worst_snap_bytes,
            resource_json_bytes,
            origin_json_bytes,
        };

        // 4. Verify single-change Published and Revealed delta frame budgets.
        let worst_pos = WatchPosition::new(u64::MAX, ViewToken::new(u64::MAX), u64::MAX);
        let pub_change = ruthere::StoreChange {
            sequence: u64::MAX,
            kind: ruthere::StoreChangeKind::Published(update.clone()),
        };
        let pub_delta = WireWatchEvent::Delta(WireDeltaBatch::from_canonical(
            u64::MAX,
            worst_pos,
            worst_pos,
            &[pub_change],
        ));
        check_frame_budget("publish delta", &pub_delta, self.max_frame_bytes)?;

        let mut worst_rev_snap = post_snap;
        worst_rev_snap.observed_at = Timestamp::new(u64::MAX);
        worst_rev_snap.expiry = Expiry::At(Timestamp::new(u64::MAX));
        let rev_change = ruthere::StoreChange {
            sequence: u64::MAX,
            kind: ruthere::StoreChangeKind::Revealed(worst_rev_snap),
        };
        let rev_delta = WireWatchEvent::Delta(WireDeltaBatch::from_canonical(
            u64::MAX,
            worst_pos,
            worst_pos,
            &[rev_change],
        ));
        check_frame_budget("reveal delta", &rev_delta, self.max_frame_bytes)?;

        // 5. Verify full-store baseline structural count and worst-case frame size.
        let existing_budget = self.lookup_entry(key);
        let new_total_entries = self.total_entries + usize::from(existing_budget.is_none());
        if new_total_entries > self.limits.max_snapshots_per_baseline {
            return Err(format!(
                "baseline snapshot count ({new_total_entries}) would exceed max_snapshots_per_baseline ({})",
                self.limits.max_snapshots_per_baseline
            ));
        }
        let old_snap_bytes = existing_budget.map_or(0, |b| b.worst_snap_bytes);
        let new_total_snap_bytes = self
            .total_worst_snap_bytes
            .saturating_sub(old_snap_bytes)
            .saturating_add(new_budget.worst_snap_bytes);
        let worst_baseline_bytes = self
            .baseline_envelope_overhead
            .saturating_add(new_total_snap_bytes)
            .saturating_add(new_total_entries.saturating_sub(1));
        if worst_baseline_bytes > self.max_frame_bytes {
            return Err(format!(
                "resulting baseline ({worst_baseline_bytes} bytes worst-case) would exceed max_frame_bytes ({} bytes)",
                self.max_frame_bytes
            ));
        }

        // 6. Verify per-(room, subject) `max_snapshots_per_summary` AND
        // dominance-invariant worst-case room roster frame size.
        let room = &key.address.context;
        let subject = &key.address.subject;
        let (new_summary_count, new_summary_bytes) = self
            .rooms
            .get(room)
            .and_then(|r| r.subjects.get(subject))
            .map_or_else(
                || {
                    SubjectRoomBudget::default().projected_summary_bytes(
                        self.summary_fixed_bytes,
                        key,
                        new_budget,
                        subject,
                        room,
                    )
                },
                |sub| {
                    sub.projected_summary_bytes(
                        self.summary_fixed_bytes,
                        key,
                        new_budget,
                        subject,
                        room,
                    )
                },
            )?;

        if new_summary_count > self.limits.max_snapshots_per_summary {
            return Err(format!(
                "subject summary resource count ({new_summary_count}) would exceed max_snapshots_per_summary ({})",
                self.limits.max_snapshots_per_summary
            ));
        }

        let worst_roster_bytes = self.rooms.get(room).map_or_else(
            || {
                self.roster_envelope_overhead
                    .saturating_add(new_summary_bytes)
            },
            |room_budget| {
                room_budget.projected_roster_bytes(
                    self.roster_envelope_overhead,
                    self.summary_fixed_bytes,
                    subject,
                    new_summary_bytes,
                )
            },
        );
        if worst_roster_bytes > self.max_frame_bytes {
            return Err(format!(
                "resulting room roster ({worst_roster_bytes} bytes worst-case) would exceed max_frame_bytes ({} bytes)",
                self.max_frame_bytes
            ));
        }

        let _ = self.clock_domain;
        Ok(AdmissionPlan::Upsert {
            key: key.clone(),
            budget: new_budget,
        })
    }

    /// Commits a previously validated [`AdmissionPlan`] after the live store
    /// accepted the update.
    pub(crate) fn commit_publish(&mut self, plan: AdmissionPlan) {
        let AdmissionPlan::Upsert { key, budget } = plan else {
            return;
        };
        let room_id = key.address.context.clone();
        let subject_id = key.address.subject.clone();

        let room = self.rooms.entry(room_id.clone()).or_default();
        let sub = room.subjects.entry(subject_id.clone()).or_default();

        let old_summary_bytes = sub.worst_summary_bytes(self.summary_fixed_bytes);
        if sub.entries.is_empty() {
            sub.subject_json_bytes = json_len(&subject_id).expect("principal serializes");
            sub.room_json_bytes = json_len(&room_id).expect("room serializes");
        }

        let prev = sub.entries.insert(key, budget);
        match prev {
            Some(old) => {
                // Resource and origin identifiers are immutable parts of the
                // entry key, so length multisets never need updating here.
                self.total_worst_snap_bytes = self
                    .total_worst_snap_bytes
                    .saturating_sub(old.worst_snap_bytes)
                    .saturating_add(budget.worst_snap_bytes);
                sub.sum_worst_snap_bytes = sub
                    .sum_worst_snap_bytes
                    .saturating_sub(old.worst_snap_bytes)
                    .saturating_add(budget.worst_snap_bytes);
            }
            None => {
                self.total_entries += 1;
                self.total_worst_snap_bytes = self
                    .total_worst_snap_bytes
                    .saturating_add(budget.worst_snap_bytes);
                sub.sum_worst_snap_bytes = sub
                    .sum_worst_snap_bytes
                    .saturating_add(budget.worst_snap_bytes);
                sub.record_lengths(budget);
            }
        }

        let new_summary_bytes = sub.worst_summary_bytes(self.summary_fixed_bytes);
        room.sum_worst_summary_bytes = room
            .sum_worst_summary_bytes
            .saturating_sub(old_summary_bytes)
            .saturating_add(new_summary_bytes);
    }

    /// Removes a retracted or expired entry from admission accounting using
    /// counted length multisets (no linear scan over remaining entries).
    pub(crate) fn remove(&mut self, key: &SchemaEntryKey<NetSchema>) {
        let room_id = &key.address.context;
        let subject_id = &key.address.subject;

        let Some(room) = self.rooms.get_mut(room_id) else {
            return;
        };
        let Some(sub) = room.subjects.get_mut(subject_id) else {
            return;
        };
        let old_summary_bytes = sub.worst_summary_bytes(self.summary_fixed_bytes);
        let Some(removed) = sub.entries.remove(key) else {
            return;
        };

        self.total_entries = self.total_entries.saturating_sub(1);
        self.total_worst_snap_bytes = self
            .total_worst_snap_bytes
            .saturating_sub(removed.worst_snap_bytes);
        sub.sum_worst_snap_bytes = sub
            .sum_worst_snap_bytes
            .saturating_sub(removed.worst_snap_bytes);
        sub.remove_lengths(removed);

        if sub.entries.is_empty() {
            room.sum_worst_summary_bytes = room
                .sum_worst_summary_bytes
                .saturating_sub(old_summary_bytes);
            room.subjects.remove(subject_id);
            if room.subjects.is_empty() {
                self.rooms.remove(room_id);
            }
        } else {
            let new_summary_bytes = sub.worst_summary_bytes(self.summary_fixed_bytes);
            room.sum_worst_summary_bytes = room
                .sum_worst_summary_bytes
                .saturating_sub(old_summary_bytes)
                .saturating_add(new_summary_bytes);
        }
    }

    fn lookup_entry(&self, key: &SchemaEntryKey<NetSchema>) -> Option<EntryBudget> {
        self.rooms
            .get(&key.address.context)?
            .subjects
            .get(&key.address.subject)?
            .entries
            .get(key)
            .copied()
    }
}

/// Applies `update` to `existing` (or a fresh snapshot) without touching the
/// live store.
fn materialize_post_snapshot(
    existing: Option<&PresenceSnapshot<NetSchema>>,
    update: &PresenceUpdate<NetSchema>,
) -> PresenceSnapshot<NetSchema> {
    let mut facets: Vec<PresenceFacet<crate::schema::StatusFacet>> =
        existing.map_or_else(Vec::new, |prev| prev.facets.clone());

    for change in &update.changes {
        match change {
            FacetChange::Set(facet) => {
                let kind = facet.kind();
                facets.retain(|current| current.kind() != kind);
                facets.push(facet.clone());
            }
            FacetChange::Clear(kind) => {
                facets.retain(|current| current.kind() != *kind);
            }
        }
    }

    let (address, origin, visibility) = existing.map_or_else(
        || {
            (
                update.address.clone(),
                update.origin.clone(),
                update.visibility.clone(),
            )
        },
        |prev| {
            let vis = if prev.visibility == update.visibility {
                prev.visibility.clone()
            } else {
                update.visibility.clone()
            };
            (prev.address.clone(), prev.origin.clone(), vis)
        },
    );

    PresenceSnapshot::new(
        address,
        origin,
        visibility,
        update.observed_at,
        update.expiry,
    )
    .with_facets(facets)
}

/// Replaces timestamp/expiry fields on a [`WireSnapshot`] with `u64::MAX` so
/// its serialized JSON byte length is an exact upper bound across future
/// heartbeats and clock advances.
fn worst_case_wire_snapshot(mut wire: WireSnapshot<NetSchema>) -> WireSnapshot<NetSchema> {
    let max_ts = WireTimestamp::new(u64::MAX);
    wire.observed_at = max_ts;
    wire.expiry = WireExpiry::At(max_ts);
    for facet in &mut wire.facets {
        if let WireFacet::Builtin(WireBuiltinFacet::LastSeen(ts)) = facet {
            *ts = max_ts;
        }
    }
    wire
}

fn json_len<T: serde::Serialize>(value: &T) -> Result<usize, String> {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .map_err(|err| err.to_string())
}

fn check_frame_budget<T: serde::Serialize>(
    kind: &str,
    payload: &T,
    max_frame_bytes: usize,
) -> Result<(), String> {
    let encoded_len = encoded_envelope_len(payload).map_err(|err| err.to_string())?;
    if encoded_len > max_frame_bytes {
        return Err(format!(
            "resulting {kind} ({encoded_len} bytes) would exceed max_frame_bytes ({max_frame_bytes} bytes)"
        ));
    }
    Ok(())
}
