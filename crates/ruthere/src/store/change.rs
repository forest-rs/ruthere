// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use core::fmt::{self, Debug};
use core::marker::PhantomData;

use ruthere_core::{PresenceSchema, PresenceSnapshot, PresenceUpdate, SchemaAddress, Visibility};

use crate::{PresenceEntryKey, SchemaEntryKey};

/// A retained store change with a store-assigned monotonic sequence.
///
/// Returned by [`InMemoryStore::changes_since*`](crate::InMemoryStore::changes_since),
/// [`WatcherCursor::poll*`](crate::WatcherCursor::poll), and
/// [`PresenceServer::poll*`](crate::PresenceServer::poll).
pub struct StoreChange<Sc>
where
    Sc: PresenceSchema,
{
    /// The store-assigned sequence for this change.
    pub sequence: u64,
    /// The kind of retained store change.
    pub kind: StoreChangeKind<Sc>,
}

impl<Sc> StoreChange<Sc>
where
    Sc: PresenceSchema,
{
    /// Returns the addressed presence scope affected by this change.
    #[must_use]
    pub const fn address(&self) -> &SchemaAddress<Sc> {
        self.kind.address()
    }

    /// Returns the asserting origin affected by this change.
    #[must_use]
    pub const fn origin(&self) -> &Sc::Origin {
        self.kind.origin()
    }

    /// Returns the full `(address, origin)` entry key affected by this change.
    #[must_use]
    pub fn entry_key(&self) -> SchemaEntryKey<Sc> {
        self.kind.entry_key()
    }

    /// Returns `true` when this change removes an entry from the observer's
    /// live view ([`StoreChangeKind::Expired`], [`StoreChangeKind::Retracted`],
    /// or [`StoreChangeKind::Hidden`]).
    #[must_use]
    pub const fn is_removal(&self) -> bool {
        self.kind.is_removal()
    }
}

impl<Sc> Clone for StoreChange<Sc>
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

impl<Sc> Debug for StoreChange<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreChange")
            .field("sequence", &self.sequence)
            .field("kind", &self.kind)
            .finish()
    }
}

impl<Sc> PartialEq for StoreChange<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        self.sequence == other.sequence && self.kind == other.kind
    }
}

impl<Sc> Eq for StoreChange<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
    Sc::Extension: Eq,
{
}

/// The payload of a retained [`StoreChange`].
///
/// Unfiltered change queries (`changes_since`, `poll`, `poll_scoped`) emit
/// [`Self::Published`], [`Self::Expired`], and [`Self::Retracted`].
/// Visibility-filtered queries (`*_visible*`) additionally synthesize
/// [`Self::Hidden`] and [`Self::Revealed`] when an existing entry crosses an
/// observer's visibility boundary so incremental consumers can stay exact
/// without leaking restricted state.
pub enum StoreChangeKind<Sc>
where
    Sc: PresenceSchema,
{
    /// A published presence update, including liveness metadata when
    /// [`RefreshPolicy::Record`](crate::RefreshPolicy::Record) is enabled.
    Published(PresenceUpdate<Sc>),
    /// An entry removed automatically because its expiry deadline elapsed.
    Expired(StoreExpired<Sc>),
    /// An entry removed explicitly via retraction before expiry.
    Retracted(StoreRetracted<Sc>),
    /// A redacted removal emitted by visibility-filtered change queries when an
    /// entry transitioned from visible to non-visible for the querying policy.
    ///
    /// This notifies incremental watchers to drop the entry from local state
    /// without revealing the entry's new visibility label or updated facets.
    Hidden(StoreHidden<Sc>),
    /// A complete materialized snapshot emitted by visibility-filtered change
    /// queries when an existing entry transitioned from non-visible to visible
    /// for the querying policy.
    ///
    /// Carrying the full materialized snapshot at this sequence allows
    /// incremental watchers to reconstruct the entry completely—including
    /// facets asserted before or while it was hidden—even when the widening
    /// update itself carried no facet changes.
    Revealed(PresenceSnapshot<Sc>),
}

