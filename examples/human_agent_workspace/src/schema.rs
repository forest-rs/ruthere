// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Domain schema for a mixed human + agent engineering workspace.

use core::fmt;

use ruthere_core::{ExtensionFacet, PresenceSchema, PresenceSnapshot, Timestamp};

/// A participant in the workspace: either a human teammate or an AI agent.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum Subject {
    /// A human participant.
    Human(&'static str),
    /// An autonomous or delegated AI agent.
    Agent(&'static str),
}

impl Subject {
    /// Returns `true` when this subject represents an AI agent.
    #[must_use]
    pub(crate) const fn is_agent(self) -> bool {
        matches!(self, Self::Agent(..))
    }
}

impl fmt::Display for Subject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Human(name) => write!(f, "human:{name}"),
            Self::Agent(name) => write!(f, "agent:{name}"),
        }
    }
}

/// A shared workspace context such as a repository or service area.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct ContextId(pub(crate) &'static str);

impl fmt::Display for ContextId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// A resource inside a context that a human or agent can occupy or modify.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum Resource {
    /// A source file being edited or inspected.
    File(&'static str),
    /// A git worktree checked out for a task.
    Worktree(&'static str),
    /// A terminal or command runner session.
    Terminal(&'static str),
}

impl fmt::Display for Resource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(path) => write!(f, "file:{path}"),
            Self::Worktree(name) => write!(f, "worktree:{name}"),
            Self::Terminal(name) => write!(f, "terminal:{name}"),
        }
    }
}

/// The publisher or observer asserting a presence fact.
///
/// Keeping provenance separate from `(subject, context, resource)` allows
/// self-reported agent intent to coexist with runtime supervisor health and
/// filesystem observations without overwriting one another.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum Origin {
    /// A human's editor or interactive client.
    HumanClient(&'static str),
    /// An agent self-reporting its own task intent and status.
    AgentSelf(&'static str),
    /// A runtime supervisor observing process liveness and tool waits.
    Supervisor(&'static str),
    /// A git or filesystem watcher observing concrete workspace edits.
    Workspace(&'static str),
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HumanClient(id) => write!(f, "client/{id}"),
            Self::AgentSelf(id) => write!(f, "agent-self/{id}"),
            Self::Supervisor(id) => write!(f, "supervisor/{id}"),
            Self::Workspace(id) => write!(f, "workspace/{id}"),
        }
    }
}

/// Restricted visibility audience labels for the workspace.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum Audience {
    /// Visible to both humans and agents collaborating in the workspace.
    Team,
    /// Visible only to human reviewers (for example, approval escalations).
    HumanReviewers,
}

/// Coarse operational attention state carried as an extension facet.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum AttentionState {
    /// Making normal autonomous or interactive progress.
    Working,
    /// Waiting for a human reviewer to approve an action or artifact.
    NeedsApproval {
        /// Short human-readable summary of what needs approval.
        reason: &'static str,
        /// Semantic timestamp when this approval request began.
        since: Timestamp,
    },
    /// Blocked waiting on a specific human or agent.
    BlockedOn {
        /// The subject whose input is required to unblock progress.
        target: Subject,
        /// Short explanation of the dependency.
        reason: &'static str,
        /// Semantic timestamp when this block began.
        since: Timestamp,
    },
    /// Flagged as stalled (typically by a runtime supervisor).
    Stalled {
        /// Short diagnosis of the stall.
        reason: &'static str,
    },
    /// Work finished cleanly.
    Done,
}

impl fmt::Display for AttentionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Working => f.write_str("working"),
            Self::NeedsApproval { reason, .. } => write!(f, "needs approval ({reason})"),
            Self::BlockedOn { target, reason, .. } => write!(f, "blocked on {target} ({reason})"),
            Self::Stalled { reason } => write!(f, "stalled ({reason})"),
            Self::Done => f.write_str("done"),
        }
    }
}

/// Extension facets layered on top of `ruthere_core`'s built-in facets.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum WorkspaceFacet {
    /// Current operational attention state.
    Attention(AttentionState),
    /// Who delegated this workstream or agent task.
    DelegatedBy(Subject),
    /// Active tool call wait observed by a runtime supervisor.
    ToolWait {
        /// Name of the tool currently blocking execution.
        tool: &'static str,
        /// Timestamp when the tool call started waiting.
        since: Timestamp,
    },
}

/// Stable facet-kind discriminator for [`WorkspaceFacet`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum WorkspaceFacetKind {
    /// Discriminator for [`WorkspaceFacet::Attention`].
    Attention,
    /// Discriminator for [`WorkspaceFacet::DelegatedBy`].
    DelegatedBy,
    /// Discriminator for [`WorkspaceFacet::ToolWait`].
    ToolWait,
}

impl ExtensionFacet for WorkspaceFacet {
    type Kind = WorkspaceFacetKind;

    fn kind(&self) -> Self::Kind {
        match self {
            Self::Attention(..) => WorkspaceFacetKind::Attention,
            Self::DelegatedBy(..) => WorkspaceFacetKind::DelegatedBy,
            Self::ToolWait { .. } => WorkspaceFacetKind::ToolWait,
        }
    }
}

/// Presence schema for the mixed human + agent workspace.
///
/// Notice that this marker type carries no derives at all: `ruthere` derives
/// standard traits from the associated types automatically.
pub(crate) struct WorkspaceSchema;

impl PresenceSchema for WorkspaceSchema {
    type Subject = Subject;
    type Context = ContextId;
    type Resource = Resource;
    type Origin = Origin;
    type Visibility = Audience;
    type Extension = WorkspaceFacet;
}

/// Returns the [`AttentionState`] facet on `snapshot`, if present.
#[must_use]
pub(crate) fn attention_state(
    snapshot: &PresenceSnapshot<WorkspaceSchema>,
) -> Option<AttentionState> {
    snapshot.extension_facets().find_map(|facet| match facet {
        WorkspaceFacet::Attention(state) => Some(*state),
        WorkspaceFacet::DelegatedBy(..) | WorkspaceFacet::ToolWait { .. } => None,
    })
}

/// Returns the [`Subject`] that delegated the work on `snapshot`, if present.
#[must_use]
pub(crate) fn delegated_by(snapshot: &PresenceSnapshot<WorkspaceSchema>) -> Option<Subject> {
    snapshot.extension_facets().find_map(|facet| match facet {
        WorkspaceFacet::DelegatedBy(subject) => Some(*subject),
        WorkspaceFacet::Attention(..) | WorkspaceFacet::ToolWait { .. } => None,
    })
}

/// Returns the active supervisor [`WorkspaceFacet::ToolWait`] on `snapshot`, if
/// present.
#[must_use]
pub(crate) fn tool_wait(
    snapshot: &PresenceSnapshot<WorkspaceSchema>,
) -> Option<(&'static str, Timestamp)> {
    snapshot.extension_facets().find_map(|facet| match facet {
        WorkspaceFacet::ToolWait { tool, since } => Some((*tool, *since)),
        WorkspaceFacet::Attention(..) | WorkspaceFacet::DelegatedBy(..) => None,
    })
}
