// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt::{self, Debug};

use hashbrown::HashMap;
use ruthere_core::{Activity, Availability, PresenceSchema, PresenceSnapshot, Timestamp};

/// Policy used to project raw per-resource [`PresenceSnapshot`]s into a
/// subject-level [`SubjectPresenceSummary`].
///
/// Pass a policy to `*_with_policy` summary methods on
/// [`InMemoryStore`](crate::InMemoryStore) (or use [`DefaultSubjectProjectionPolicy`] via the
/// default summary methods). Policies receive full [`PresenceSnapshot`] values
/// so callers can weigh built-in facets, application-defined
/// [`ruthere_core::ExtensionFacet`] values, asserting origins, resource
/// identities, and recency together.
///
/// When a comparator returns [`Ordering::Equal`], [`InMemoryStore`](crate::InMemoryStore)
/// breaks ties deterministically by each entry's last recorded semantic
/// sequence. Neither coalesced [`PublishOutcome::Refreshed`](crate::PublishOutcome::Refreshed)
/// heartbeats nor refreshes recorded with
/// [`RefreshPolicy::Record`](crate::RefreshPolicy::Record) advance that sequence.
/// Because store-local sequencing is intentionally kept out of
/// `ruthere_core::PresenceSnapshot`, the store is authoritative for projections
/// whose policies rely on that tie-breaker. Callers that need independent
/// client-side reconstruction from plain snapshots alone should supply a custom
/// policy defining a total order over [`PresenceSnapshot`] fields.
///
/// # Example
///
/// ```
/// use core::cmp::Ordering;
/// use ruthere::{
///     DefaultSubjectProjectionPolicy, PresenceSchema, PresenceSnapshot, SubjectProjectionPolicy,
/// };
///
/// // Prefer supervisor-originated observations before falling back to built-in ranks.
/// struct SupervisorFirst;
///
/// impl<Sc> SubjectProjectionPolicy<Sc> for SupervisorFirst
/// where
///     Sc: PresenceSchema<Origin = &'static str>,
/// {
///     fn compare_dominance(
///         &self,
///         left: &PresenceSnapshot<Sc>,
///         right: &PresenceSnapshot<Sc>,
///     ) -> Ordering {
///         let left_sup = left.origin == "supervisor";
///         let right_sup = right.origin == "supervisor";
///         left_sup
///             .cmp(&right_sup)
///             .then_with(|| DefaultSubjectProjectionPolicy.compare_dominance(left, right))
///     }
/// }
/// ```
pub trait SubjectProjectionPolicy<Sc>
where
    Sc: PresenceSchema,
{
    /// Compares two snapshots for headline dominance within one subject and
    /// context.
    ///
    /// Returning [`Ordering::Greater`] indicates that `left` should dominate
    /// `right`.
    #[must_use]
    fn compare_dominance(
        &self,
        left: &PresenceSnapshot<Sc>,
        right: &PresenceSnapshot<Sc>,
    ) -> Ordering;

    /// Compares two snapshots when picking a fallback [`Availability`] if the
    /// dominant snapshot does not assert one.
    ///
    /// Defaults to [`Self::compare_dominance`].
    #[must_use]
    fn compare_availability(
        &self,
        left: &PresenceSnapshot<Sc>,
        right: &PresenceSnapshot<Sc>,
    ) -> Ordering {
        self.compare_dominance(left, right)
    }

    /// Compares two snapshots when picking a fallback [`Activity`] if the
    /// dominant snapshot does not assert one.
    ///
    /// Defaults to [`Self::compare_dominance`].
    #[must_use]
    fn compare_activity(
        &self,
        left: &PresenceSnapshot<Sc>,
        right: &PresenceSnapshot<Sc>,
    ) -> Ordering {
        self.compare_dominance(left, right)
    }
}

