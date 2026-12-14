// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Application-owned presence schema, session grants, and visibility policy.
//!
//! Notice that authentication, capability checks, room membership, and policy
//! revisions live entirely in application code here—never inside `ruthere` or
//! `ruthere_wire`.

use std::collections::BTreeSet;
use std::fmt;

use ruthere::{ExtensionFacet, Schema, Visibility, VisibilityContext, VisibilityPolicy};
use ruthere_wire::impl_wire_extension;
use serde::{Deserialize, Serialize};

/// Authenticated participant identity (human user or autonomous agent).
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub(crate) struct PrincipalId(pub(crate) String);

impl PrincipalId {
    /// Creates a new principal identifier.
    #[must_use]
    pub(crate) fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

impl fmt::Display for PrincipalId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Collaborative room / workspace identifier.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub(crate) struct RoomId(pub(crate) String);

impl RoomId {
    /// Creates a new room identifier.
    #[must_use]
    pub(crate) fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

impl fmt::Display for RoomId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Per-device or per-session resource identifier belonging to a principal.
///
/// One subject may publish concurrently from multiple resources (for example,
/// `laptop` and `terminal`), each with its own visibility and lease.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub(crate) struct ResourceId(pub(crate) String);

impl ResourceId {
    /// Creates a new resource identifier.
    #[must_use]
    pub(crate) fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

impl fmt::Display for ResourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Application-defined restricted visibility label.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub(crate) enum RoomVisibility {
    /// Visible only to principals holding team membership in the named room.
    TeamOnly(RoomId),
}

/// Kind discriminant for [`StatusFacet`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub(crate) enum StatusFacetKind {
    /// Current human- or agent-readable focus label.
    Focus,
}

/// Custom application extension facet replicated across WebTransport.
///
/// Uses [`ruthere_wire::impl_wire_extension!`] directly from a downstream crate
/// that depends only on `ruthere` and `ruthere_wire`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum StatusFacet {
    /// Short description of what this resource is currently focused on.
    Focus(String),
}

impl ExtensionFacet for StatusFacet {
    type Kind = StatusFacetKind;

    fn kind(&self) -> Self::Kind {
        match self {
            Self::Focus(_) => StatusFacetKind::Focus,
        }
    }
}

impl_wire_extension!(StatusFacet);

/// Presence schema for the networked WebTransport example.
///
/// - Subject: [`PrincipalId`]
/// - Context: [`RoomId`]
/// - Resource: [`ResourceId`]
/// - Origin: [`PrincipalId`] (always derived from the authenticated session)
/// - Visibility: [`RoomVisibility`]
/// - Extension: [`StatusFacet`]
pub(crate) type NetSchema =
    Schema<PrincipalId, RoomId, ResourceId, PrincipalId, RoomVisibility, StatusFacet>;

/// Capability flags granted to an authenticated session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Capabilities {
    /// Whether the session may publish or retract its own presence.
    pub(crate) publish: bool,
    /// Whether the session may observe presence rosters or watch streams.
    pub(crate) observe: bool,
}

impl Capabilities {
    /// Full publish + observe capabilities.
    pub(crate) const READ_WRITE: Self = Self {
        publish: true,
        observe: true,
    };
    /// Observe-only capabilities (cannot publish or retract).
    pub(crate) const OBSERVE_ONLY: Self = Self {
        publish: false,
        observe: true,
    };
}

/// Application-owned authorization grant bound to an authenticated token.
///
/// Whenever a grant's permissions change, the server increments
/// [`Self::policy_revision`]. Mixing `(principal, policy_revision)` into
/// [`ruthere_wire::watch::WatchHost::view_token`] ensures stale cursors cannot
/// resume across permission narrowing or widening.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SessionGrant {
    /// Authenticated principal identity.
    pub(crate) principal: PrincipalId,
    /// Operation capabilities (`publish` / `observe`).
    pub(crate) capabilities: Capabilities,
    /// Rooms whose presence this principal may observe.
    pub(crate) observable_rooms: BTreeSet<RoomId>,
    /// Rooms into which this principal may publish its own presence.
    pub(crate) publishable_rooms: BTreeSet<RoomId>,
    /// Rooms where this principal holds team membership (can see `TeamOnly`).
    pub(crate) team_rooms: BTreeSet<RoomId>,
    /// Monotonic policy revision incremented on every permission mutation.
    pub(crate) policy_revision: u64,
}

impl SessionGrant {
    /// Builds a new grant at `policy_revision = 1`.
    #[must_use]
    pub(crate) fn new(principal: PrincipalId, capabilities: Capabilities) -> Self {
        Self {
            principal,
            capabilities,
            observable_rooms: BTreeSet::new(),
            publishable_rooms: BTreeSet::new(),
            team_rooms: BTreeSet::new(),
            policy_revision: 1,
        }
    }

    /// Grants observation access to `room`.
    #[must_use]
    pub(crate) fn with_observable_room(mut self, room: RoomId) -> Self {
        self.observable_rooms.insert(room);
        self
    }

    /// Grants team membership (and observation + publication access if enabled)
    /// in `room`.
    #[must_use]
    pub(crate) fn with_team_room(mut self, room: RoomId) -> Self {
        self.observable_rooms.insert(room.clone());
        if self.capabilities.publish {
            self.publishable_rooms.insert(room.clone());
        }
        self.team_rooms.insert(room);
        self
    }

    /// Returns the opaque observer-view identity mixed into `WatchPosition::view`.
    #[must_use]
    pub(crate) fn observer_view(&self) -> ObserverViewKey {
        ObserverViewKey {
            principal: self.principal.clone(),
            policy_revision: self.policy_revision,
        }
    }

    /// Returns a [`RoomVisibilityPolicy`] snapshot derived from this grant.
    #[must_use]
    pub(crate) fn visibility_policy(&self) -> RoomVisibilityPolicy {
        RoomVisibilityPolicy {
            grant: self.clone(),
        }
    }
}

/// Hashable observer-view identity passed to `WatchHost` to bind resumable
/// watch positions to both the principal and its current policy revision.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct ObserverViewKey {
    /// Authenticated observer identity.
    pub(crate) principal: PrincipalId,
    /// Current authorization policy revision for `principal`.
    pub(crate) policy_revision: u64,
}

/// Application visibility policy evaluated by `ruthere` during baseline
/// capture, incremental delta polling, and roster projection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RoomVisibilityPolicy {
    grant: SessionGrant,
}

impl VisibilityPolicy<NetSchema> for RoomVisibilityPolicy {
    fn allows(&self, context: &VisibilityContext<'_, NetSchema>) -> bool {
        if !self.grant.capabilities.observe {
            return false;
        }
        let room = &context.address.context;
        if !self.grant.observable_rooms.contains(room) {
            return false;
        }
        match context.visibility {
            Visibility::Public => true,
            Visibility::Restricted(RoomVisibility::TeamOnly(target_room)) => {
                target_room == room && self.grant.team_rooms.contains(target_room)
            }
            Visibility::Private => context.address.subject == self.grant.principal,
        }
    }
}
