// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

#![no_std]

//! Semantic core types for scoped, time-sensitive presence facts (`#![no_std]` + `alloc`).
//!
//! `ruthere_core` is the dependency-free vocabulary shared across the `ruthere`
//! workspace. Depend on it directly when building lightweight publishers or
//! shared domain-model crates that construct [`PresenceUpdate`] values without
//! needing an in-memory store.
//!
//! # Choosing a Crate
//!
//! | Crate | What it provides | When to use it |
//! |---|---|---|
//! | **`ruthere_core`** (this crate) | Schemas, addresses, timestamps, expiry, visibility labels, facets, updates, snapshots, and [`PresenceBeacon`] | Lightweight publishers or domain crates that only construct updates or inspect snapshots |
//! | **`ruthere`** | Re-exports `ruthere_core` plus `InMemoryStore`, projections, visibility filtering, watcher cursors, and `PresenceServer` | Most in-process applications (only one dependency needed) |
//! | **`ruthere_wire`** | Versioned (`v1`) Serde DTOs, `WireLimits` validation, `WatchHost`, `BoundedWatchQueue`, `RemoteReplica`, and `AsyncWatcher` | Cross-process / networked replication over any transport |
//!
//! # How the Types Fit Together
//!
//! 1. **Define your domain axes once** by implementing [`PresenceSchema`] on a
//!    zero-sized marker struct (or inline with [`Schema`] for prototypes and
//!    tests).
//! 2. **Address presence** with [`PresenceAddress`] (`subject`, `context`, and
//!    optional `resource`) plus a separate `origin` identifying who asserted
//!    the facts. One subject can have multiple concurrent resources and
//!    multiple independent observers without collapsing into one status bit.
//! 3. **Build updates** directly with [`PresenceUpdate::new`] or repeatedly
//!    for one source via [`PresenceBeacon`] and [`ExpiryPolicy`], then pass
//!    those updates to a store, server, or wire layer.
//! 4. **Inspect materialized state** through [`PresenceSnapshot`] values
//!    returned by stores and remote replicas, using built-in accessors
//!    ([`PresenceSnapshot::availability`], [`PresenceSnapshot::activity`],
//!    [`PresenceSnapshot::last_seen`]) and [`PresenceSnapshot::extension_facets`].
//!
//! `ruthere_core` intentionally does not own store sequencing, watcher
//! cursors, visibility policy evaluation, serialization, or transport.
//!
//! # Example: Custom Schema, Extension Facet, and Beacon
//!
//! ```
//! use ruthere_core::{
//!     Activity, Availability, ExpiryPolicy, ExtensionFacet, PresenceAddress, PresenceBeacon,
//!     PresenceSchema, Timestamp, Visibility,
//! };
//!
//! #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
//! enum WorkspaceFacetKind {
//!     Focus,
//! }
//!
//! #[derive(Clone, Debug, Eq, PartialEq)]
//! enum WorkspaceFacet {
//!     Focus(&'static str),
//! }
//!
//! impl ExtensionFacet for WorkspaceFacet {
//!     type Kind = WorkspaceFacetKind;
//!
//!     fn kind(&self) -> Self::Kind {
//!         match self {
//!             Self::Focus(_) => WorkspaceFacetKind::Focus,
//!         }
//!     }
//! }
//!
//! // Zero-sized schema marker; it does not need to derive Clone/Debug/Eq/Hash.
//! struct WorkspaceSchema;
//!
//! impl PresenceSchema for WorkspaceSchema {
//!     type Subject = &'static str;
//!     type Context = &'static str;
//!     type Resource = &'static str;
//!     type Origin = &'static str;
//!     type Visibility = &'static str;
//!     type Extension = WorkspaceFacet;
//! }
//!
//! let beacon = PresenceBeacon::<WorkspaceSchema>::new(
//!     PresenceAddress::new("alice", "repo/ruthere", Some("editor-tab")),
//!     "session/ide",
//! )
//! .with_visibility(Visibility::Restricted("team"))
//! .with_expiry_policy(ExpiryPolicy::After(60_000));
//!
//! let update = beacon
//!     .heartbeat_at(Timestamp::new(1_000))
//!     .set_availability(Availability::Available)
//!     .set_activity(Activity::Editing)
//!     .set_extension(WorkspaceFacet::Focus("reviewing-pr"));
//!
//! assert_eq!(update.observed_at, Timestamp::new(1_000));
//! assert_eq!(update.changes.len(), 4);
//! ```

