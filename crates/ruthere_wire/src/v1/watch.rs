// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use alloc::vec::Vec;
use core::fmt::{self, Debug};
use core::hash::{Hash, Hasher};
use core::marker::PhantomData;

use hashbrown::HashSet;
use ruthere::{
    PresenceEntryKey, RetainedGap, StoreChange, StoreChangeKind, StoreExpired, StoreHidden,
    StoreRetracted, WatchScope,
};
use ruthere_core::{PresenceSchema, PresenceSnapshot, Visibility};
use serde::{Deserialize, Serialize};

use crate::v1::{WireEntryKey, WireSchemaEntryKey, WireSnapshot, WireUpdate, WireVisibility};
use crate::{ClockDomain, WireError, WireExtension, WireLimitKind, WireLimits};

/// Portable wire representation of [`ruthere::WatchScope`].
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum WireWatchScope<S, C> {
    /// Observe changes across all subjects and contexts.
    #[default]
    All,
    /// Observe only changes belonging to one context.
    Context(C),
    /// Observe only changes belonging to one subject across all contexts.
    Subject(S),
    /// Observe only changes belonging to one subject within one context.
    SubjectInContext {
        /// Subject to observe.
        subject: S,
        /// Context to observe.
        context: C,
    },
}

impl<S, C> From<WatchScope<S, C>> for WireWatchScope<S, C> {
    fn from(value: WatchScope<S, C>) -> Self {
        match value {
            WatchScope::All => Self::All,
            WatchScope::Context(context) => Self::Context(context),
            WatchScope::Subject(subject) => Self::Subject(subject),
            WatchScope::SubjectInContext { subject, context } => {
                Self::SubjectInContext { subject, context }
            }
        }
    }
}

impl<S, C> From<WireWatchScope<S, C>> for WatchScope<S, C> {
    fn from(value: WireWatchScope<S, C>) -> Self {
        match value {
            WireWatchScope::All => Self::All,
            WireWatchScope::Context(context) => Self::Context(context),
            WireWatchScope::Subject(subject) => Self::Subject(subject),
            WireWatchScope::SubjectInContext { subject, context } => {
                Self::SubjectInContext { subject, context }
            }
        }
    }
}

impl<S: Clone, C: Clone> WireWatchScope<S, C> {
    /// Converts a borrowed canonical watch scope into its wire representation.
    #[must_use]
    pub fn from_canonical(value: &WatchScope<S, C>) -> Self {
        match value {
            WatchScope::All => Self::All,
            WatchScope::Context(context) => Self::Context(context.clone()),
            WatchScope::Subject(subject) => Self::Subject(subject.clone()),
            WatchScope::SubjectInContext { subject, context } => Self::SubjectInContext {
                subject: subject.clone(),
                context: context.clone(),
            },
        }
    }
}

/// Convenience alias for the [`WireWatchScope`] of a [`PresenceSchema`].
pub type WireSchemaWatchScope<Sc> =
    WireWatchScope<<Sc as PresenceSchema>::Subject, <Sc as PresenceSchema>::Context>;

/// Server-issued opaque token binding a watch stream to one logical
/// `(observer, scope, visibility policy revision)` view.
///
/// Issued by [`WatchHost::view_token`](crate::watch::WatchHost::view_token) and carried inside
/// [`WatchPosition::view`]. Pairing `ViewToken` with the server `epoch` and
/// store `sequence` guarantees that a disconnected client whose permissions
/// narrowed or widened—or whose scope changed—cannot silently resume a stale
/// cursor, even when no store writes occurred while disconnected.
#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct ViewToken(pub u64);

impl ViewToken {
    /// Creates a view token from its raw integer representation.
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the raw integer representation of this view token.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Restart- and policy-safe cursor position exchanged across a process
/// boundary.
///
/// Produced by [`WatchHost::position_for`](crate::watch::WatchHost::position_for),
/// [`WireBaseline::position`], and [`WireDeltaBatch::to`]; inspected on the
/// client via [`RemoteReplica::position`](crate::watch::RemoteReplica::position) and echoed back in
/// [`WireWatchRequest::Resume`]. Pairing the store's monotonic `sequence` with
/// a server-instance `epoch` and a server-issued [`ViewToken`] prevents a
/// reconnecting client from resuming across server restarts or across observer
/// scope / visibility policy changes.
#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
)]
pub struct WatchPosition {
    /// Server-assigned store instance epoch (changes on server restart).
    pub epoch: u64,
    /// Server-issued logical view identity binding this cursor to one
    /// `(observer, scope, policy revision)` view.
    pub view: ViewToken,
    /// Monotonic store sequence within `(epoch, view)`.
    pub sequence: u64,
}

impl WatchPosition {
    /// Creates a watch position from an explicit epoch, view token, and
    /// sequence.
    #[must_use]
    pub const fn new(epoch: u64, view: ViewToken, sequence: u64) -> Self {
        Self {
            epoch,
            view,
            sequence,
        }
    }
}

