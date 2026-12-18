// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use ruthere::PresenceEntryKey;
use ruthere_core::{
    Activity, Availability, BuiltinFacet, BuiltinFacetKind, Expiry, ExtensionFacet, FacetChange,
    PresenceAddress, PresenceFacet, PresenceFacetKind, PresenceSchema, Timestamp, Visibility,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::WireExtension;

/// Portable wire representation of [`ruthere_core::Timestamp`].
///
/// Serializes transparently as a raw `u64`. Peers establish the meaning of
/// timestamps via [`ClockDomain`](crate::ClockDomain).
#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct WireTimestamp(pub u64);

impl WireTimestamp {
    /// Creates a wire timestamp from its raw integer representation.
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the raw integer representation of this timestamp.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl From<Timestamp> for WireTimestamp {
    fn from(value: Timestamp) -> Self {
        Self(value.get())
    }
}

impl From<WireTimestamp> for Timestamp {
    fn from(value: WireTimestamp) -> Self {
        Self::new(value.0)
    }
}

/// Portable wire representation of [`ruthere_core::Expiry`].
///
/// When carried on snapshots sent to remote watchers, `WireExpiry` is
/// informational server-clock metadata only; remote consumers must not run
/// local expiry eviction timers against it (see crate-level docs).
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum WireExpiry {
    /// The asserted presence does not expire automatically.
    Never,
    /// The asserted presence expires once the server clock reaches the
    /// specified timestamp.
    At(WireTimestamp),
}

impl From<Expiry> for WireExpiry {
    fn from(value: Expiry) -> Self {
        match value {
            Expiry::Never => Self::Never,
            Expiry::At(ts) => Self::At(WireTimestamp::from(ts)),
        }
    }
}

impl From<WireExpiry> for Expiry {
    fn from(value: WireExpiry) -> Self {
        match value {
            WireExpiry::Never => Self::Never,
            WireExpiry::At(ts) => Self::At(Timestamp::from(ts)),
        }
    }
}

/// Portable wire representation of [`ruthere_core::Visibility`].
#[derive(Clone, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum WireVisibility<V> {
    /// Visible without further policy checks.
    #[default]
    Public,
    /// Visible only under an application-defined visibility label.
    Restricted(V),
    /// Not intended for observation outside the asserting origin.
    Private,
}

impl<V> From<Visibility<V>> for WireVisibility<V> {
    fn from(value: Visibility<V>) -> Self {
        match value {
            Visibility::Public => Self::Public,
            Visibility::Restricted(label) => Self::Restricted(label),
            Visibility::Private => Self::Private,
        }
    }
}

impl<V> From<WireVisibility<V>> for Visibility<V> {
    fn from(value: WireVisibility<V>) -> Self {
        match value {
            WireVisibility::Public => Self::Public,
            WireVisibility::Restricted(label) => Self::Restricted(label),
            WireVisibility::Private => Self::Private,
        }
    }
}

impl<V: Clone> WireVisibility<V> {
    /// Converts a borrowed canonical visibility into its wire representation.
    #[must_use]
    pub fn from_canonical(value: &Visibility<V>) -> Self {
        match value {
            Visibility::Public => Self::Public,
            Visibility::Restricted(label) => Self::Restricted(label.clone()),
            Visibility::Private => Self::Private,
        }
    }
}

/// Portable wire representation of [`ruthere_core::Availability`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum WireAvailability {
    /// Explicitly available.
    Available,
    /// Present but not interruptible.
    Busy,
    /// Temporarily away.
    Away,
    /// Explicitly offline.
    Offline,
    /// Presence is known but availability is not.
    Unknown,
}

impl From<Availability> for WireAvailability {
    fn from(value: Availability) -> Self {
        match value {
            Availability::Available => Self::Available,
            Availability::Busy => Self::Busy,
            Availability::Away => Self::Away,
            Availability::Offline => Self::Offline,
            Availability::Unknown => Self::Unknown,
        }
    }
}

impl From<WireAvailability> for Availability {
    fn from(value: WireAvailability) -> Self {
        match value {
            WireAvailability::Available => Self::Available,
            WireAvailability::Busy => Self::Busy,
            WireAvailability::Away => Self::Away,
            WireAvailability::Offline => Self::Offline,
            WireAvailability::Unknown => Self::Unknown,
        }
    }
}

