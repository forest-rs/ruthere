// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Write-side publication helpers for `ruthere`.
//!
//! `beacon` owns publication ergonomics for one addressed presence source
//! ([`PresenceBeacon`] and [`ExpiryPolicy`], both re-exported at the root of
//! `ruthere_core` and `ruthere`). It intentionally does not own storage,
//! transport, background scheduling, or wall-clock access.

use core::fmt::{self, Debug};
use core::marker::PhantomData;

use crate::{Expiry, PresenceSchema, PresenceUpdate, SchemaAddress, Timestamp, Visibility};

/// Expiry policy resolved against each observation timestamp by
/// [`PresenceBeacon`].
///
/// Attach via [`PresenceBeacon::with_expiry_policy`]. `After` uses saturating
/// addition in the same raw units as [`Timestamp`]; callers decide whether
/// those units mean wall-clock milliseconds, logical ticks, or something else.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ExpiryPolicy {
    /// Never expire published updates automatically.
    Never,
    /// Expire a fixed number of timestamp units after observation.
    After(u64),
}

impl ExpiryPolicy {
    /// Resolves the concrete expiry attached to an observation at `observed_at`.
    #[must_use]
    pub const fn resolve(self, observed_at: Timestamp) -> Expiry {
        match self {
            Self::Never => Expiry::Never,
            Self::After(delta) => {
                Expiry::At(Timestamp::new(observed_at.get().saturating_add(delta)))
            }
        }
    }
}

/// A configured write-side presence publisher for one addressed source.
///
/// A beacon captures stable publication metadata, then builds
/// [`PresenceUpdate`] values on demand for the caller to publish through a
/// store, transport, or another runtime layer.
///
/// # Example
///
/// ```
/// use ruthere_core::{
///     Activity, Availability, ExpiryPolicy, PresenceAddress, PresenceBeacon, Schema, Timestamp,
///     Visibility,
/// };
///
/// type DocSchema = Schema<&'static str, &'static str, &'static str, &'static str, &'static str>;
///
/// let beacon = PresenceBeacon::<DocSchema>::new(
///     PresenceAddress::new("alice", "doc-42", Some("browser-tab")),
///     "session/browser",
/// )
/// .with_visibility(Visibility::Restricted("doc-members"))
/// .with_expiry_policy(ExpiryPolicy::After(60));
///
/// let update = beacon
///     .heartbeat_at(Timestamp::new(100))
///     .set_availability(Availability::Available)
///     .set_activity(Activity::Editing);
///
/// assert_eq!(update.observed_at, Timestamp::new(100));
/// ```
pub struct PresenceBeacon<Sc>
where
    Sc: PresenceSchema,
{
    address: SchemaAddress<Sc>,
    origin: Sc::Origin,
    visibility: Visibility<Sc::Visibility>,
    expiry_policy: ExpiryPolicy,
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> Clone for PresenceBeacon<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            address: self.address.clone(),
            origin: self.origin.clone(),
            visibility: self.visibility.clone(),
            expiry_policy: self.expiry_policy,
            schema: PhantomData,
        }
    }
}

impl<Sc> Debug for PresenceBeacon<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PresenceBeacon")
            .field("address", &self.address)
            .field("origin", &self.origin)
            .field("visibility", &self.visibility)
            .field("expiry_policy", &self.expiry_policy)
            .finish()
    }
}

impl<Sc> PartialEq for PresenceBeacon<Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        self.address == other.address
            && self.origin == other.origin
            && self.visibility == other.visibility
            && self.expiry_policy == other.expiry_policy
    }
}

impl<Sc> Eq for PresenceBeacon<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
{
}

impl<Sc> PresenceBeacon<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates a beacon for one addressed source.
    ///
    /// New beacons default to public visibility and never-expiring updates.
    #[must_use]
    pub fn new(address: SchemaAddress<Sc>, origin: Sc::Origin) -> Self {
        Self {
            address,
            origin,
            visibility: Visibility::Public,
            expiry_policy: ExpiryPolicy::Never,
            schema: PhantomData,
        }
    }

    /// Returns the configured address.
    #[must_use]
    pub const fn address(&self) -> &SchemaAddress<Sc> {
        &self.address
    }

    /// Returns the configured origin.
    #[must_use]
    pub const fn origin(&self) -> &Sc::Origin {
        &self.origin
    }

    /// Returns the configured visibility.
    #[must_use]
    pub const fn visibility(&self) -> &Visibility<Sc::Visibility> {
        &self.visibility
    }

    /// Returns the configured expiry policy.
    #[must_use]
    pub const fn expiry_policy(&self) -> ExpiryPolicy {
        self.expiry_policy
    }

    /// Replaces the configured visibility.
    #[must_use]
    pub fn with_visibility(mut self, visibility: Visibility<Sc::Visibility>) -> Self {
        self.visibility = visibility;
        self
    }

    /// Replaces the configured expiry policy.
    #[must_use]
    pub fn with_expiry_policy(mut self, expiry_policy: ExpiryPolicy) -> Self {
        self.expiry_policy = expiry_policy;
        self
    }

    /// Builds an empty [`PresenceUpdate`] at `observed_at` carrying this
    /// beacon's address, origin, visibility, and resolved expiry.
    ///
    /// Use `update_at` when composing explicit facet transitions without also
    /// asserting a `LastSeen` facet, or when sending a minimal lease refresh.
    /// Chain `set_*` / `clear_*` on the returned update before publishing it
    /// into a store or server.
    #[must_use]
    pub fn update_at(&self, observed_at: Timestamp) -> PresenceUpdate<Sc> {
        PresenceUpdate::new(
            self.address.clone(),
            self.origin.clone(),
            self.visibility.clone(),
            observed_at,
            self.expiry_policy.resolve(observed_at),
        )
    }

    /// Builds a [`PresenceUpdate`] at `observed_at` that also asserts
    /// `BuiltinFacet::LastSeen(observed_at)`.
    ///
    /// When `observed_at` is at least as new as the stored entry's
    /// `observed_at` and neither visibility nor any non-`LastSeen` facet
    /// changes, `ruthere::InMemoryStore::publish` coalesces this as a liveness
    /// refresh (`PublishOutcome::Refreshed`)—extending expiry and updating
    /// `observed_at` / `LastSeen` in place without advancing the retained
    /// change sequence. An update whose `observed_at` is strictly older than
    /// the stored entry returns `PublishOutcome::IgnoredStale` without
    /// mutating state.
    #[must_use]
    pub fn heartbeat_at(&self, observed_at: Timestamp) -> PresenceUpdate<Sc> {
        self.update_at(observed_at).set_last_seen(observed_at)
    }
}

