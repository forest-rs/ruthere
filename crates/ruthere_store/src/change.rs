// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use ruthere_core::{ExtensionFacet, Never, PresenceSnapshot, PresenceUpdate, Visibility};

use crate::PresenceEntryKey;

/// A retained store change with a store-assigned monotonic sequence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreChange<S, C, R, I, V, E = Never>
where
    E: ExtensionFacet,
{
    /// The store-assigned sequence for this change.
    pub sequence: u64,
    /// The kind of retained store change.
    pub kind: StoreChangeKind<S, C, R, I, V, E>,
}

/// A retained store change kind.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StoreChangeKind<S, C, R, I, V, E = Never>
where
    E: ExtensionFacet,
{
    /// A published presence update that created an entry or changed its
    /// semantic state.
    Published(PresenceUpdate<S, C, R, I, V, E>),
    /// An entry removed automatically because its expiry deadline elapsed.
    Expired(StoreExpired<S, C, R, I, V>),
    /// An entry removed explicitly via retraction before expiry.
    Retracted(StoreRetracted<S, C, R, I, V>),
    /// A redacted removal emitted by visibility-filtered change queries when an
    /// entry transitioned from visible to non-visible for the querying policy.
    ///
    /// This notifies incremental watchers to drop the entry from local state
    /// without revealing the entry's new visibility label or updated facets.
    Hidden(StoreHidden<S, C, R, I, V>),
    /// A complete materialized snapshot emitted by visibility-filtered change
    /// queries when an existing entry transitioned from non-visible to visible
    /// for the querying policy.
    ///
    /// Carrying the full materialized snapshot at this sequence allows
    /// incremental watchers to reconstruct the entry completely—including
    /// facets asserted before or while it was hidden—even when the widening
    /// update itself carried no facet changes.
    Revealed(PresenceSnapshot<S, C, R, I, V, E>),
}

/// Retained metadata for an entry removed by expiry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreExpired<S, C, R, I, V> {
    /// The removed entry key.
    pub key: PresenceEntryKey<S, C, R, I>,
    /// The visibility label the entry had when it expired.
    pub visibility: Visibility<V>,
}

/// Retained metadata for an entry removed explicitly via retraction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreRetracted<S, C, R, I, V> {
    /// The removed entry key.
    pub key: PresenceEntryKey<S, C, R, I>,
    /// The visibility label the entry had when it was retracted.
    pub visibility: Visibility<V>,
}

/// Redacted metadata for an entry that became non-visible to a filtered
/// observer after a visibility change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreHidden<S, C, R, I, V> {
    /// The entry key that left the observer's visible set.
    pub key: PresenceEntryKey<S, C, R, I>,
    /// The visibility label the entry had immediately before it became
    /// non-visible to the observer.
    pub previous_visibility: Visibility<V>,
}