/// Portable wire representation of [`ruthere_core::Activity`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum WireActivity {
    /// No active work is currently known.
    Idle,
    /// Observing or browsing without active modification.
    Observing,
    /// Moving through some application-defined space.
    Navigating,
    /// Actively editing or producing work.
    Editing,
    /// Presenting or sharing activity outward.
    Presenting,
    /// Performing automated or delegated work.
    Acting,
    /// Application-specific activity code.
    Custom(u16),
}

impl From<Activity> for WireActivity {
    fn from(value: Activity) -> Self {
        match value {
            Activity::Idle => Self::Idle,
            Activity::Observing => Self::Observing,
            Activity::Navigating => Self::Navigating,
            Activity::Editing => Self::Editing,
            Activity::Presenting => Self::Presenting,
            Activity::Acting => Self::Acting,
            Activity::Custom(code) => Self::Custom(code),
        }
    }
}

impl From<WireActivity> for Activity {
    fn from(value: WireActivity) -> Self {
        match value {
            WireActivity::Idle => Self::Idle,
            WireActivity::Observing => Self::Observing,
            WireActivity::Navigating => Self::Navigating,
            WireActivity::Editing => Self::Editing,
            WireActivity::Presenting => Self::Presenting,
            WireActivity::Acting => Self::Acting,
            WireActivity::Custom(code) => Self::Custom(code),
        }
    }
}

/// Portable wire representation of [`ruthere_core::BuiltinFacetKind`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum WireBuiltinFacetKind {
    /// The facet stores [`WireAvailability`].
    Availability,
    /// The facet stores [`WireActivity`].
    Activity,
    /// The facet stores a last-seen [`WireTimestamp`].
    LastSeen,
}

impl From<BuiltinFacetKind> for WireBuiltinFacetKind {
    fn from(value: BuiltinFacetKind) -> Self {
        match value {
            BuiltinFacetKind::Availability => Self::Availability,
            BuiltinFacetKind::Activity => Self::Activity,
            BuiltinFacetKind::LastSeen => Self::LastSeen,
        }
    }
}

impl From<WireBuiltinFacetKind> for BuiltinFacetKind {
    fn from(value: WireBuiltinFacetKind) -> Self {
        match value {
            WireBuiltinFacetKind::Availability => Self::Availability,
            WireBuiltinFacetKind::Activity => Self::Activity,
            WireBuiltinFacetKind::LastSeen => Self::LastSeen,
        }
    }
}

/// Portable wire representation of [`ruthere_core::BuiltinFacet`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum WireBuiltinFacet {
    /// Availability state.
    Availability(WireAvailability),
    /// Activity state.
    Activity(WireActivity),
    /// Last observed activity time.
    LastSeen(WireTimestamp),
}

impl From<BuiltinFacet> for WireBuiltinFacet {
    fn from(value: BuiltinFacet) -> Self {
        match value {
            BuiltinFacet::Availability(v) => Self::Availability(WireAvailability::from(v)),
            BuiltinFacet::Activity(v) => Self::Activity(WireActivity::from(v)),
            BuiltinFacet::LastSeen(v) => Self::LastSeen(WireTimestamp::from(v)),
        }
    }
}

impl From<WireBuiltinFacet> for BuiltinFacet {
    fn from(value: WireBuiltinFacet) -> Self {
        match value {
            WireBuiltinFacet::Availability(v) => Self::Availability(Availability::from(v)),
            WireBuiltinFacet::Activity(v) => Self::Activity(Activity::from(v)),
            WireBuiltinFacet::LastSeen(v) => Self::LastSeen(Timestamp::from(v)),
        }
    }
}

/// Portable wire representation of [`ruthere_core::PresenceFacetKind`].
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum WireFacetKind<K> {
    /// A built-in facet kind.
    Builtin(WireBuiltinFacetKind),
    /// An application-defined extension facet kind.
    Extension(K),
}

impl<K> From<PresenceFacetKind<K>> for WireFacetKind<K> {
    fn from(value: PresenceFacetKind<K>) -> Self {
        match value {
            PresenceFacetKind::Builtin(kind) => Self::Builtin(WireBuiltinFacetKind::from(kind)),
            PresenceFacetKind::Extension(kind) => Self::Extension(kind),
        }
    }
}