#[cfg(test)]
mod tests {
    use super::{ExpiryPolicy, PresenceBeacon};
    use crate::{
        Activity, Availability, BuiltinFacet, Expiry, ExtensionFacet, FacetChange, PresenceAddress,
        PresenceFacet, PresenceFacetKind, Schema, Timestamp, Visibility,
    };

    type PlainSchema = Schema<u64, u64, u64, u64, &'static str>;
    type DemoSchema = Schema<u64, u64, u64, u64, (), DemoFacet>;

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

    #[test]
    fn expiry_policy_resolves_from_observed_at() {
        assert_eq!(
            ExpiryPolicy::Never.resolve(Timestamp::new(10)),
            Expiry::Never
        );
        assert_eq!(
            ExpiryPolicy::After(25).resolve(Timestamp::new(10)),
            Expiry::At(Timestamp::new(35))
        );
    }

    #[test]
    fn beacon_defaults_to_public_never_expiring_updates() {
        let beacon = PresenceBeacon::<PlainSchema>::new(PresenceAddress::new(7, 9, Some(3)), 11);

        let update = beacon.update_at(Timestamp::new(100));

        assert_eq!(update.address.subject, 7);
        assert_eq!(update.address.context, 9);
        assert_eq!(update.address.resource, Some(3));
        assert_eq!(update.origin, 11);
        assert_eq!(update.visibility, Visibility::Public);
        assert_eq!(update.expiry, Expiry::Never);
        assert!(update.changes.is_empty());
    }

    #[test]
    fn beacon_heartbeat_uses_configured_visibility_and_policy() {
        let beacon = PresenceBeacon::<PlainSchema>::new(PresenceAddress::new(7, 9, Some(3)), 11)
            .with_visibility(Visibility::Restricted("members"))
            .with_expiry_policy(ExpiryPolicy::After(60));

        let update = beacon.heartbeat_at(Timestamp::new(100));

        assert_eq!(update.visibility, Visibility::Restricted("members"));
        assert_eq!(update.expiry, Expiry::At(Timestamp::new(160)));
        assert!(update.changes.iter().any(|change| matches!(
            change,
            FacetChange::Set(PresenceFacet::Builtin(BuiltinFacet::LastSeen(value)))
                if *value == Timestamp::new(100)
        )));
    }

    #[test]
    fn beacon_updates_compose_with_core_update_helpers() {
        let beacon = PresenceBeacon::<DemoSchema>::new(PresenceAddress::new(7, 9, Some(3)), 11)
            .with_expiry_policy(ExpiryPolicy::After(60));

        let update = beacon
            .heartbeat_at(Timestamp::new(100))
            .set_availability(Availability::Available)
            .set_activity(Activity::Editing)
            .set_extension(DemoFacet::Focus(42));

        assert!(update.changes.iter().any(|change| matches!(
            change,
            FacetChange::Set(PresenceFacet::Builtin(BuiltinFacet::Availability(
                Availability::Available
            )))
        )));
        assert!(update.changes.iter().any(|change| matches!(
            change,
            FacetChange::Set(PresenceFacet::Builtin(BuiltinFacet::Activity(
                Activity::Editing
            )))
        )));
        assert!(update.changes.iter().any(|change| matches!(
            change,
            FacetChange::Set(PresenceFacet::Extension(DemoFacet::Focus(42)))
        )));
        assert!(update.changes.iter().any(|change| matches!(
            change,
            FacetChange::Set(PresenceFacet::Builtin(BuiltinFacet::LastSeen(value)))
                if *value == Timestamp::new(100)
        )));
        assert_eq!(DemoFacet::Focus(42).kind(), DemoFacetKind::Focus);
        let _ = PresenceFacetKind::Extension(DemoFacetKind::Focus);
    }
}