/// Reason a server or watcher requires a full baseline replacement rather than
/// continuing incrementally.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum ResyncReason {
    /// The client's cursor belonged to a different server epoch (for example,
    /// the server restarted).
    EpochMismatch {
        /// Epoch presented by the resuming client.
        requested_epoch: u64,
        /// Current authoritative server epoch.
        current_epoch: u64,
    },
    /// Authoritative server-reported gap: retained history no longer covers
    /// the client's requested sequence, or the requested sequence lay ahead of
    /// the server tail.
    RetainedGap {
        /// Sequence requested by the client.
        requested_since: u64,
        /// Oldest sequence still queryable on the server without resync.
        retained_floor: u64,
        /// Current sequence tail of the server store.
        last_sequence: u64,
    },
    /// Client-side sequence discontinuity detected by
    /// [`RemoteReplica`](crate::watch::RemoteReplica): an incoming [`WireDeltaBatch`] began
    /// strictly after the replica's current sequence
    /// (`received_from > expected_sequence`), indicating a missed or dropped
    /// intervening batch rather than an authoritative server compaction gap.
    SequenceDiscontinuity {
        /// Replica's last applied sequence (highest `from.sequence` that could
        /// advance contiguously).
        expected_sequence: u64,
        /// `from.sequence` carried by the incoming delta batch.
        received_from: u64,
        /// `to.sequence` carried by the incoming delta batch.
        received_to: u64,
    },
    /// The observer's watch scope or authorization/visibility policy changed,
    /// invalidating the prior incremental baseline.
    ScopeOrPolicyChanged,
    /// A bounded outbound buffer for this consumer overflowed before changes
    /// could be drained.
    SlowConsumer,
}

impl From<RetainedGap> for ResyncReason {
    fn from(gap: RetainedGap) -> Self {
        Self::RetainedGap {
            requested_since: gap.requested_since,
            retained_floor: gap.retained_floor_sequence,
            last_sequence: gap.last_sequence,
        }
    }
}

/// Portable wire representation of [`ruthere::StoreExpired`].
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "Sc::Subject: Serialize, Sc::Context: Serialize, Sc::Resource: Serialize, Sc::Origin: Serialize, Sc::Visibility: Serialize",
    deserialize = "Sc::Subject: Deserialize<'de>, Sc::Context: Deserialize<'de>, Sc::Resource: Deserialize<'de>, Sc::Origin: Deserialize<'de>, Sc::Visibility: Deserialize<'de>"
))]
pub struct WireExpired<Sc>
where
    Sc: PresenceSchema,
{
    /// Entry key removed by server-authoritative expiry.
    pub key: WireSchemaEntryKey<Sc>,
    /// Visibility label the entry carried when it expired.
    pub visibility: WireVisibility<Sc::Visibility>,
    #[serde(skip)]
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> WireExpired<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates wire expiry metadata.
    #[must_use]
    pub const fn new(
        key: WireSchemaEntryKey<Sc>,
        visibility: WireVisibility<Sc::Visibility>,
    ) -> Self {
        Self {
            key,
            visibility,
            schema: PhantomData,
        }
    }

    /// Converts canonical [`StoreExpired`] metadata into its `v1` wire form.
    #[must_use]
    pub fn from_canonical(expired: &StoreExpired<Sc>) -> Self {
        Self::new(
            WireEntryKey::from_canonical(&expired.key),
            WireVisibility::from_canonical(&expired.visibility),
        )
    }

    /// Converts this wire value into canonical [`StoreExpired`].
    #[must_use]
    pub fn into_canonical(self) -> StoreExpired<Sc> {
        StoreExpired::new(
            PresenceEntryKey::from(self.key),
            Visibility::from(self.visibility),
        )
    }
}

impl<Sc> Clone for WireExpired<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
            visibility: self.visibility.clone(),
            schema: PhantomData,
        }
    }
}

impl<Sc> Debug for WireExpired<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireExpired")
            .field("key", &self.key)
            .field("visibility", &self.visibility)
            .finish()
    }
}

impl<Sc> PartialEq for WireExpired<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.visibility == other.visibility
    }
}

impl<Sc> Eq for WireExpired<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
{
}

impl<Sc> Hash for WireExpired<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Hash,
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key.hash(state);
        self.visibility.hash(state);
    }
}

/// Portable wire representation of [`ruthere::StoreRetracted`].
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "Sc::Subject: Serialize, Sc::Context: Serialize, Sc::Resource: Serialize, Sc::Origin: Serialize, Sc::Visibility: Serialize",
    deserialize = "Sc::Subject: Deserialize<'de>, Sc::Context: Deserialize<'de>, Sc::Resource: Deserialize<'de>, Sc::Origin: Deserialize<'de>, Sc::Visibility: Deserialize<'de>"
))]
pub struct WireRetracted<Sc>
where
    Sc: PresenceSchema,
{
    /// Entry key removed explicitly via retraction.
    pub key: WireSchemaEntryKey<Sc>,
    /// Visibility label the entry carried when it was retracted.
    pub visibility: WireVisibility<Sc::Visibility>,
    #[serde(skip)]
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> WireRetracted<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates wire retraction metadata.
    #[must_use]
    pub const fn new(
        key: WireSchemaEntryKey<Sc>,
        visibility: WireVisibility<Sc::Visibility>,
    ) -> Self {
        Self {
            key,
            visibility,
            schema: PhantomData,
        }
    }

    /// Converts canonical [`StoreRetracted`] metadata into its `v1` wire form.
    #[must_use]
    pub fn from_canonical(retracted: &StoreRetracted<Sc>) -> Self {
        Self::new(
            WireEntryKey::from_canonical(&retracted.key),
            WireVisibility::from_canonical(&retracted.visibility),
        )
    }

    /// Converts this wire value into canonical [`StoreRetracted`].
    #[must_use]
    pub fn into_canonical(self) -> StoreRetracted<Sc> {
        StoreRetracted::new(
            PresenceEntryKey::from(self.key),
            Visibility::from(self.visibility),
        )
    }
}