impl<K> From<WireFacetKind<K>> for PresenceFacetKind<K> {
    fn from(value: WireFacetKind<K>) -> Self {
        match value {
            WireFacetKind::Builtin(kind) => Self::Builtin(BuiltinFacetKind::from(kind)),
            WireFacetKind::Extension(kind) => Self::Extension(kind),
        }
    }
}

/// Portable wire representation of [`ruthere_core::PresenceFacet`].
///
/// Serializes and deserializes through [`WireExtension`] so
/// [`ruthere_core::Never`] works out of the box without modifying
/// `ruthere_core`.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum WireFacet<E> {
    /// A built-in facet.
    Builtin(WireBuiltinFacet),
    /// An application-defined extension facet.
    Extension(E),
}

impl<E> From<PresenceFacet<E>> for WireFacet<E> {
    fn from(value: PresenceFacet<E>) -> Self {
        match value {
            PresenceFacet::Builtin(facet) => Self::Builtin(WireBuiltinFacet::from(facet)),
            PresenceFacet::Extension(facet) => Self::Extension(facet),
        }
    }
}

impl<E> From<WireFacet<E>> for PresenceFacet<E> {
    fn from(value: WireFacet<E>) -> Self {
        match value {
            WireFacet::Builtin(facet) => Self::Builtin(BuiltinFacet::from(facet)),
            WireFacet::Extension(facet) => Self::Extension(facet),
        }
    }
}

impl<E: Clone> WireFacet<E> {
    /// Converts a borrowed canonical facet into its wire representation.
    #[must_use]
    pub fn from_canonical(value: &PresenceFacet<E>) -> Self {
        match value {
            PresenceFacet::Builtin(facet) => Self::Builtin(WireBuiltinFacet::from(*facet)),
            PresenceFacet::Extension(facet) => Self::Extension(facet.clone()),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename = "WireFacet")]
enum WireFacetRepr<WE> {
    Builtin(WireBuiltinFacet),
    Extension(WE),
}

impl<E> Serialize for WireFacet<E>
where
    E: WireExtension,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let repr = match self {
            Self::Builtin(facet) => WireFacetRepr::Builtin(*facet),
            Self::Extension(facet) => WireFacetRepr::Extension(facet.to_wire_value()),
        };
        repr.serialize(serializer)
    }
}

impl<'de, E> Deserialize<'de> for WireFacet<E>
where
    E: WireExtension,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let repr = WireFacetRepr::<E::WireValue>::deserialize(deserializer)?;
        match repr {
            WireFacetRepr::Builtin(facet) => Ok(Self::Builtin(facet)),
            WireFacetRepr::Extension(wire) => E::from_wire_value(wire)
                .map(Self::Extension)
                .map_err(de::Error::custom),
        }
    }
}

/// Portable wire representation of [`ruthere_core::FacetChange`].
///
/// Serializes and deserializes through [`WireExtension`] so both `Set` and
/// `Clear` operations work seamlessly for [`ruthere_core::Never`] and custom
/// extension facets alike.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum WireFacetChange<E>
where
    E: ExtensionFacet,
{
    /// Asserts or replaces a facet.
    Set(WireFacet<E>),
    /// Clears a previously asserted facet of the given kind.
    Clear(WireFacetKind<E::Kind>),
}

impl<E> From<FacetChange<E>> for WireFacetChange<E>
where
    E: ExtensionFacet,
{
    fn from(value: FacetChange<E>) -> Self {
        match value {
            FacetChange::Set(facet) => Self::Set(WireFacet::from(facet)),
            FacetChange::Clear(kind) => Self::Clear(WireFacetKind::from(kind)),
        }
    }
}

impl<E> From<WireFacetChange<E>> for FacetChange<E>
where
    E: ExtensionFacet,
{
    fn from(value: WireFacetChange<E>) -> Self {
        match value {
            WireFacetChange::Set(facet) => Self::Set(PresenceFacet::from(facet)),
            WireFacetChange::Clear(kind) => Self::Clear(PresenceFacetKind::from(kind)),
        }
    }
}

