// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use ruthere_core::{PresenceAddress, Visibility};

/// Entry metadata supplied to a [`VisibilityPolicy`] when deciding whether an
/// observer may see a snapshot or retained change.
///
/// Carrying `address` and `origin` alongside `visibility` lets callers enforce
/// origin-scoped [`Visibility::Private`] rules as well as subject- or
/// context-aware policies without embedding authorization logic in the store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VisibilityContext<'a, S, C, R, I, V> {
    /// The addressed presence scope (`subject`, `context`, optional `resource`).
    pub address: &'a PresenceAddress<S, C, R>,
    /// The origin that asserted the entry.
    pub origin: &'a I,
    /// The visibility label attached to the entry.
    pub visibility: &'a Visibility<V>,
}

impl<'a, S, C, R, I, V> VisibilityContext<'a, S, C, R, I, V> {
    /// Creates a visibility evaluation context from borrowed entry metadata.
    #[must_use]
    pub const fn new(
        address: &'a PresenceAddress<S, C, R>,
        origin: &'a I,
        visibility: &'a Visibility<V>,
    ) -> Self {
        Self {
            address,
            origin,
            visibility,
        }
    }
}

/// Policy used to decide whether a stored entry or retained change is
/// observable by a particular viewer.
///
/// # Equality Contract
///
/// Stores detect visibility transitions using `PartialEq` on [`Visibility<V>`]
/// and preserve the stored canonical visibility label whenever an incoming
/// label compares equal. Visibility policies should therefore depend only on
/// fields that participate in `V`'s [`PartialEq`] implementation (and on
/// canonical key fields) so visibility changes always trigger transitions.
pub trait VisibilityPolicy<S, C, R, I, V> {
    /// Returns `true` when the described entry should be included for this
    /// observer.
    #[must_use]
    fn allows(&self, context: &VisibilityContext<'_, S, C, R, I, V>) -> bool;
}

impl<S, C, R, I, V, F> VisibilityPolicy<S, C, R, I, V> for F
where
    F: Fn(&VisibilityContext<'_, S, C, R, I, V>) -> bool,
{
    fn allows(&self, context: &VisibilityContext<'_, S, C, R, I, V>) -> bool {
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

impl<S, C, R, I, V, F> VisibilityPolicy<S, C, R, I, V> for LabelVisibilityPolicy<F>
where
    F: Fn(&Visibility<V>) -> bool,
{
    fn allows(&self, context: &VisibilityContext<'_, S, C, R, I, V>) -> bool {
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