impl<Sc> Clone for WireRetracted<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
            visibility: self.visibility.clone(),
            schema: PhantomData,
        }
    }
}

impl<Sc> Debug for WireRetracted<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireRetracted")
            .field("key", &self.key)
            .field("visibility", &self.visibility)
            .finish()
    }
}

impl<Sc> PartialEq for WireRetracted<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.visibility == other.visibility
    }
}

impl<Sc> Eq for WireRetracted<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
{
}

impl<Sc> Hash for WireRetracted<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Hash,
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key.hash(state);
        self.visibility.hash(state);
    }
}

/// Portable wire representation of [`ruthere::StoreHidden`].
///
/// Instructs an incremental watcher to drop the referenced entry without
/// revealing the entry's new visibility label or updated facets.
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "Sc::Subject: Serialize, Sc::Context: Serialize, Sc::Resource: Serialize, Sc::Origin: Serialize, Sc::Visibility: Serialize",
    deserialize = "Sc::Subject: Deserialize<'de>, Sc::Context: Deserialize<'de>, Sc::Resource: Deserialize<'de>, Sc::Origin: Deserialize<'de>, Sc::Visibility: Deserialize<'de>"
))]
pub struct WireHidden<Sc>
where
    Sc: PresenceSchema,
{
    /// Entry key that left the observer's visible set.
    pub key: WireSchemaEntryKey<Sc>,
    /// Visibility label the entry had immediately before leaving the visible
    /// set.
    pub previous_visibility: WireVisibility<Sc::Visibility>,
    #[serde(skip)]
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> WireHidden<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates wire visibility-loss metadata.
    #[must_use]
    pub const fn new(
        key: WireSchemaEntryKey<Sc>,
        previous_visibility: WireVisibility<Sc::Visibility>,
    ) -> Self {
        Self {
            key,
            previous_visibility,
            schema: PhantomData,
        }
    }

    /// Converts canonical [`StoreHidden`] metadata into its `v1` wire form.
    #[must_use]
    pub fn from_canonical(hidden: &StoreHidden<Sc>) -> Self {
        Self::new(
            WireEntryKey::from_canonical(&hidden.key),
            WireVisibility::from_canonical(&hidden.previous_visibility),
        )
    }

    /// Converts this wire value into canonical [`StoreHidden`].
    #[must_use]
    pub fn into_canonical(self) -> StoreHidden<Sc> {
        StoreHidden::new(
            PresenceEntryKey::from(self.key),
            Visibility::from(self.previous_visibility),
        )
    }
}

impl<Sc> Clone for WireHidden<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
            previous_visibility: self.previous_visibility.clone(),
            schema: PhantomData,
        }
    }
}

impl<Sc> Debug for WireHidden<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireHidden")
            .field("key", &self.key)
            .field("previous_visibility", &self.previous_visibility)
            .finish()
    }
}

impl<Sc> PartialEq for WireHidden<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.previous_visibility == other.previous_visibility
    }
}

impl<Sc> Eq for WireHidden<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
{
}

impl<Sc> Hash for WireHidden<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Hash,
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key.hash(state);
        self.previous_visibility.hash(state);
    }
}

/// Portable wire representation of [`ruthere::StoreChangeKind`].
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "Sc::Subject: Serialize, Sc::Context: Serialize, Sc::Resource: Serialize, Sc::Origin: Serialize, Sc::Visibility: Serialize, Sc::Extension: WireExtension",
    deserialize = "Sc::Subject: Deserialize<'de>, Sc::Context: Deserialize<'de>, Sc::Resource: Deserialize<'de>, Sc::Origin: Deserialize<'de>, Sc::Visibility: Deserialize<'de>, Sc::Extension: WireExtension"
))]
pub enum WireChangeKind<Sc>
where
    Sc: PresenceSchema,
{
    /// A published presence update that created an entry or changed its
    /// semantic state.
    Published(WireUpdate<Sc>),
    /// An entry removed by server-authoritative expiry.
    Expired(WireExpired<Sc>),
    /// An entry removed explicitly via retraction.
    Retracted(WireRetracted<Sc>),
    /// Redacted notification that an entry became non-visible to this observer.
    Hidden(WireHidden<Sc>),
    /// Full materialized snapshot emitted when an existing entry became visible
    /// to this observer.
    Revealed(WireSnapshot<Sc>),
}

