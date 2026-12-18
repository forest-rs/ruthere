// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use core::fmt::{self, Debug};
use core::marker::PhantomData;

use ruthere_core::{PresenceSchema, SchemaAddress, Visibility};

/// Entry metadata supplied to a [`VisibilityPolicy`] when deciding whether an
/// observer may see a snapshot or retained change.
///
/// Carrying `address` and `origin` alongside `visibility` lets callers enforce
/// origin-scoped [`Visibility::Private`] rules as well as subject- or
/// context-aware policies without embedding authorization logic in the store.
pub struct VisibilityContext<'a, Sc>
where
    Sc: PresenceSchema,
{
    /// The addressed presence scope (`subject`, `context`, optional `resource`).
    pub address: &'a SchemaAddress<Sc>,
    /// The origin that asserted the entry.
    pub origin: &'a Sc::Origin,
    /// The visibility label attached to the entry.
    pub visibility: &'a Visibility<Sc::Visibility>,
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> Clone for VisibilityContext<'_, Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        *self
    }
}

impl<Sc> Copy for VisibilityContext<'_, Sc> where Sc: PresenceSchema {}

impl<Sc> Debug for VisibilityContext<'_, Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VisibilityContext")
            .field("address", &self.address)
            .field("origin", &self.origin)
            .field("visibility", &self.visibility)
            .finish()
    }
}

impl<Sc> PartialEq for VisibilityContext<'_, Sc>
where
    Sc: PresenceSchema,
{
    fn eq(&self, other: &Self) -> bool {
        self.address == other.address
            && self.origin == other.origin
            && self.visibility == other.visibility
    }
}

impl<Sc> Eq for VisibilityContext<'_, Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Eq,
{
}

impl<'a, Sc> VisibilityContext<'a, Sc>
where
    Sc: PresenceSchema,
{
    /// Creates a visibility evaluation context from borrowed entry metadata.
    #[must_use]
    pub const fn new(
        address: &'a SchemaAddress<Sc>,
        origin: &'a Sc::Origin,
        visibility: &'a Visibility<Sc::Visibility>,
    ) -> Self {
        Self {
            address,
            origin,
            visibility,
            schema: PhantomData,
        }
    }
}

/// Policy used to decide whether a stored entry or retained change is
/// observable by a particular viewer.
///
/// Pass a `VisibilityPolicy` to any `*_visible*` read or polling method on
/// [`InMemoryStore`](crate::InMemoryStore), [`WatcherCursor`](crate::WatcherCursor),
/// [`PresenceServer`](crate::PresenceServer), or `ruthere_wire::watch::WatchHost`.
///
/// You can supply a policy in three ways:
///
/// - **Label-only predicate:** use [`by_visibility_label`] when you only need
///   to inspect [`Visibility`] (for example, allowing `Public` and specific
///   `Restricted` room labels).
/// - **Closure over [`VisibilityContext`]:** any `Fn(&VisibilityContext<'_, Sc>) -> bool`
///   implements `VisibilityPolicy<Sc>` automatically, allowing origin- or
///   subject-aware checks (such as allowing [`Visibility::Private`] for its
///   own subject/origin).
/// - **Named policy struct:** implement `VisibilityPolicy<Sc>` on an
///   application grant or viewer struct for reuse across store reads.
///
/// # Equality Contract
///
/// Stores detect visibility transitions using `PartialEq` on [`Visibility`]
/// and preserve the stored canonical visibility label whenever an incoming
/// label compares equal. Visibility policies should therefore depend only on
/// fields that participate in `Sc::Visibility`'s [`PartialEq`] implementation
/// (and on canonical key fields) so visibility changes always trigger
/// transitions.
///
/// # Example
///
/// ```
/// use ruthere::{Schema, Visibility, VisibilityContext, VisibilityPolicy, by_visibility_label};
///
/// type S = Schema<&'static str, &'static str, &'static str, &'static str, &'static str>;
///
/// // 1. Label-only policy.
/// let team_only = by_visibility_label(|vis: &Visibility<&'static str>| {
///     matches!(vis, Visibility::Public | Visibility::Restricted("team"))
/// });
///
/// // 2. Origin/subject-aware closure policy (handles Visibility::Private).
/// let viewer = "alice";
/// let alice_policy = |ctx: &VisibilityContext<'_, S>| match ctx.visibility {
///     Visibility::Public => true,
///     Visibility::Restricted("team") => true,
///     Visibility::Restricted(_) => false,
///     Visibility::Private => ctx.address.subject == viewer,
/// };
///
/// let addr = ruthere::PresenceAddress::new("alice", "room-1", Some("laptop"));
/// let ctx = VisibilityContext::new(&addr, &"origin/1", &Visibility::Private);
/// assert!(!team_only.allows(&ctx));
/// assert!(alice_policy.allows(&ctx));
/// ```
pub trait VisibilityPolicy<Sc>
where
    Sc: PresenceSchema,
{
    /// Returns `true` when the described entry should be included for this
    /// observer.
    #[must_use]
    fn allows(&self, context: &VisibilityContext<'_, Sc>) -> bool;
}

impl<Sc, F> VisibilityPolicy<Sc> for F
where
    Sc: PresenceSchema,
    F: Fn(&VisibilityContext<'_, Sc>) -> bool,
{
    fn allows(&self, context: &VisibilityContext<'_, Sc>) -> bool {
        self(context)
    }
}

/// A [`VisibilityPolicy`] adapter backed by a predicate over [`Visibility`]
/// labels alone.
///
/// Construct this with [`by_visibility_label`] when an observer's policy only
/// inspects the visibility label and does not need `address` or `origin`.
#[derive(Clone, Copy, Debug)]
pub struct LabelVisibilityPolicy<F>(pub F);

impl<Sc, F> VisibilityPolicy<Sc> for LabelVisibilityPolicy<F>
where
    Sc: PresenceSchema,
    F: Fn(&Visibility<Sc::Visibility>) -> bool,
{
    fn allows(&self, context: &VisibilityContext<'_, Sc>) -> bool {
        (self.0)(context.visibility)
    }
}

/// Adapts a predicate over [`Visibility`] labels into a [`VisibilityPolicy`].
#[must_use]
pub const fn by_visibility_label<V, F>(predicate: F) -> LabelVisibilityPolicy<F>
where
    F: Fn(&Visibility<V>) -> bool,
{
    LabelVisibilityPolicy(predicate)
}