extern crate alloc;

pub mod beacon;

pub use beacon::{ExpiryPolicy, PresenceBeacon};

use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt::{self, Debug};
use core::hash::{Hash, Hasher};
use core::marker::PhantomData;

/// Key types accepted by the core presence model.
///
/// Automatically implemented for every type that implements
/// `Clone + Debug + Eq + Hash`—applications never implement this trait
/// manually. Any domain identifier (integers, UUIDs, newtypes, strings, enums)
/// works directly as a [`PresenceSchema`] `Subject`, `Context`, `Resource`,
/// `Origin`, or [`ExtensionFacet::Kind`].
pub trait PresenceKey: Clone + Debug + Eq + Hash {}

impl<T> PresenceKey for T where T: Clone + Debug + Eq + Hash {}

/// A zero-variant placeholder used when a schema does not need custom
/// [`ExtensionFacet`]s.
///
/// `Never` is the default `E` type parameter on [`Schema`] and can be assigned
/// to `type Extension = Never;` when implementing [`PresenceSchema`] manually.
/// `ruthere_wire` also implements `WireExtension` for `Never` out of the box.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Never {}

/// Application-defined extension facets stored alongside built-in presence
/// facets ([`Availability`], [`Activity`], and `LastSeen`).
///
/// Each extension facet reports a stable [`Self::Kind`]. Stores retain at most
/// one materialized facet per kind on any `(address, origin)` entry: asserting
/// a new value with the same kind replaces the previous value, and calling
/// [`PresenceUpdate::clear_extension`] with that kind removes it.
///
/// Extension facets implement [`PartialEq`] so stores can distinguish semantic
/// facet transitions from idempotent liveness refreshes.
///
/// # Example
///
/// ```
/// use ruthere_core::ExtensionFacet;
///
/// #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
/// enum FacetKind {
///     CursorLine,
/// }
///
/// #[derive(Clone, Debug, Eq, PartialEq)]
/// enum EditorFacet {
///     CursorLine(u32),
/// }
///
/// impl ExtensionFacet for EditorFacet {
///     type Kind = FacetKind;
///
///     fn kind(&self) -> Self::Kind {
///         match self {
///             Self::CursorLine(_) => FacetKind::CursorLine,
///         }
///     }
/// }
/// ```
pub trait ExtensionFacet: Clone + PartialEq {
    /// A stable kind identifier used to replace or clear a previously asserted
    /// facet (for example via [`PresenceUpdate::clear_extension`]).
    type Kind: PresenceKey;

    /// Returns the kind discriminant of this extension facet.
    fn kind(&self) -> Self::Kind;
}

impl ExtensionFacet for Never {
    type Kind = Self;

    fn kind(&self) -> Self::Kind {
        match *self {}
    }
}

/// Schema bundling the six application-defined type axes for a presence domain.
///
/// Applications typically define a zero-sized marker struct implementing
/// `PresenceSchema` once, then parameterize [`PresenceUpdate`],
/// [`PresenceSnapshot`], stores, servers, beacons, and policies by that single
/// schema type instead of repeating six generic parameters.
///
/// Types parameterized by a `PresenceSchema` implement standard traits such as
/// [`Clone`], [`Debug`], [`PartialEq`], [`Eq`], [`Hash`], [`Send`], and
/// [`Sync`] based solely on the associated types—the schema marker type itself
/// does not need to derive or implement any of those traits.
///
/// For quick prototypes or tests that prefer inline type parameters, use
/// [`Schema`].
pub trait PresenceSchema {
    /// Subject identifier type.
    type Subject: PresenceKey;
    /// Context identifier type.
    type Context: PresenceKey;
    /// Resource identifier type.
    type Resource: PresenceKey;
    /// Origin identifier type.
    type Origin: PresenceKey;
    /// Application-defined restricted visibility label type.
    type Visibility: Clone + PartialEq;
    /// Application-defined extension facet type (use [`Never`] when unused).
    type Extension: ExtensionFacet;
}