impl<Sc> WireChangeKind<Sc>
where
    Sc: PresenceSchema,
{
    /// Converts a canonical [`StoreChangeKind`] into its `v1` wire form.
    #[must_use]
    pub fn from_canonical(kind: &StoreChangeKind<Sc>) -> Self {
        match kind {
            StoreChangeKind::Published(update) => {
                Self::Published(WireUpdate::from_canonical(update))
            }
            StoreChangeKind::Expired(expired) => {
                Self::Expired(WireExpired::from_canonical(expired))
            }
            StoreChangeKind::Retracted(retracted) => {
                Self::Retracted(WireRetracted::from_canonical(retracted))
            }
            StoreChangeKind::Hidden(hidden) => Self::Hidden(WireHidden::from_canonical(hidden)),
            StoreChangeKind::Revealed(snapshot) => {
                Self::Revealed(WireSnapshot::from_canonical(snapshot))
            }
        }
    }

    /// Validates this change payload against `limits` without consuming it.
    pub fn validate(&self, limits: &WireLimits) -> Result<(), WireError> {
        match self {
            Self::Published(update) => update.validate(limits),
            Self::Expired(..) | Self::Retracted(..) | Self::Hidden(..) => Ok(()),
            Self::Revealed(snapshot) => snapshot.validate(limits),
        }
    }

    /// Validates this change payload against `limits` and converts it into a
    /// canonical [`StoreChangeKind`].
    pub fn try_into_canonical(self, limits: &WireLimits) -> Result<StoreChangeKind<Sc>, WireError> {
        match self {
            Self::Published(update) => Ok(StoreChangeKind::Published(
                update.try_into_canonical(limits)?,
            )),
            Self::Expired(expired) => Ok(StoreChangeKind::Expired(expired.into_canonical())),
            Self::Retracted(retracted) => {
                Ok(StoreChangeKind::Retracted(retracted.into_canonical()))
            }
            Self::Hidden(hidden) => Ok(StoreChangeKind::Hidden(hidden.into_canonical())),
            Self::Revealed(snapshot) => Ok(StoreChangeKind::Revealed(
                snapshot.try_into_canonical(limits)?,
            )),
        }
    }
}

impl<Sc> Clone for WireChangeKind<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        match self {
            Self::Published(update) => Self::Published(update.clone()),
            Self::Expired(expired) => Self::Expired(expired.clone()),
            Self::Retracted(retracted) => Self::Retracted(retracted.clone()),
            Self::Hidden(hidden) => Self::Hidden(hidden.clone()),
            Self::Revealed(snapshot) => Self::Revealed(snapshot.clone()),
        }
    }
}

impl<Sc> Debug for WireChangeKind<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Published(update) => f.debug_tuple("Published").field(update).finish(),
            Self::Expired(expired) => f.debug_tuple("Expired").field(expired).finish(),
            Self::Retracted(retracted) => f.debug_tuple("Retracted").field(retracted).finish(),
            Self::Hidden(hidden) => f.debug_tuple("Hidden").field(hidden).finish(),
            Self::Revealed(snapshot) => f.debug_tuple("Revealed").field(snapshot).finish(),
        }
    }
}

impl<Sc> PartialEq for WireChangeKind<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Published(l), Self::Published(r)) => l == r,
            (Self::Expired(l), Self::Expired(r)) => l == r,
            (Self::Retracted(l), Self::Retracted(r)) => l == r,
            (Self::Hidden(l), Self::Hidden(r)) => l == r,
            (Self::Revealed(l), Self::Revealed(r)) => l == r,
            _ => false,
        }
    }
}

impl<Sc> Eq for WireChangeKind<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
    Sc::Extension: Eq,
{
}

impl<Sc> Hash for WireChangeKind<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Hash,
    Sc::Extension: Hash,
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        core::mem::discriminant(self).hash(state);
        match self {
            Self::Published(update) => update.hash(state),
            Self::Expired(expired) => expired.hash(state),
            Self::Retracted(retracted) => retracted.hash(state),
            Self::Hidden(hidden) => hidden.hash(state),
            Self::Revealed(snapshot) => snapshot.hash(state),
        }
    }
}

/// Portable wire representation of [`ruthere::StoreChange`].
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "Sc::Subject: Serialize, Sc::Context: Serialize, Sc::Resource: Serialize, Sc::Origin: Serialize, Sc::Visibility: Serialize, Sc::Extension: WireExtension",
    deserialize = "Sc::Subject: Deserialize<'de>, Sc::Context: Deserialize<'de>, Sc::Resource: Deserialize<'de>, Sc::Origin: Deserialize<'de>, Sc::Visibility: Deserialize<'de>, Sc::Extension: WireExtension"
))]
pub struct WireChange<Sc>
where
    Sc: PresenceSchema,
{
    /// Monotonic store sequence assigned to this change within the current
    /// server epoch.
    pub sequence: u64,
    /// Kind and payload of the store change.
    pub kind: WireChangeKind<Sc>,
}