/// Default subject-level projection policy for common presence UIs.
///
/// The default policy prefers active work over passive observation and prefers
/// more specific availability over weaker signals. Ties in built-in ranks
/// return [`Ordering::Equal`] so the store breaks ties by each entry's last
/// recorded semantic sequence rather than liveness timestamps.
///
/// # Projection Freshness & Authority Contract
///
/// Because `DefaultSubjectProjectionPolicy` does not depend on liveness-only
/// fields (`observed_at` or `last_seen`), the projected headline
/// (`dominant_resource`, `dominant_origin`, `availability`, `activity`) stays
/// stable across heartbeats under either [`RefreshPolicy`](crate::RefreshPolicy),
/// including when entries tie on [`Activity::Custom`] or identical built-in
/// ranks. Incremental watchers that rebuild summaries only on recorded store
/// changes will therefore never miss a default headline change.
///
/// Because ties are broken by private store-local recorded sequences that are
/// not carried on [`PresenceSnapshot`], consumers that need matching default
/// projections must query projected summaries from the authoritative
/// [`InMemoryStore`](crate::InMemoryStore) rather than independently projecting plain
/// snapshots.
///
/// Custom policies can compose with [`Self::activity_rank`] and
/// [`Self::availability_rank`] when layering domain-specific extension facets
/// or origin authority rules on top of the built-in ordering.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultSubjectProjectionPolicy;

impl DefaultSubjectProjectionPolicy {
    /// Returns the default relative dominance rank for a built-in [`Activity`].
    #[must_use]
    pub const fn activity_rank(value: Option<Activity>) -> u8 {
        match value {
            Some(Activity::Editing) => 7,
            Some(Activity::Presenting) => 6,
            Some(Activity::Acting) => 5,
            Some(Activity::Navigating) => 4,
            Some(Activity::Observing) => 3,
            Some(Activity::Idle) => 2,
            Some(Activity::Custom(..)) => 1,
            None => 0,
        }
    }

    /// Returns the default relative dominance rank for a built-in
    /// [`Availability`].
    #[must_use]
    pub const fn availability_rank(value: Option<Availability>) -> u8 {
        match value {
            Some(Availability::Busy) => 5,
            Some(Availability::Available) => 4,
            Some(Availability::Away) => 3,
            Some(Availability::Unknown) => 2,
            Some(Availability::Offline) => 1,
            None => 0,
        }
    }
}

impl<Sc> SubjectProjectionPolicy<Sc> for DefaultSubjectProjectionPolicy
where
    Sc: PresenceSchema,
{
    fn compare_dominance(
        &self,
        left: &PresenceSnapshot<Sc>,
        right: &PresenceSnapshot<Sc>,
    ) -> Ordering {
        Self::activity_rank(left.activity())
            .cmp(&Self::activity_rank(right.activity()))
            .then_with(|| {
                Self::availability_rank(left.availability())
                    .cmp(&Self::availability_rank(right.availability()))
            })
    }

    fn compare_availability(
        &self,
        left: &PresenceSnapshot<Sc>,
        right: &PresenceSnapshot<Sc>,
    ) -> Ordering {
        Self::availability_rank(left.availability())
            .cmp(&Self::availability_rank(right.availability()))
    }

    fn compare_activity(
        &self,
        left: &PresenceSnapshot<Sc>,
        right: &PresenceSnapshot<Sc>,
    ) -> Ordering {
        Self::activity_rank(left.activity()).cmp(&Self::activity_rank(right.activity()))
    }
}

