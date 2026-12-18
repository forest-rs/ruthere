// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use ruthere_core::{PresenceAddress, PresenceSchema};

/// Convenience alias for the [`WatchScope`] of a [`PresenceSchema`].
pub type SchemaWatchScope<Sc> =
    WatchScope<<Sc as PresenceSchema>::Subject, <Sc as PresenceSchema>::Context>;

/// Scope filter limiting baseline reads and retained-log polling to a subset
/// of subjects or contexts.
///
/// Pass a `WatchScope` (or [`SchemaWatchScope`]) to
/// [`InMemoryStore::snapshots_in_scope*`](crate::InMemoryStore::snapshots_in_scope),
/// `changes_since_*_scoped*`, [`WatcherCursor::poll*_scoped*`](crate::WatcherCursor::poll_scoped),
/// [`PresenceServer::poll*_scoped*`](crate::PresenceServer::poll_scoped),
/// or `ruthere_wire::watch::AsyncWatcher::new`.
///
/// `WatchScope` composes orthogonally with [`VisibilityPolicy`](crate::VisibilityPolicy): a
/// watcher receives only changes that satisfy both its scope and its
/// visibility policy, while still advancing its [`WatcherCursor`](crate::WatcherCursor) to
/// the store's sequence tail so out-of-scope compaction does not force
/// spurious resyncs.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub enum WatchScope<S, C> {
    /// Observe changes across all subjects and contexts.
    #[default]
    All,
    /// Observe only changes belonging to one context.
    Context(C),
    /// Observe only changes belonging to one subject across all contexts.
    Subject(S),
    /// Observe only changes belonging to one subject within one context.
    SubjectInContext {
        /// The subject to observe.
        subject: S,
        /// The context to observe.
        context: C,
    },
}

impl<S, C> WatchScope<S, C>
where
    S: PartialEq,
    C: PartialEq,
{
    /// Returns `true` when `address` falls within this watch scope.
    #[must_use]
    pub fn matches<R>(&self, address: &PresenceAddress<S, C, R>) -> bool {
        match self {
            Self::All => true,
            Self::Context(context) => &address.context == context,
            Self::Subject(subject) => &address.subject == subject,
            Self::SubjectInContext { subject, context } => {
                &address.subject == subject && &address.context == context
            }
        }
    }
}