type SchemaMarker<S, C, R, I, V, E> = fn() -> (S, C, R, I, V, E);

/// Inline [`PresenceSchema`] adapter for quick prototypes and tests.
///
/// Use `Schema<S, C, R, I, V, E>` when you want to supply the six presence axes
/// inline without declaring a dedicated schema marker type.
pub struct Schema<S, C, R, I, V, E = Never>(PhantomData<SchemaMarker<S, C, R, I, V, E>>);

impl<S, C, R, I, V, E> Clone for Schema<S, C, R, I, V, E> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S, C, R, I, V, E> Copy for Schema<S, C, R, I, V, E> {}

impl<S, C, R, I, V, E> Default for Schema<S, C, R, I, V, E> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

impl<S, C, R, I, V, E> Debug for Schema<S, C, R, I, V, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Schema").finish()
    }
}

impl<S, C, R, I, V, E> PartialEq for Schema<S, C, R, I, V, E> {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl<S, C, R, I, V, E> Eq for Schema<S, C, R, I, V, E> {}

impl<S, C, R, I, V, E> PartialOrd for Schema<S, C, R, I, V, E> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<S, C, R, I, V, E> Ord for Schema<S, C, R, I, V, E> {
    fn cmp(&self, _other: &Self) -> Ordering {
        Ordering::Equal
    }
}

impl<S, C, R, I, V, E> Hash for Schema<S, C, R, I, V, E> {
    fn hash<H: Hasher>(&self, _state: &mut H) {}
}

impl<S, C, R, I, V, E> PresenceSchema for Schema<S, C, R, I, V, E>
where
    S: PresenceKey,
    C: PresenceKey,
    R: PresenceKey,
    I: PresenceKey,
    V: Clone + PartialEq,
    E: ExtensionFacet,
{
    type Subject = S;
    type Context = C;
    type Resource = R;
    type Origin = I;
    type Visibility = V;
    type Extension = E;
}

/// Convenience alias for the [`PresenceAddress`] of a [`PresenceSchema`].
///
/// Pass this to [`PresenceBeacon::new`], [`PresenceUpdate::new`], store
/// address lookups, and entry-key constructors.
pub type SchemaAddress<Sc> = PresenceAddress<
    <Sc as PresenceSchema>::Subject,
    <Sc as PresenceSchema>::Context,
    <Sc as PresenceSchema>::Resource,
>;

/// A monotonic or wall-clock timestamp supplied by the embedding application.
///
/// `ruthere_core` only requires timestamps to be totally ordered. Callers
/// supply timestamps from their own clock (for example Unix milliseconds,
/// monotonic milliseconds, or logical ticks) and pass them to
/// [`PresenceUpdate::new`], [`PresenceBeacon::update_at`],
/// [`PresenceBeacon::heartbeat_at`], [`Expiry::At`], and store expiry passes.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Timestamp(u64);

impl Timestamp {
    /// Creates a timestamp from its raw integer representation.
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the raw integer representation of the timestamp.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Expiry attached to [`PresenceUpdate`]s and materialized
/// [`PresenceSnapshot`]s.
///
/// Usually constructed via [`ExpiryPolicy::resolve`] inside a
/// [`PresenceBeacon`], or explicitly via [`Expiry::At`] / [`Expiry::Never`].
/// Stores do not evict expired entries implicitly during reads; the embedding
/// application advances expiry explicitly (for example by scheduling
/// `store.expire(now)` from `store.next_expiry()`).
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Expiry {
    /// The asserted presence does not expire automatically.
    Never,
    /// The asserted presence expires once `now >= deadline` (inclusive).
    At(Timestamp),
}

impl Expiry {
    /// Returns `true` when this expiry has elapsed by `now` (`deadline <= now`).
    #[must_use]
    pub const fn is_expired_by(self, now: Timestamp) -> bool {
        match self {
            Self::Never => false,
            Self::At(deadline) => deadline.get() <= now.get(),
        }
    }
}

/// A visibility label carried by [`PresenceUpdate`]s and [`PresenceSnapshot`]s.
///
/// Attach a label via [`PresenceBeacon::with_visibility`] or
/// [`PresenceUpdate::new`]. `ruthere_core` does not interpret the `Restricted`
/// payload or enforce access control; callers supply a `VisibilityPolicy` to
/// filtered store reads and watcher polling in `ruthere`.
#[derive(Clone, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Visibility<V> {
    /// Visible without further policy checks.
    #[default]
    Public,
    /// Visible only under an embedding-defined visibility label.
    Restricted(V),
    /// Not intended for observation outside the asserting origin.
    Private,
}

/// Built-in availability state for a subject.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Availability {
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

/// Built-in coarse-grained activity state for a subject.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Activity {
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

/// The kind of a built-in facet.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum BuiltinFacetKind {
    /// The facet stores [`Availability`].
    Availability,
    /// The facet stores [`Activity`].
    Activity,
    /// The facet stores a last-seen [`Timestamp`].
    LastSeen,
}