impl<Sc> WireChange<Sc>
where
    Sc: PresenceSchema,
{
    /// Converts a canonical [`StoreChange`] into its `v1` wire form.
    #[must_use]
    pub fn from_canonical(change: &StoreChange<Sc>) -> Self {
        Self {
            sequence: change.sequence,
            kind: WireChangeKind::from_canonical(&change.kind),
        }
    }

    /// Validates this change against `limits` without consuming it.
    pub fn validate(&self, limits: &WireLimits) -> Result<(), WireError> {
        self.kind.validate(limits)
    }

    /// Validates this change against `limits` and converts it into a canonical
    /// [`StoreChange`].
    pub fn try_into_canonical(self, limits: &WireLimits) -> Result<StoreChange<Sc>, WireError> {
        Ok(StoreChange {
            sequence: self.sequence,
            kind: self.kind.try_into_canonical(limits)?,
        })
    }
}

impl<Sc> Clone for WireChange<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            sequence: self.sequence,
            kind: self.kind.clone(),
        }
    }
}

impl<Sc> Debug for WireChange<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireChange")
            .field("sequence", &self.sequence)
            .field("kind", &self.kind)
            .finish()
    }
}

impl<Sc> PartialEq for WireChange<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        self.sequence == other.sequence && self.kind == other.kind
    }
}

impl<Sc> Eq for WireChange<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
    Sc::Extension: Eq,
{
}

impl<Sc> Hash for WireChange<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Hash,
    Sc::Extension: Hash,
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.sequence.hash(state);
        self.kind.hash(state);
    }
}

/// Consistent visible baseline materialized at a single [`WatchPosition`].
///
/// The server captures `snapshots` and `position` atomically so subsequent
/// [`WireDeltaBatch`] messages starting at `position` miss no changes.
/// Snapshot `expiry` fields are informational server-clock metadata only;
/// remote consumers must not locally expire baseline entries.
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "Sc::Subject: Serialize, Sc::Context: Serialize, Sc::Resource: Serialize, Sc::Origin: Serialize, Sc::Visibility: Serialize, Sc::Extension: WireExtension",
    deserialize = "Sc::Subject: Deserialize<'de>, Sc::Context: Deserialize<'de>, Sc::Resource: Deserialize<'de>, Sc::Origin: Deserialize<'de>, Sc::Visibility: Deserialize<'de>, Sc::Extension: WireExtension"
))]
pub struct WireBaseline<Sc>
where
    Sc: PresenceSchema,
{
    /// Client subscription generation echoed from [`WireWatchRequest`],
    /// allowing replicas to reject delayed or reordered baselines from prior
    /// subscriptions.
    pub generation: u64,
    /// Authoritative epoch, view token, and sequence at which
    /// [`Self::snapshots`] was captured.
    pub position: WatchPosition,
    /// Clock domain describing all timestamps carried in this stream.
    pub clock_domain: ClockDomain,
    /// Complete set of visible snapshots matching the observer's scope and
    /// visibility policy at [`Self::position`].
    pub snapshots: Vec<WireSnapshot<Sc>>,
    #[serde(skip)]
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> WireBaseline<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates a wire baseline from explicit parts.
    #[must_use]
    pub fn new(
        generation: u64,
        position: WatchPosition,
        clock_domain: ClockDomain,
        snapshots: Vec<WireSnapshot<Sc>>,
    ) -> Self {
        Self {
            generation,
            position,
            clock_domain,
            snapshots,
            schema: PhantomData,
        }
    }

    /// Converts canonical baseline snapshots into a `v1` [`WireBaseline`].
    #[must_use]
    pub fn from_canonical(
        generation: u64,
        position: WatchPosition,
        clock_domain: ClockDomain,
        snapshots: &[PresenceSnapshot<Sc>],
    ) -> Self {
        Self::new(
            generation,
            position,
            clock_domain,
            snapshots.iter().map(WireSnapshot::from_canonical).collect(),
        )
    }

    /// Validates this baseline against `limits` (including nested snapshot
    /// limits and duplicate `(address, origin)` rejection) without consuming
    /// it.
    pub fn validate(&self, limits: &WireLimits) -> Result<(), WireError> {
        limits.check(
            WireLimitKind::SnapshotsPerBaseline,
            self.snapshots.len(),
            limits.max_snapshots_per_baseline,
        )?;
        let mut seen_keys = HashSet::with_capacity(self.snapshots.len());
        for snapshot in &self.snapshots {
            snapshot.validate(limits)?;
            let key = (&snapshot.address, &snapshot.origin);
            if !seen_keys.insert(key) {
                return Err(WireError::DuplicateBaselineEntry);
            }
        }
        Ok(())
    }

    /// Validates this baseline against `limits` (including rejecting duplicate
    /// `(address, origin)` entries) and returns its canonical position, clock
    /// domain, and materialized snapshots.
    pub fn try_into_canonical(
        self,
        limits: &WireLimits,
    ) -> Result<(WatchPosition, ClockDomain, Vec<PresenceSnapshot<Sc>>), WireError> {
        limits.check(
            WireLimitKind::SnapshotsPerBaseline,
            self.snapshots.len(),
            limits.max_snapshots_per_baseline,
        )?;

        let mut seen_keys = HashSet::with_capacity(self.snapshots.len());
        let mut canonical = Vec::with_capacity(self.snapshots.len());
        for wire_snapshot in self.snapshots {
            let snapshot = wire_snapshot.try_into_canonical(limits)?;
            let key = PresenceEntryKey::new(snapshot.address.clone(), snapshot.origin.clone());
            if !seen_keys.insert(key) {
                return Err(WireError::DuplicateBaselineEntry);
            }
            canonical.push(snapshot);
        }

        Ok((self.position, self.clock_domain, canonical))
    }
}