/// A derived subject-level presence summary for one `(subject, context)` pair.
///
/// Use [`InMemoryStore`](crate::InMemoryStore) methods
/// [`subject_summary_in_context`](crate::InMemoryStore::subject_summary_in_context),
/// [`subject_summaries_in_context`](crate::InMemoryStore::subject_summaries_in_context),
/// [`subject_summaries_for_subject`](crate::InMemoryStore::subject_summaries_for_subject)
/// or their `*_visible` and `*_with_policy` counterparts.
///
/// This keeps the calm headline fields most callers want while preserving all
/// contributing [`PresenceSnapshot`]s in [`Self::resources`] for UI drill-down.
/// Use [`Self::dominant_snapshot`] to locate the exact snapshot that won
/// dominance (matching both [`Self::dominant_origin`] and
/// [`Self::dominant_resource`]).
///
/// Under [`DefaultSubjectProjectionPolicy`], the headline fields
/// (`dominant_resource`, `dominant_origin`, `availability`, `activity`) only
/// change on recorded store mutations; `observed_at` and `last_seen` reflect
/// the latest liveness timestamps across contributing resources when queried.
pub struct SubjectPresenceSummary<Sc>
where
    Sc: PresenceSchema,
{
    /// The subject represented by the summary.
    pub subject: Sc::Subject,
    /// The context where the summary is meaningful.
    pub context: Sc::Context,
    /// The resource that dominates the summary headline under the chosen policy.
    pub dominant_resource: Option<Sc::Resource>,
    /// The origin that dominates the summary headline under the chosen policy.
    pub dominant_origin: Sc::Origin,
    /// The most recent observation time across all contributing resources.
    pub observed_at: Timestamp,
    /// The projected availability.
    pub availability: Option<Availability>,
    /// The projected activity.
    pub activity: Option<Activity>,
    /// The most recent explicit last-seen timestamp across all contributing
    /// resources.
    pub last_seen: Option<Timestamp>,
    /// The underlying resource snapshots that contributed to the summary.
    pub resources: Vec<PresenceSnapshot<Sc>>,
}

impl<Sc> SubjectPresenceSummary<Sc>
where
    Sc: PresenceSchema,
{
    /// Returns the snapshot in [`Self::resources`] that won headline dominance
    /// under the projection policy, if present.
    ///
    /// Matches both [`Self::dominant_origin`] and [`Self::dominant_resource`],
    /// which uniquely identifies one entry in store-produced summaries where
    /// every resource snapshot shares the same `(subject, context)`.
    #[must_use]
    pub fn dominant_snapshot(&self) -> Option<&PresenceSnapshot<Sc>> {
        self.resources.iter().find(|snapshot| {
            snapshot.origin == self.dominant_origin
                && snapshot.address.resource == self.dominant_resource
        })
    }
}

impl<Sc> Clone for SubjectPresenceSummary<Sc>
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
        }
    }
}

impl<Sc> Debug for SubjectPresenceSummary<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubjectPresenceSummary")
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

impl<Sc> PartialEq for SubjectPresenceSummary<Sc>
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

impl<Sc> Eq for SubjectPresenceSummary<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
    Sc::Extension: Eq,
{
}

pub(crate) struct SequencedSnapshot<Sc>
where
    Sc: PresenceSchema,
{
    pub(crate) recorded_sequence: u64,
    pub(crate) snapshot: PresenceSnapshot<Sc>,
}

pub(crate) struct SubjectProjectionAccumulator<Sc>
where
    Sc: PresenceSchema,
{
    pub(crate) subject: Sc::Subject,
    pub(crate) context: Sc::Context,
    pub(crate) entries: Vec<SequencedSnapshot<Sc>>,
}

impl<Sc> SubjectProjectionAccumulator<Sc>
where
    Sc: PresenceSchema,
{
    pub(crate) fn new(entry: SequencedSnapshot<Sc>) -> Self {
        Self {
            subject: entry.snapshot.address.subject.clone(),
            context: entry.snapshot.address.context.clone(),
            entries: Vec::from([entry]),
        }
    }

    pub(crate) fn push(&mut self, entry: SequencedSnapshot<Sc>) {
        self.entries.push(entry);
    }
}

pub(crate) fn group_snapshots_by_subject<Sc>(
    snapshots: Vec<SequencedSnapshot<Sc>>,
) -> Vec<SubjectProjectionAccumulator<Sc>>
where
    Sc: PresenceSchema,
{
    let mut index_by_subject: HashMap<Sc::Subject, usize> = HashMap::new();
    let mut groups: Vec<SubjectProjectionAccumulator<Sc>> = Vec::new();

    for entry in snapshots {
        let subject = entry.snapshot.address.subject.clone();
        if let Some(&index) = index_by_subject.get(&subject) {
            groups[index].push(entry);
        } else {
            let index = groups.len();
            index_by_subject.insert(subject, index);
            groups.push(SubjectProjectionAccumulator::new(entry));
        }
    }

    groups
}