/// Closed built-in presence facets supported by the core.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum BuiltinFacet {
    /// Availability state.
    Availability(Availability),
    /// Activity state.
    Activity(Activity),
    /// Last observed activity time.
    LastSeen(Timestamp),
}

impl BuiltinFacet {
    /// Returns the kind of this built-in facet.
    #[must_use]
    pub const fn kind(self) -> BuiltinFacetKind {
        match self {
            Self::Availability(..) => BuiltinFacetKind::Availability,
            Self::Activity(..) => BuiltinFacetKind::Activity,
            Self::LastSeen(..) => BuiltinFacetKind::LastSeen,
        }
    }
}

/// The kind of a presence facet, including application-defined extensions.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum PresenceFacetKind<K = Never> {
    /// A built-in facet kind.
    Builtin(BuiltinFacetKind),
    /// An application-defined facet kind.
    Extension(K),
}

impl<K> PresenceFacetKind<K> {
    /// Returns the built-in kind when this is a built-in facet.
    #[must_use]
    pub fn builtin(self) -> Option<BuiltinFacetKind> {
        match self {
            Self::Builtin(kind) => Some(kind),
            Self::Extension(..) => None,
        }
    }
}

/// A single presence facet, either built in or application defined.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum PresenceFacet<E = Never> {
    /// A built-in facet.
    Builtin(BuiltinFacet),
    /// An application-defined facet.
    Extension(E),
}

impl<E> PresenceFacet<E>
where
    E: ExtensionFacet,
{
    /// Returns the kind of this facet.
    #[must_use]
    pub fn kind(&self) -> PresenceFacetKind<E::Kind> {
        match self {
            Self::Builtin(facet) => PresenceFacetKind::Builtin(facet.kind()),
            Self::Extension(facet) => PresenceFacetKind::Extension(facet.kind()),
        }
    }
}

/// A change applied within a presence update.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum FacetChange<E = Never>
where
    E: ExtensionFacet,
{
    /// Asserts or replaces a facet for the current update scope.
    Set(PresenceFacet<E>),
    /// Clears a previously asserted facet of the given kind.
    Clear(PresenceFacetKind<E::Kind>),
}

impl<E> FacetChange<E>
where
    E: ExtensionFacet,
{
    /// Creates a change that sets a built-in facet.
    #[must_use]
    pub fn set_builtin(facet: BuiltinFacet) -> Self {
        Self::Set(PresenceFacet::Builtin(facet))
    }

    /// Creates a change that sets an extension facet.
    #[must_use]
    pub fn set_extension(facet: E) -> Self {
        Self::Set(PresenceFacet::Extension(facet))
    }

    /// Creates a change that clears a built-in facet kind.
    #[must_use]
    pub fn clear_builtin(kind: BuiltinFacetKind) -> Self {
        Self::Clear(PresenceFacetKind::Builtin(kind))
    }

    /// Creates a change that clears an extension facet kind.
    #[must_use]
    pub fn clear_extension(kind: E::Kind) -> Self {
        Self::Clear(PresenceFacetKind::Extension(kind))
    }
}

/// The addressed scope of a presence update or snapshot.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PresenceAddress<S, C, R> {
    /// The subject whose presence is described.
    pub subject: S,
    /// The context where that presence is meaningful.
    pub context: C,
    /// An optional resource whose state contributes to the subject's presence in
    /// this context.
    ///
    /// A resource may be directly owned by the subject, associated with the
    /// subject, shared, delegated, or externally observed. The core does not
    /// impose ownership semantics on this axis.
    pub resource: Option<R>,
}