impl<Sc> StoreChangeKind<Sc>
where
    Sc: PresenceSchema,
{
    /// Returns the addressed presence scope affected by this change.
    #[must_use]
    pub const fn address(&self) -> &SchemaAddress<Sc> {
        match self {
            Self::Published(update) => &update.address,
            Self::Expired(expired) => &expired.key.address,
            Self::Retracted(retracted) => &retracted.key.address,
            Self::Hidden(hidden) => &hidden.key.address,
            Self::Revealed(snapshot) => &snapshot.address,
        }
    }

    /// Returns the asserting origin affected by this change.
    #[must_use]
    pub const fn origin(&self) -> &Sc::Origin {
        match self {
            Self::Published(update) => &update.origin,
            Self::Expired(expired) => &expired.key.origin,
            Self::Retracted(retracted) => &retracted.key.origin,
            Self::Hidden(hidden) => &hidden.key.origin,
            Self::Revealed(snapshot) => &snapshot.origin,
        }
    }

    /// Returns the full `(address, origin)` entry key affected by this change.
    #[must_use]
    pub fn entry_key(&self) -> SchemaEntryKey<Sc> {
        match self {
            Self::Published(update) => {
                PresenceEntryKey::new(update.address.clone(), update.origin.clone())
            }
            Self::Expired(expired) => expired.key.clone(),
            Self::Retracted(retracted) => retracted.key.clone(),
            Self::Hidden(hidden) => hidden.key.clone(),
            Self::Revealed(snapshot) => {
                PresenceEntryKey::new(snapshot.address.clone(), snapshot.origin.clone())
            }
        }
    }

    /// Returns `true` when this change removes an entry from the observer's
    /// live view ([`Self::Expired`], [`Self::Retracted`], or [`Self::Hidden`]).
    #[must_use]
    pub const fn is_removal(&self) -> bool {
        matches!(
            self,
            Self::Expired(..) | Self::Retracted(..) | Self::Hidden(..)
        )
    }
}

impl<Sc> Clone for StoreChangeKind<Sc>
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

impl<Sc> Debug for StoreChangeKind<Sc>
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

impl<Sc> PartialEq for StoreChangeKind<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Published(left), Self::Published(right)) => left == right,
            (Self::Expired(left), Self::Expired(right)) => left == right,
            (Self::Retracted(left), Self::Retracted(right)) => left == right,
            (Self::Hidden(left), Self::Hidden(right)) => left == right,
            (Self::Revealed(left), Self::Revealed(right)) => left == right,
            _ => false,
        }
    }
}

impl<Sc> Eq for StoreChangeKind<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
    Sc::Extension: Eq,
{
}

/// Retained metadata for an entry removed by expiry.
pub struct StoreExpired<Sc>
where
    Sc: PresenceSchema,
{
    /// The removed entry key.
    pub key: SchemaEntryKey<Sc>,
    /// The visibility label the entry had when it expired.
    pub visibility: Visibility<Sc::Visibility>,
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> StoreExpired<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates retained expiry metadata for a removed entry.
    #[must_use]
    pub const fn new(key: SchemaEntryKey<Sc>, visibility: Visibility<Sc::Visibility>) -> Self {
        Self {
            key,
            visibility,
            schema: PhantomData,
        }
    }
}

impl<Sc> Clone for StoreExpired<Sc>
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

impl<Sc> Debug for StoreExpired<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreExpired")
            .field("key", &self.key)
            .field("visibility", &self.visibility)
            .finish()
    }
}

impl<Sc> PartialEq for StoreExpired<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.visibility == other.visibility
    }
}

impl<Sc> Eq for StoreExpired<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
{
}

/// Retained metadata for an entry removed explicitly via retraction.
pub struct StoreRetracted<Sc>
where
    Sc: PresenceSchema,
{
    /// The removed entry key.
    pub key: SchemaEntryKey<Sc>,
    /// The visibility label the entry had when it was retracted.
    pub visibility: Visibility<Sc::Visibility>,
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> StoreRetracted<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates retained retraction metadata for a removed entry.
    #[must_use]
    pub const fn new(key: SchemaEntryKey<Sc>, visibility: Visibility<Sc::Visibility>) -> Self {
        Self {
            key,
            visibility,
            schema: PhantomData,
        }
    }
}

impl<Sc> Clone for StoreRetracted<Sc>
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

impl<Sc> Debug for StoreRetracted<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreRetracted")
            .field("key", &self.key)
            .field("visibility", &self.visibility)
            .finish()
    }
}

impl<Sc> PartialEq for StoreRetracted<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.visibility == other.visibility
    }
}

impl<Sc> Eq for StoreRetracted<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
{
}

/// Redacted metadata for an entry that became non-visible to a filtered
/// observer after a visibility change.
pub struct StoreHidden<Sc>
where
    Sc: PresenceSchema,
{
    /// The entry key that left the observer's visible set.
    pub key: SchemaEntryKey<Sc>,
    /// The visibility label the entry had immediately before it became
    /// non-visible to the observer.
    pub previous_visibility: Visibility<Sc::Visibility>,
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> StoreHidden<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates redacted visibility-loss metadata for an entry.
    #[must_use]
    pub const fn new(
        key: SchemaEntryKey<Sc>,
        previous_visibility: Visibility<Sc::Visibility>,
    ) -> Self {
        Self {
            key,
            previous_visibility,
            schema: PhantomData,
        }
    }
}

impl<Sc> Clone for StoreHidden<Sc>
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

impl<Sc> Debug for StoreHidden<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreHidden")
            .field("key", &self.key)
            .field("previous_visibility", &self.previous_visibility)
            .finish()
    }
}

impl<Sc> PartialEq for StoreHidden<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.previous_visibility == other.previous_visibility
    }
}

impl<Sc> Eq for StoreHidden<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
{
}