impl<E> WireFacetChange<E>
where
    E: ExtensionFacet,
{
    /// Converts a borrowed canonical facet change into its wire representation.
    #[must_use]
    pub fn from_canonical(value: &FacetChange<E>) -> Self {
        match value {
            FacetChange::Set(facet) => Self::Set(WireFacet::from_canonical(facet)),
            FacetChange::Clear(kind) => match kind {
                PresenceFacetKind::Builtin(b) => {
                    Self::Clear(WireFacetKind::Builtin(WireBuiltinFacetKind::from(*b)))
                }
                PresenceFacetKind::Extension(k) => Self::Clear(WireFacetKind::Extension(k.clone())),
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename = "WireFacetKind")]
enum WireFacetKindRepr<WK> {
    Builtin(WireBuiltinFacetKind),
    Extension(WK),
}

#[derive(Serialize, Deserialize)]
#[serde(rename = "WireFacetChange")]
enum WireFacetChangeRepr<WE, WK> {
    Set(WireFacetRepr<WE>),
    Clear(WireFacetKindRepr<WK>),
}

impl<E> Serialize for WireFacetChange<E>
where
    E: WireExtension,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let repr = match self {
            Self::Set(WireFacet::Builtin(facet)) => {
                WireFacetChangeRepr::Set(WireFacetRepr::Builtin(*facet))
            }
            Self::Set(WireFacet::Extension(facet)) => {
                WireFacetChangeRepr::Set(WireFacetRepr::Extension(facet.to_wire_value()))
            }
            Self::Clear(WireFacetKind::Builtin(kind)) => {
                WireFacetChangeRepr::Clear(WireFacetKindRepr::Builtin(*kind))
            }
            Self::Clear(WireFacetKind::Extension(kind)) => {
                WireFacetChangeRepr::Clear(WireFacetKindRepr::Extension(E::to_wire_kind(kind)))
            }
        };
        repr.serialize(serializer)
    }
}

impl<'de, E> Deserialize<'de> for WireFacetChange<E>
where
    E: WireExtension,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let repr = WireFacetChangeRepr::<E::WireValue, E::WireKind>::deserialize(deserializer)?;
        match repr {
            WireFacetChangeRepr::Set(WireFacetRepr::Builtin(facet)) => {
                Ok(Self::Set(WireFacet::Builtin(facet)))
            }
            WireFacetChangeRepr::Set(WireFacetRepr::Extension(wire)) => E::from_wire_value(wire)
                .map(|facet| Self::Set(WireFacet::Extension(facet)))
                .map_err(de::Error::custom),
            WireFacetChangeRepr::Clear(WireFacetKindRepr::Builtin(kind)) => {
                Ok(Self::Clear(WireFacetKind::Builtin(kind)))
            }
            WireFacetChangeRepr::Clear(WireFacetKindRepr::Extension(wire)) => {
                E::from_wire_kind(wire)
                    .map(|kind| Self::Clear(WireFacetKind::Extension(kind)))
                    .map_err(de::Error::custom)
            }
        }
    }
}

/// Explicit Serde adapter for optional resource fields so nullable resource
/// types such as `()` or `Option<T>` never collapse `Some(())` and `None` into
/// the same `null` wire representation in self-describing formats like JSON and
/// CBOR.
pub(crate) mod tagged_optional_resource {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize)]
    #[serde(rename = "WireOptionalResource")]
    enum TaggedRef<'a, R> {
        None,
        Some(&'a R),
    }

    #[derive(Deserialize)]
    #[serde(rename = "WireOptionalResource")]
    enum TaggedOwned<R> {
        None,
        Some(R),
    }

    pub(crate) fn serialize<R, S>(value: &Option<R>, serializer: S) -> Result<S::Ok, S::Error>
    where
        R: Serialize,
        S: Serializer,
    {
        match value {
            None => TaggedRef::<R>::None.serialize(serializer),
            Some(resource) => TaggedRef::Some(resource).serialize(serializer),
        }
    }

    pub(crate) fn deserialize<'de, R, D>(deserializer: D) -> Result<Option<R>, D::Error>
    where
        R: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        match TaggedOwned::<R>::deserialize(deserializer)? {
            TaggedOwned::None => Ok(None),
            TaggedOwned::Some(resource) => Ok(Some(resource)),
        }
    }
}