impl<Sc> Clone for WireBaseline<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            generation: self.generation,
            position: self.position,
            clock_domain: self.clock_domain,
            snapshots: self.snapshots.clone(),
            schema: PhantomData,
        }
    }
}

impl<Sc> Debug for WireBaseline<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireBaseline")
            .field("generation", &self.generation)
            .field("position", &self.position)
            .field("clock_domain", &self.clock_domain)
            .field("snapshots", &self.snapshots)
            .finish()
    }
}

impl<Sc> PartialEq for WireBaseline<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        self.generation == other.generation
            && self.position == other.position
            && self.clock_domain == other.clock_domain
            && self.snapshots == other.snapshots
    }
}

impl<Sc> Eq for WireBaseline<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
    Sc::Extension: Eq,
{
}

impl<Sc> Hash for WireBaseline<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Hash,
    Sc::Extension: Hash,
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.generation.hash(state);
        self.position.hash(state);
        self.clock_domain.hash(state);
        self.snapshots.hash(state);
    }
}

/// Incremental batch of visible changes advancing a watcher from [`Self::from`]
/// to [`Self::to`].
///
/// [`Self::changes`] may be empty while `to.sequence > from.sequence` when all
/// intervening store changes were outside the observer's scope or visibility
/// policy; advancing to [`Self::to`] prevents spurious retained-gap resyncs
/// after compaction.
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "Sc::Subject: Serialize, Sc::Context: Serialize, Sc::Resource: Serialize, Sc::Origin: Serialize, Sc::Visibility: Serialize, Sc::Extension: WireExtension",
    deserialize = "Sc::Subject: Deserialize<'de>, Sc::Context: Deserialize<'de>, Sc::Resource: Deserialize<'de>, Sc::Origin: Deserialize<'de>, Sc::Visibility: Deserialize<'de>, Sc::Extension: WireExtension"
))]
pub struct WireDeltaBatch<Sc>
where
    Sc: PresenceSchema,
{
    /// Client subscription generation echoed from [`WireWatchRequest`].
    pub generation: u64,
    /// Cursor position immediately before this batch.
    pub from: WatchPosition,
    /// Cursor position after applying this batch.
    pub to: WatchPosition,
    /// Strictly increasing visible changes in `(from.sequence, to.sequence]`.
    pub changes: Vec<WireChange<Sc>>,
    #[serde(skip)]
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> WireDeltaBatch<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates a wire delta batch from explicit parts.
    #[must_use]
    pub fn new(
        generation: u64,
        from: WatchPosition,
        to: WatchPosition,
        changes: Vec<WireChange<Sc>>,
    ) -> Self {
        Self {
            generation,
            from,
            to,
            changes,
            schema: PhantomData,
        }
    }

    /// Converts canonical changes into a `v1` [`WireDeltaBatch`].
    #[must_use]
    pub fn from_canonical(
        generation: u64,
        from: WatchPosition,
        to: WatchPosition,
        changes: &[StoreChange<Sc>],
    ) -> Self {
        Self::new(
            generation,
            from,
            to,
            changes.iter().map(WireChange::from_canonical).collect(),
        )
    }

    /// Validates range monotonicity, view/epoch consistency, change ordering,
    /// and outer + nested `limits` without consuming this batch.
    pub fn validate(&self, limits: &WireLimits) -> Result<(), WireError> {
        if self.from.epoch != self.to.epoch
            || self.from.view != self.to.view
            || self.to.sequence < self.from.sequence
        {
            return Err(WireError::InvalidBatchRange {
                from: self.from,
                to: self.to,
            });
        }
        limits.check(
            WireLimitKind::ChangesPerBatch,
            self.changes.len(),
            limits.max_changes_per_batch,
        )?;

        let mut previous = self.from.sequence;
        for wire_change in &self.changes {
            if wire_change.sequence <= previous || wire_change.sequence > self.to.sequence {
                return Err(WireError::InvalidChangeOrder {
                    previous,
                    sequence: wire_change.sequence,
                    max_sequence: self.to.sequence,
                });
            }
            wire_change.validate(limits)?;
            previous = wire_change.sequence;
        }

        Ok(())
    }

    /// Validates range monotonicity, view/epoch consistency, change ordering,
    /// and `limits`, returning `(from, to, canonical_changes)`.
    pub fn try_into_canonical(
        self,
        limits: &WireLimits,
    ) -> Result<(WatchPosition, WatchPosition, Vec<StoreChange<Sc>>), WireError> {
        if self.from.epoch != self.to.epoch
            || self.from.view != self.to.view
            || self.to.sequence < self.from.sequence
        {
            return Err(WireError::InvalidBatchRange {
                from: self.from,
                to: self.to,
            });
        }
        limits.check(
            WireLimitKind::ChangesPerBatch,
            self.changes.len(),
            limits.max_changes_per_batch,
        )?;

        let mut previous = self.from.sequence;
        let mut canonical = Vec::with_capacity(self.changes.len());
        for wire_change in self.changes {
            if wire_change.sequence <= previous || wire_change.sequence > self.to.sequence {
                return Err(WireError::InvalidChangeOrder {
                    previous,
                    sequence: wire_change.sequence,
                    max_sequence: self.to.sequence,
                });
            }
            previous = wire_change.sequence;
            canonical.push(wire_change.try_into_canonical(limits)?);
        }

        Ok((self.from, self.to, canonical))
    }
}