impl<S, C, R> PresenceAddress<S, C, R> {
    /// Creates a new addressed presence scope.
    #[must_use]
    pub const fn new(subject: S, context: C, resource: Option<R>) -> Self {
        Self {
            subject,
            context,
            resource,
        }
    }
}

/// A published batch of sparse facet changes from one origin for one addressed
/// scope.
///
/// # Where to Get One and Where It Goes
///
/// - **Construct** one directly with [`Self::new`] or repeatedly for a single
///   source with [`PresenceBeacon::update_at`] / [`PresenceBeacon::heartbeat_at`].
/// - **Chain** built-in or extension edits via [`Self::set_availability`],
///   [`Self::set_activity`], [`Self::set_last_seen`], [`Self::set_extension`],
///   and the corresponding `clear_*` helpers.
/// - **Publish** it into `ruthere::InMemoryStore::publish`,
///   `ruthere::PresenceServer::receive`, `ruthere_wire::watch::WatchHost::receive`,
///   or convert it to a portable DTO with `ruthere_wire::v1::WireUpdate::from_canonical`.
///
/// # Sparse Update Semantics
///
/// Updates are sparse patches, not full replacements: facet kinds omitted from
/// [`Self::changes`] keep their previously stored values on an existing
/// `(address, origin)` entry. Use `clear_*` to remove an earlier facet. If
/// multiple changes in [`Self::changes`] target the same facet kind, stores
/// reduce them to the effective final operation for that kind.
pub struct PresenceUpdate<Sc>
where
    Sc: PresenceSchema,
{
    /// The scope of the asserted presence.
    pub address: SchemaAddress<Sc>,
    /// The origin that observed or published this update.
    ///
    /// The origin is provenance, not ownership: it may be the subject's own
    /// client, a bridge, a shared system, or another observer.
    pub origin: Sc::Origin,
    /// The visibility label carried by the update.
    pub visibility: Visibility<Sc::Visibility>,
    /// When the origin observed or asserted the update.
    pub observed_at: Timestamp,
    /// When the update should expire.
    pub expiry: Expiry,
    /// The facet changes carried by this update.
    pub changes: Vec<FacetChange<Sc::Extension>>,
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> Clone for PresenceUpdate<Sc>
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

impl<Sc> Debug for PresenceUpdate<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PresenceUpdate")
            .field("address", &self.address)
            .field("origin", &self.origin)
            .field("visibility", &self.visibility)
            .field("observed_at", &self.observed_at)
            .field("expiry", &self.expiry)
            .field("changes", &self.changes)
            .finish()
    }
}

impl<Sc> PartialEq for PresenceUpdate<Sc>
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

impl<Sc> Eq for PresenceUpdate<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
    Sc::Extension: Eq,
{
}

impl<Sc> Hash for PresenceUpdate<Sc>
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

