// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Derived situational-awareness views built over [`InMemoryStore<WorkspaceSchema>`].
//!
//! These views answer the three questions humans care most about when
//! coordinating alongside multiple agents:
//!
//! 1. **Attention queue:** Who needs approval or is blocked on me right now?
//! 2. **Conflict radar:** Which humans and agents are concurrently editing the
//!    same resource?
//! 3. **Stall radar:** Which agents claim to be working while the supervisor
//!    reports a stall, long tool wait, or missing/expired lease?

use std::collections::{BTreeMap, BTreeSet};

use ruthere::{Activity, InMemoryStore, PresenceSnapshot, Timestamp, VisibilityPolicy};

use crate::schema::{
    AttentionState, ContextId, Origin, Resource, Subject, WorkspaceSchema, attention_state,
    delegated_by, tool_wait,
};

/// One actionable item surfaced by [`attention_queue`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AttentionItem {
    /// The subject requesting attention.
    pub(crate) subject: Subject,
    /// The workspace context where attention is needed.
    pub(crate) context: ContextId,
    /// Optional resource associated with the request.
    pub(crate) resource: Option<Resource>,
    /// The origin that asserted the attention state.
    pub(crate) origin: Origin,
    /// Who delegated this subject's task, if asserted on any visible entry for
    /// the same `(subject, context)`.
    pub(crate) delegated_by: Option<Subject>,
    /// The concrete attention request (`NeedsApproval` or `BlockedOn`).
    pub(crate) state: AttentionState,
    /// Semantic timestamp when this attention request began (stable across
    /// liveness heartbeats).
    pub(crate) since: Timestamp,
}

/// Builds a prioritized queue of entries requiring human approval or explicitly
/// blocked on `for_subject` across the supplied contexts.
///
/// Items are ordered by urgency (`NeedsApproval` before `BlockedOn`), then by
/// oldest semantic `since` timestamp so the longest-waiting items rise to the
/// top and remain invariant across coalesced liveness heartbeats.
#[must_use]
pub(crate) fn attention_queue<P>(
    store: &InMemoryStore<WorkspaceSchema>,
    contexts: &[ContextId],
    viewer: &P,
    for_subject: Subject,
) -> Vec<AttentionItem>
where
    P: VisibilityPolicy<WorkspaceSchema>,
{
    let mut items = Vec::new();

    for context in contexts {
        let snapshots = store.snapshots_in_context_visible(context, viewer);
        for snapshot in &snapshots {
            let Some(state) = attention_state(snapshot) else {
                continue;
            };
            let since = match state {
                AttentionState::NeedsApproval { since, .. } => Some(since),
                AttentionState::BlockedOn { target, since, .. } if target == for_subject => {
                    Some(since)
                }
                AttentionState::BlockedOn { .. }
                | AttentionState::Working
                | AttentionState::Stalled { .. }
                | AttentionState::Done => None,
            };
            let Some(since) = since else {
                continue;
            };

            let delegator = delegated_by(snapshot).or_else(|| {
                snapshots
                    .iter()
                    .filter(|other| other.address.subject == snapshot.address.subject)
                    .find_map(delegated_by)
            });

            items.push(AttentionItem {
                subject: snapshot.address.subject,
                context: *context,
                resource: snapshot.address.resource,
                origin: snapshot.origin,
                delegated_by: delegator,
                state,
                since,
            });
        }
    }

    items.sort_by_key(|item| {
        let priority = match item.state {
            AttentionState::NeedsApproval { .. } => 0_u8,
            AttentionState::BlockedOn { .. } => 1_u8,
            _ => 2_u8,
        };
        (
            priority,
            item.since,
            item.context,
            item.subject,
            item.origin,
        )
    });

    items
}

/// One concurrent-edit collision detected by [`conflict_radar`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResourceConflict {
    /// Context where the collision is occurring.
    pub(crate) context: ContextId,
    /// Shared resource being edited concurrently.
    pub(crate) resource: Resource,
    /// Distinct subjects concurrently editing `resource`, paired with the
    /// origins corroborating each subject's edit.
    pub(crate) editors: Vec<(Subject, Vec<Origin>)>,
}

/// Detects resources in `context` where two or more distinct subjects (humans
/// or agents) are concurrently asserting [`Activity::Editing`].
#[must_use]
pub(crate) fn conflict_radar<P>(
    store: &InMemoryStore<WorkspaceSchema>,
    context: &ContextId,
    viewer: &P,
) -> Vec<ResourceConflict>
where
    P: VisibilityPolicy<WorkspaceSchema>,
{
    let mut by_resource: BTreeMap<Resource, BTreeMap<Subject, BTreeSet<Origin>>> = BTreeMap::new();

    for snapshot in store.snapshots_in_context_visible(context, viewer) {
        let Some(resource) = snapshot.address.resource else {
            continue;
        };
        if snapshot.activity() != Some(Activity::Editing) {
            continue;
        }
        by_resource
            .entry(resource)
            .or_default()
            .entry(snapshot.address.subject)
            .or_default()
            .insert(snapshot.origin);
    }

    by_resource
        .into_iter()
        .filter(|(_, subjects)| subjects.len() >= 2)
        .map(|(resource, subjects)| ResourceConflict {
            context: *context,
            resource,
            editors: subjects
                .into_iter()
                .map(|(subject, origins)| (subject, origins.into_iter().collect()))
                .collect(),
        })
        .collect()
}