/// Portable wire representation of [`ruthere_core::PresenceAddress`].
///
/// [`Self::resource`] serializes with an explicit `None` / `Some(resource)`
/// tag so nullable resource types such as `()` or `Option<T>` remain distinct
/// in formats like JSON and CBOR.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(bound(
    serialize = "S: Serialize, C: Serialize, R: Serialize",
    deserialize = "S: Deserialize<'de>, C: Deserialize<'de>, R: Deserialize<'de>"
))]
pub struct WireAddress<S, C, R> {
    /// Subject whose presence is described.
    pub subject: S,
    /// Context where that presence is meaningful.
    pub context: C,
    /// Optional resource contributing to the subject's presence in this context.
    #[serde(with = "tagged_optional_resource")]
    pub resource: Option<R>,
}

impl<S, C, R> WireAddress<S, C, R> {
    /// Creates a new wire address.
    #[must_use]
    pub const fn new(subject: S, context: C, resource: Option<R>) -> Self {
        Self {
            subject,
            context,
            resource,
        }
    }
}

impl<S, C, R> From<PresenceAddress<S, C, R>> for WireAddress<S, C, R> {
    fn from(value: PresenceAddress<S, C, R>) -> Self {
        Self {
            subject: value.subject,
            context: value.context,
            resource: value.resource,
        }
    }
}

impl<S, C, R> From<WireAddress<S, C, R>> for PresenceAddress<S, C, R> {
    fn from(value: WireAddress<S, C, R>) -> Self {
        Self::new(value.subject, value.context, value.resource)
    }
}

impl<S: Clone, C: Clone, R: Clone> WireAddress<S, C, R> {
    /// Converts a borrowed canonical address into its wire representation.
    #[must_use]
    pub fn from_canonical(value: &PresenceAddress<S, C, R>) -> Self {
        Self {
            subject: value.subject.clone(),
            context: value.context.clone(),
            resource: value.resource.clone(),
        }
    }
}

/// Convenience alias for the [`WireAddress`] of a [`PresenceSchema`].
pub type WireSchemaAddress<Sc> = WireAddress<
    <Sc as PresenceSchema>::Subject,
    <Sc as PresenceSchema>::Context,
    <Sc as PresenceSchema>::Resource,
>;

/// Portable wire representation of [`ruthere::PresenceEntryKey`].
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct WireEntryKey<S, C, R, I> {
    /// Addressed presence scope.
    pub address: WireAddress<S, C, R>,
    /// Origin that produced the stored facts.
    pub origin: I,
}

impl<S, C, R, I> WireEntryKey<S, C, R, I> {
    /// Creates a new wire entry key.
    #[must_use]
    pub const fn new(address: WireAddress<S, C, R>, origin: I) -> Self {
        Self { address, origin }
    }
}

impl<S, C, R, I> From<PresenceEntryKey<S, C, R, I>> for WireEntryKey<S, C, R, I> {
    fn from(value: PresenceEntryKey<S, C, R, I>) -> Self {
        Self {
            address: WireAddress::from(value.address),
            origin: value.origin,
        }
    }
}

impl<S, C, R, I> From<WireEntryKey<S, C, R, I>> for PresenceEntryKey<S, C, R, I> {
    fn from(value: WireEntryKey<S, C, R, I>) -> Self {
        Self::new(PresenceAddress::from(value.address), value.origin)
    }
}

impl<S: Clone, C: Clone, R: Clone, I: Clone> WireEntryKey<S, C, R, I> {
    /// Converts a borrowed canonical entry key into its wire representation.
    #[must_use]
    pub fn from_canonical(value: &PresenceEntryKey<S, C, R, I>) -> Self {
        Self {
            address: WireAddress::from_canonical(&value.address),
            origin: value.origin.clone(),
        }
    }
}

/// Convenience alias for the [`WireEntryKey`] of a [`PresenceSchema`].
pub type WireSchemaEntryKey<Sc> = WireEntryKey<
    <Sc as PresenceSchema>::Subject,
    <Sc as PresenceSchema>::Context,
    <Sc as PresenceSchema>::Resource,
    <Sc as PresenceSchema>::Origin,
>;