impl<Sc> PresenceUpdate<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates an empty presence update for the given scope and metadata.
    #[must_use]
    pub fn new(
        address: SchemaAddress<Sc>,
        origin: Sc::Origin,
        visibility: Visibility<Sc::Visibility>,
        observed_at: Timestamp,
        expiry: Expiry,
    ) -> Self {
        Self {
            address,
            origin,
            visibility,
            observed_at,
            expiry,
            changes: Vec::new(),
            schema: PhantomData,
        }
    }

    /// Appends a facet change and returns the updated value.
    #[must_use]
    pub fn with_change(mut self, change: FacetChange<Sc::Extension>) -> Self {
        self.changes.push(change);
        self
    }

    /// Appends a change that sets a built-in facet.
    #[must_use]
    pub fn set_builtin(self, facet: BuiltinFacet) -> Self {
        self.with_change(FacetChange::set_builtin(facet))
    }

    /// Appends a change that sets an extension facet.
    #[must_use]
    pub fn set_extension(self, facet: Sc::Extension) -> Self {
        self.with_change(FacetChange::set_extension(facet))
    }

    /// Appends a change that clears a built-in facet kind.
    #[must_use]
    pub fn clear_builtin(self, kind: BuiltinFacetKind) -> Self {
        self.with_change(FacetChange::clear_builtin(kind))
    }

    /// Appends a change that clears an extension facet kind.
    #[must_use]
    pub fn clear_extension(self, kind: <Sc::Extension as ExtensionFacet>::Kind) -> Self {
        self.with_change(FacetChange::clear_extension(kind))
    }

    /// Appends a change that sets availability.
    #[must_use]
    pub fn set_availability(self, value: Availability) -> Self {
        self.set_builtin(BuiltinFacet::Availability(value))
    }

    /// Appends a change that sets activity.
    #[must_use]
    pub fn set_activity(self, value: Activity) -> Self {
        self.set_builtin(BuiltinFacet::Activity(value))
    }

    /// Appends a change that sets last-seen time.
    #[must_use]
    pub fn set_last_seen(self, value: Timestamp) -> Self {
        self.set_builtin(BuiltinFacet::LastSeen(value))
    }

    /// Appends a change that clears availability.
    #[must_use]
    pub fn clear_availability(self) -> Self {
        self.clear_builtin(BuiltinFacetKind::Availability)
    }

    /// Appends a change that clears activity.
    #[must_use]
    pub fn clear_activity(self) -> Self {
        self.clear_builtin(BuiltinFacetKind::Activity)
    }

    /// Appends a change that clears last-seen time.
    #[must_use]
    pub fn clear_last_seen(self) -> Self {
        self.clear_builtin(BuiltinFacetKind::LastSeen)
    }
}

/// A materialized current view of presence for one `(address, origin)` entry.
///
/// # Where You Get One
///
/// Applications normally receive `PresenceSnapshot` values from read APIs
/// rather than constructing them directly:
///
/// - `ruthere::InMemoryStore` (`snapshot`, `snapshots_in_context`,
///   `snapshots_for_subject`, `snapshots_in_scope`, and their `*_visible`
///   counterparts),
/// - `ruthere::SubjectPresenceSummary::resources` and `dominant_snapshot()`,
/// - `ruthere::StoreChangeKind::Revealed` when a hidden entry becomes visible
///   to a filtered watcher, and
/// - `ruthere_wire::watch::RemoteReplica` (`snapshot`, `snapshots`,
///   `snapshots_in_context`, `snapshots_for_subject`, `snapshots_for_address`).
///
/// Store- and replica-produced snapshots contain at most one materialized facet
/// per [`PresenceFacetKind`], ordered canonically with built-in facets first
/// ([`Availability`], [`Activity`], `LastSeen`) followed by application-defined
/// extension facets in deterministic first-insertion order. Use the typed
/// accessors ([`Self::availability`], [`Self::activity`], [`Self::last_seen`],
/// [`Self::extension_facets`]) to read facets without scanning [`Self::facets`]
/// manually.
pub struct PresenceSnapshot<Sc>
where
    Sc: PresenceSchema,
{
    /// The scope of the materialized presence.
    pub address: SchemaAddress<Sc>,
    /// The origin whose published facts materialized into this snapshot.
    ///
    /// This remains distinct from both the subject and the optional resource.
    pub origin: Sc::Origin,
    /// The carried visibility label.
    pub visibility: Visibility<Sc::Visibility>,
    /// The most recent observation time represented by the snapshot.
    pub observed_at: Timestamp,
    /// The expiry attached to the snapshot.
    pub expiry: Expiry,
    /// The current materialized facets.
    pub facets: Vec<PresenceFacet<Sc::Extension>>,
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> Clone for PresenceSnapshot<Sc>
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

impl<Sc> Debug for PresenceSnapshot<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PresenceSnapshot")
            .field("address", &self.address)
            .field("origin", &self.origin)
            .field("visibility", &self.visibility)
            .field("observed_at", &self.observed_at)
            .field("expiry", &self.expiry)
            .field("facets", &self.facets)
            .finish()
    }
}

impl<Sc> PartialEq for PresenceSnapshot<Sc>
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

impl<Sc> Eq for PresenceSnapshot<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
    Sc::Extension: Eq,
{
}

impl<Sc> Hash for PresenceSnapshot<Sc>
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