/// Category of multi-origin stall or discrepancy detected for an agent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StallKind {
    /// The runtime supervisor explicitly flagged the agent as stalled.
    SupervisorReportedStall {
        /// Supervisor diagnosis.
        reason: &'static str,
    },
    /// The runtime supervisor observes a tool call waiting longer than the
    /// configured threshold while the agent has not cleared it.
    LongToolWait {
        /// Tool name blocking progress.
        tool: &'static str,
        /// Elapsed timestamp units since the tool wait began.
        elapsed: u64,
    },
    /// `AgentSelf` still reports active work, but no live visible `Supervisor`
    /// entry corroborates the agent in this context (for example, after
    /// supervisor lease expiry or when supervisor telemetry is hidden from the
    /// viewer).
    UncorroboratedSelfReport,
}

/// One stall or multi-origin discrepancy surfaced by [`stall_radar`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StallAlert {
    /// The agent exhibiting the discrepancy.
    pub(crate) agent: Subject,
    /// The workspace context where the discrepancy occurred.
    pub(crate) context: ContextId,
    /// Optional resource reported by the offending entry.
    pub(crate) resource: Option<Resource>,
    /// Why this agent was flagged.
    pub(crate) kind: StallKind,
}

/// Cross-checks `AgentSelf` claims against `Supervisor` ground truth across
/// `contexts` at time `now`.
///
/// Snapshots whose [`ruthere::Expiry`] has already elapsed by `now` are
/// excluded even if [`InMemoryStore::expire`] has not been run yet.
///
/// Flags agents when:
/// - a live `Supervisor` snapshot asserts [`AttentionState::Stalled`],
/// - a live `Supervisor` snapshot reports a
///   [`WorkspaceFacet::ToolWait`](crate::schema::WorkspaceFacet::ToolWait)
///   whose elapsed duration at `now` is at least `tool_wait_threshold`, or
/// - a live `AgentSelf` snapshot claims active work (`Acting`, `Editing`, or
///   [`AttentionState::Working`]) while no live `Supervisor` entry exists for
///   that `(agent, context)`.
#[must_use]
pub(crate) fn stall_radar<P>(
    store: &InMemoryStore<WorkspaceSchema>,
    contexts: &[ContextId],
    viewer: &P,
    now: Timestamp,
    tool_wait_threshold: u64,
) -> Vec<StallAlert>
where
    P: VisibilityPolicy<WorkspaceSchema>,
{
    let mut alerts = Vec::new();

    for context in contexts {
        let mut by_agent: BTreeMap<Subject, Vec<PresenceSnapshot<WorkspaceSchema>>> =
            BTreeMap::new();
        for snapshot in store.snapshots_in_context_visible(context, viewer) {
            if snapshot.address.subject.is_agent() && !snapshot.expiry.is_expired_by(now) {
                by_agent
                    .entry(snapshot.address.subject)
                    .or_default()
                    .push(snapshot);
            }
        }

        for (agent, snapshots) in by_agent {
            let supervisor_snapshots: Vec<&PresenceSnapshot<WorkspaceSchema>> = snapshots
                .iter()
                .filter(|snapshot| matches!(snapshot.origin, Origin::Supervisor(..)))
                .collect();

            let mut flagged_by_supervisor = false;
            for sup in &supervisor_snapshots {
                if let Some(AttentionState::Stalled { reason }) = attention_state(sup) {
                    alerts.push(StallAlert {
                        agent,
                        context: *context,
                        resource: sup.address.resource,
                        kind: StallKind::SupervisorReportedStall { reason },
                    });
                    flagged_by_supervisor = true;
                } else if let Some((tool, since)) = tool_wait(sup) {
                    let elapsed = now.get().saturating_sub(since.get());
                    if elapsed >= tool_wait_threshold {
                        alerts.push(StallAlert {
                            agent,
                            context: *context,
                            resource: sup.address.resource,
                            kind: StallKind::LongToolWait { tool, elapsed },
                        });
                        flagged_by_supervisor = true;
                    }
                }
            }

            if supervisor_snapshots.is_empty()
                && !flagged_by_supervisor
                && let Some(self_claim) = snapshots.iter().find(|snapshot| {
                    matches!(snapshot.origin, Origin::AgentSelf(..))
                        && (matches!(
                            snapshot.activity(),
                            Some(Activity::Acting | Activity::Editing)
                        ) || matches!(attention_state(snapshot), Some(AttentionState::Working)))
                })
            {
                alerts.push(StallAlert {
                    agent,
                    context: *context,
                    resource: self_claim.address.resource,
                    kind: StallKind::UncorroboratedSelfReport,
                });
            }
        }
    }

    alerts
}