impl<Sc> Clone for WireDeltaBatch<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            generation: self.generation,
            from: self.from,
            to: self.to,
            changes: self.changes.clone(),
            schema: PhantomData,
        }
    }
}

impl<Sc> Debug for WireDeltaBatch<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireDeltaBatch")
            .field("generation", &self.generation)
            .field("from", &self.from)
            .field("to", &self.to)
            .field("changes", &self.changes)
            .finish()
    }
}

impl<Sc> PartialEq for WireDeltaBatch<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        self.generation == other.generation
            && self.from == other.from
            && self.to == other.to
            && self.changes == other.changes
    }
}

impl<Sc> Eq for WireDeltaBatch<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
    Sc::Extension: Eq,
{
}

impl<Sc> Hash for WireDeltaBatch<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Hash,
    Sc::Extension: Hash,
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.generation.hash(state);
        self.from.hash(state);
        self.to.hash(state);
        self.changes.hash(state);
    }
}

/// Server-to-watcher stream event for incremental presence replication and
/// resynchronization.
///
/// Produced by [`WatchHost::handle_request`](crate::watch::WatchHost::handle_request),
/// [`WatchHost::poll`](crate::watch::WatchHost::poll),
/// [`WatchHost::poll_changed`](crate::watch::WatchHost::poll_changed) and
/// [`WatchHost::invalidate_session`](crate::watch::WatchHost::invalidate_session).
/// Servers can buffer events per subscriber in a
/// [`BoundedWatchQueue`](crate::watch::BoundedWatchQueue). Clients apply events with
/// [`RemoteReplica::apply_event`](crate::watch::RemoteReplica::apply_event)
/// or [`AsyncWatcher::step`](crate::watch::AsyncWatcher::step).
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "Sc::Subject: Serialize, Sc::Context: Serialize, Sc::Resource: Serialize, Sc::Origin: Serialize, Sc::Visibility: Serialize, Sc::Extension: WireExtension",
    deserialize = "Sc::Subject: Deserialize<'de>, Sc::Context: Deserialize<'de>, Sc::Resource: Deserialize<'de>, Sc::Origin: Deserialize<'de>, Sc::Visibility: Deserialize<'de>, Sc::Extension: WireExtension"
))]
pub enum WireWatchEvent<Sc>
where
    Sc: PresenceSchema,
{
    /// Full visible baseline replacing any prior local replica state.
    Baseline(WireBaseline<Sc>),
    /// Incremental visible delta batch advancing from a previously acknowledged
    /// position.
    Delta(WireDeltaBatch<Sc>),
    /// Incremental delivery cannot continue; the watcher must request a fresh
    /// baseline.
    ResyncRequired {
        /// Client subscription generation this resync applies to.
        generation: u64,
        /// Why incremental delivery could not continue.
        reason: ResyncReason,
        /// Current authoritative position on the server.
        current_position: WatchPosition,
    },
}

impl<Sc> WireWatchEvent<Sc>
where
    Sc: PresenceSchema,
{
    /// Returns the subscription generation associated with this event.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        match self {
            Self::Baseline(baseline) => baseline.generation,
            Self::Delta(batch) => batch.generation,
            Self::ResyncRequired { generation, .. } => *generation,
        }
    }
}

impl<Sc> Clone for WireWatchEvent<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        match self {
            Self::Baseline(baseline) => Self::Baseline(baseline.clone()),
            Self::Delta(batch) => Self::Delta(batch.clone()),
            Self::ResyncRequired {
                generation,
                reason,
                current_position,
            } => Self::ResyncRequired {
                generation: *generation,
                reason: *reason,
                current_position: *current_position,
            },
        }
    }
}

impl<Sc> Debug for WireWatchEvent<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Baseline(baseline) => f.debug_tuple("Baseline").field(baseline).finish(),
            Self::Delta(batch) => f.debug_tuple("Delta").field(batch).finish(),
            Self::ResyncRequired {
                generation,
                reason,
                current_position,
            } => f
                .debug_struct("ResyncRequired")
                .field("generation", generation)
                .field("reason", reason)
                .field("current_position", current_position)
                .finish(),
        }
    }
}