pub(crate) fn group_snapshots_by_context<Sc>(
    snapshots: Vec<SequencedSnapshot<Sc>>,
) -> Vec<SubjectProjectionAccumulator<Sc>>
where
    Sc: PresenceSchema,
{
    let mut index_by_context: HashMap<Sc::Context, usize> = HashMap::new();
    let mut groups: Vec<SubjectProjectionAccumulator<Sc>> = Vec::new();

    for entry in snapshots {
        let context = entry.snapshot.address.context.clone();
        if let Some(&index) = index_by_context.get(&context) {
            groups[index].push(entry);
        } else {
            let index = groups.len();
            index_by_context.insert(context, index);
            groups.push(SubjectProjectionAccumulator::new(entry));
        }
    }

    groups
}

pub(crate) fn group_snapshots_by_subject_and_context<Sc>(
    snapshots: Vec<SequencedSnapshot<Sc>>,
) -> Vec<SubjectProjectionAccumulator<Sc>>
where
    Sc: PresenceSchema,
{
    let mut index_by_pair: HashMap<(Sc::Subject, Sc::Context), usize> = HashMap::new();
    let mut groups: Vec<SubjectProjectionAccumulator<Sc>> = Vec::new();

    for entry in snapshots {
        let pair = (
            entry.snapshot.address.subject.clone(),
            entry.snapshot.address.context.clone(),
        );
        if let Some(&index) = index_by_pair.get(&pair) {
            groups[index].push(entry);
        } else {
            let index = groups.len();
            index_by_pair.insert(pair, index);
            groups.push(SubjectProjectionAccumulator::new(entry));
        }
    }

    groups
}

pub(crate) fn summarize_subject<Sc, P>(
    accumulator: SubjectProjectionAccumulator<Sc>,
    policy: &P,
) -> SubjectPresenceSummary<Sc>
where
    Sc: PresenceSchema,
    P: SubjectProjectionPolicy<Sc>,
{
    let dominant = &accumulator
        .entries
        .iter()
        .max_by(|left, right| {
            policy
                .compare_dominance(&left.snapshot, &right.snapshot)
                .then_with(|| left.recorded_sequence.cmp(&right.recorded_sequence))
        })
        .expect("subject projection requires at least one snapshot")
        .snapshot;
    let observed_at = accumulator
        .entries
        .iter()
        .map(|entry| entry.snapshot.observed_at)
        .max()
        .expect("subject projection requires at least one snapshot");

    let last_seen = accumulator
        .entries
        .iter()
        .filter_map(|entry| entry.snapshot.last_seen())
        .max();

    let dominant_resource = dominant.address.resource.clone();
    let dominant_origin = dominant.origin.clone();
    let availability = dominant.availability().or_else(|| {
        accumulator
            .entries
            .iter()
            .filter(|entry| entry.snapshot.availability().is_some())
            .max_by(|left, right| {
                policy
                    .compare_availability(&left.snapshot, &right.snapshot)
                    .then_with(|| left.recorded_sequence.cmp(&right.recorded_sequence))
            })
            .and_then(|entry| entry.snapshot.availability())
    });
    let activity = dominant.activity().or_else(|| {
        accumulator
            .entries
            .iter()
            .filter(|entry| entry.snapshot.activity().is_some())
            .max_by(|left, right| {
                policy
                    .compare_activity(&left.snapshot, &right.snapshot)
                    .then_with(|| left.recorded_sequence.cmp(&right.recorded_sequence))
            })
            .and_then(|entry| entry.snapshot.activity())
    });
    let resources = accumulator
        .entries
        .into_iter()
        .map(|entry| entry.snapshot)
        .collect();

    SubjectPresenceSummary {
        subject: accumulator.subject,
        context: accumulator.context,
        dominant_resource,
        dominant_origin,
        observed_at,
        availability,
        activity,
        last_seen,
        resources,
    }
}