impl<Sc> PresenceSnapshot<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates an empty snapshot for the given scope and metadata.
    #[must_use]
    pub fn new(
        address: SchemaAddress<Sc>,
        origin: Sc::Origin,
        visibility: Visibility<Sc::Visibility>,
        observed_at: Timestamp,
        expiry: Expiry,
    ) -> Self {
        Self {
            address,
            origin,
            visibility,
            observed_at,
            expiry,
            facets: Vec::new(),
            schema: PhantomData,
        }
    }

    /// Replaces the materialized facets on this snapshot and returns it.
    #[must_use]
    pub fn with_facets(mut self, facets: Vec<PresenceFacet<Sc::Extension>>) -> Self {
        self.facets = facets;
        self
    }

    /// Appends a facet and returns the updated value.
    #[must_use]
    pub fn with_facet(mut self, facet: PresenceFacet<Sc::Extension>) -> Self {
        self.facets.push(facet);
        self
    }

    /// Appends a built-in facet and returns the updated value.
    #[must_use]
    pub fn with_builtin(self, facet: BuiltinFacet) -> Self {
        self.with_facet(PresenceFacet::Builtin(facet))
    }

    /// Appends an extension facet and returns the updated value.
    #[must_use]
    pub fn with_extension(self, facet: Sc::Extension) -> Self {
        self.with_facet(PresenceFacet::Extension(facet))
    }

    /// Returns the materialized built-in availability, if present.
    #[must_use]
    pub fn availability(&self) -> Option<Availability> {
        self.facets.iter().find_map(|facet| match facet {
            PresenceFacet::Builtin(BuiltinFacet::Availability(value)) => Some(*value),
            PresenceFacet::Builtin(..) | PresenceFacet::Extension(..) => None,
        })
    }

    /// Returns the materialized built-in activity, if present.
    #[must_use]
    pub fn activity(&self) -> Option<Activity> {
        self.facets.iter().find_map(|facet| match facet {
            PresenceFacet::Builtin(BuiltinFacet::Activity(value)) => Some(*value),
            PresenceFacet::Builtin(..) | PresenceFacet::Extension(..) => None,
        })
    }

    /// Returns the materialized built-in last-seen timestamp, if present.
    #[must_use]
    pub fn last_seen(&self) -> Option<Timestamp> {
        self.facets.iter().find_map(|facet| match facet {
            PresenceFacet::Builtin(BuiltinFacet::LastSeen(value)) => Some(*value),
            PresenceFacet::Builtin(..) | PresenceFacet::Extension(..) => None,
        })
    }

    /// Returns `true` when this snapshot's [`Self::expiry`] deadline has
    /// elapsed by `now`.
    ///
    /// Equivalent to `self.expiry.is_expired_by(now)`.
    #[must_use]
    pub const fn is_expired_by(&self, now: Timestamp) -> bool {
        self.expiry.is_expired_by(now)
    }

    /// Returns the materialized application-defined extension facet matching
    /// `kind`, if present.
    ///
    /// Direct sibling to [`Self::availability`], [`Self::activity`], and
    /// [`Self::last_seen`] for schemas with custom [`ExtensionFacet`] types.
    #[must_use]
    pub fn extension_facet(
        &self,
        kind: &<Sc::Extension as ExtensionFacet>::Kind,
    ) -> Option<&Sc::Extension> {
        self.extension_facets().find(|facet| &facet.kind() == kind)
    }

    /// Returns an iterator over all materialized application-defined extension
    /// facets on this snapshot.
    pub fn extension_facets(&self) -> impl Iterator<Item = &Sc::Extension> {
        self.facets.iter().filter_map(|facet| match facet {
            PresenceFacet::Extension(value) => Some(value),
            PresenceFacet::Builtin(..) => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use core::fmt::Debug;
    use core::hash::Hash;

    use super::{
        Activity, Availability, BuiltinFacet, BuiltinFacetKind, Expiry, ExtensionFacet, Never,
        PresenceAddress, PresenceFacet, PresenceFacetKind, PresenceSchema, PresenceSnapshot,
        PresenceUpdate, Schema, Timestamp, Visibility,
    };

    #[derive(Clone, Debug, Eq, Hash, PartialEq)]
    enum DemoFacet {
        Focus(u64),
    }

    #[derive(Clone, Debug, Eq, Hash, PartialEq)]
    enum DemoFacetKind {
        Focus,
    }

    impl ExtensionFacet for DemoFacet {
        type Kind = DemoFacetKind;

        fn kind(&self) -> Self::Kind {
            match self {
                Self::Focus(..) => DemoFacetKind::Focus,
            }
        }
    }

    struct BareSchema;

    impl PresenceSchema for BareSchema {
        type Subject = u64;
        type Context = u64;
        type Resource = u64;
        type Origin = u64;
        type Visibility = &'static str;
        type Extension = DemoFacet;
    }

    #[test]
    fn builtin_facet_reports_its_kind() {
        assert_eq!(
            BuiltinFacet::Availability(Availability::Busy).kind(),
            BuiltinFacetKind::Availability
        );
        assert_eq!(
            BuiltinFacet::Activity(Activity::Editing).kind(),
            BuiltinFacetKind::Activity
        );
        assert_eq!(
            BuiltinFacet::LastSeen(Timestamp::new(9)).kind(),
            BuiltinFacetKind::LastSeen
        );
    }

    #[test]
    fn extension_facet_reports_its_kind() {
        let facet = PresenceFacet::Extension(DemoFacet::Focus(42));

        assert_eq!(
            facet.kind(),
            PresenceFacetKind::Extension(DemoFacetKind::Focus)
        );
    }

    #[test]
    fn expiry_reports_when_deadline_has_elapsed() {
        assert!(!Expiry::Never.is_expired_by(Timestamp::new(10)));
        assert!(!Expiry::At(Timestamp::new(11)).is_expired_by(Timestamp::new(10)));
        assert!(Expiry::At(Timestamp::new(10)).is_expired_by(Timestamp::new(10)));
        assert!(Expiry::At(Timestamp::new(9)).is_expired_by(Timestamp::new(10)));
    }

    #[test]
    fn snapshot_accessors_find_materialized_builtins() {
        type DemoSchema = Schema<u64, u64, u64, u64, (), DemoFacet>;

        let snapshot = PresenceSnapshot::<DemoSchema>::new(
            PresenceAddress::new(1_u64, 7_u64, Some(3_u64)),
            99_u64,
            Visibility::Public,
            Timestamp::new(12),
            Expiry::At(Timestamp::new(20)),
        )
        .with_builtin(BuiltinFacet::Availability(Availability::Available))
        .with_builtin(BuiltinFacet::Activity(Activity::Observing))
        .with_builtin(BuiltinFacet::LastSeen(Timestamp::new(11)))
        .with_extension(DemoFacet::Focus(5));

        assert_eq!(snapshot.availability(), Some(Availability::Available));
        assert_eq!(snapshot.activity(), Some(Activity::Observing));
        assert_eq!(snapshot.last_seen(), Some(Timestamp::new(11)));
        assert!(!snapshot.is_expired_by(Timestamp::new(19)));
        assert!(snapshot.is_expired_by(Timestamp::new(20)));
        assert_eq!(
            snapshot.extension_facet(&DemoFacetKind::Focus),
            Some(&DemoFacet::Focus(5))
        );
        assert_eq!(
            snapshot.extension_facets().collect::<alloc::vec::Vec<_>>(),
            alloc::vec![&DemoFacet::Focus(5)]
        );
    }

    #[test]
    fn update_builder_preserves_scope_and_changes() {
        type PlainSchema = Schema<u64, u64, u64, u64, &'static str, Never>;

        let update = PresenceUpdate::<PlainSchema>::new(
            PresenceAddress::new(10_u64, 20_u64, None::<u64>),
            30_u64,
            Visibility::Restricted("team-a"),
            Timestamp::new(40),
            Expiry::Never,
        )
        .set_availability(Availability::Away)
        .clear_last_seen();

        assert_eq!(update.address.subject, 10);
        assert_eq!(update.address.context, 20);
        assert_eq!(update.address.resource, None);
        assert_eq!(update.observed_at, Timestamp::new(40));
        assert_eq!(update.changes.len(), 2);
    }

    #[test]
    fn bare_marker_schema_preserves_standard_traits() {
        fn assert_traits<T: Clone + Debug + Eq + Hash + PartialEq + Send + Sync>() {}

        assert_traits::<PresenceUpdate<BareSchema>>();
        assert_traits::<PresenceSnapshot<BareSchema>>();
    }
}