impl<Sc> PartialEq for WireWatchEvent<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Baseline(l), Self::Baseline(r)) => l == r,
            (Self::Delta(l), Self::Delta(r)) => l == r,
            (
                Self::ResyncRequired {
                    generation: lg,
                    reason: lr,
                    current_position: lp,
                },
                Self::ResyncRequired {
                    generation: rg,
                    reason: rr,
                    current_position: rp,
                },
            ) => lg == rg && lr == rr && lp == rp,
            _ => false,
        }
    }
}

impl<Sc> Eq for WireWatchEvent<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
    Sc::Extension: Eq,
{
}

impl<Sc> Hash for WireWatchEvent<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Hash,
    Sc::Extension: Hash,
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        core::mem::discriminant(self).hash(state);
        match self {
            Self::Baseline(baseline) => baseline.hash(state),
            Self::Delta(batch) => batch.hash(state),
            Self::ResyncRequired {
                generation,
                reason,
                current_position,
            } => {
                generation.hash(state);
                reason.hash(state);
                current_position.hash(state);
            }
        }
    }
}

/// Watcher-to-server subscription or resume request.
///
/// Constructed on the client by
/// [`RemoteReplica::begin_request`](crate::watch::RemoteReplica::begin_request)
/// (or automatically inside [`AsyncWatcher::step`](crate::watch::AsyncWatcher::step)) and handled
/// on the server by [`WatchHost::handle_request`](crate::watch::WatchHost::handle_request).
///
/// Notice that `WireWatchRequest` intentionally omits observer identity and
/// visibility policy: those belong to the server's authenticated session layer,
/// never to untrusted client requests.
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "Sc::Subject: Serialize, Sc::Context: Serialize",
    deserialize = "Sc::Subject: Deserialize<'de>, Sc::Context: Deserialize<'de>"
))]
pub enum WireWatchRequest<Sc>
where
    Sc: PresenceSchema,
{
    /// Request a fresh visible baseline for `scope` and begin watching from its
    /// captured [`WatchPosition`].
    Subscribe {
        /// Monotonic client subscription generation echoed on server responses.
        generation: u64,
        /// Requested watch scope.
        scope: WireSchemaWatchScope<Sc>,
    },
    /// Attempt to resume incremental watching for `scope` from a previously
    /// acknowledged [`WatchPosition`].
    Resume {
        /// Monotonic client subscription generation echoed on server responses.
        generation: u64,
        /// Watch scope (must match the scope under which `position` was
        /// obtained; widening scope requires a fresh [`Self::Subscribe`]).
        scope: WireSchemaWatchScope<Sc>,
        /// Last acknowledged position.
        position: WatchPosition,
    },
}

impl<Sc> WireWatchRequest<Sc>
where
    Sc: PresenceSchema,
{
    /// Returns the client subscription generation carried by this request.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        match self {
            Self::Subscribe { generation, .. } | Self::Resume { generation, .. } => *generation,
        }
    }
}

impl<Sc> Clone for WireWatchRequest<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        match self {
            Self::Subscribe { generation, scope } => Self::Subscribe {
                generation: *generation,
                scope: scope.clone(),
            },
            Self::Resume {
                generation,
                scope,
                position,
            } => Self::Resume {
                generation: *generation,
                scope: scope.clone(),
                position: *position,
            },
        }
    }
}

impl<Sc> Debug for WireWatchRequest<Sc>
where
    Sc: PresenceSchema,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Subscribe { generation, scope } => f
                .debug_struct("Subscribe")
                .field("generation", generation)
                .field("scope", scope)
                .finish(),
            Self::Resume {
                generation,
                scope,
                position,
            } => f
                .debug_struct("Resume")
                .field("generation", generation)
                .field("scope", scope)
                .field("position", position)
                .finish(),
        }
    }
}

impl<Sc> PartialEq for WireWatchRequest<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Subscribe {
                    generation: lg,
                    scope: l,
                },
                Self::Subscribe {
                    generation: rg,
                    scope: r,
                },
            ) => lg == rg && l == r,
            (
                Self::Resume {
                    generation: lg,
                    scope: ls,
                    position: lp,
                },
                Self::Resume {
                    generation: rg,
                    scope: rs,
                    position: rp,
                },
            ) => lg == rg && ls == rs && lp == rp,
            _ => false,
        }
    }
}

impl<Sc> Eq for WireWatchRequest<Sc> where Sc: PresenceSchema {}

impl<Sc> Hash for WireWatchRequest<Sc>
where
    Sc: PresenceSchema,
{
    fn hash<H: Hasher>(&self, state: &mut H) {
        core::mem::discriminant(self).hash(state);
        match self {
            Self::Subscribe { generation, scope } => {
                generation.hash(state);
                scope.hash(state);
            }
            Self::Resume {
                generation,
                scope,
                position,
            } => {
                generation.hash(state);
                scope.hash(state);
                position.hash(state);
            }
        }
    }
}
