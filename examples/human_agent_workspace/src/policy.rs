// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Visibility and subject-projection policies for the human + agent workspace.

use core::cmp::Ordering;

use ruthere_core::{PresenceSnapshot, Visibility};
use ruthere_store::{
    DefaultSubjectProjectionPolicy, SubjectProjectionPolicy, VisibilityContext, VisibilityPolicy,
};

use crate::schema::{AttentionState, Audience, Origin, WorkspaceSchema, attention_state};

/// Observer identity enforcing workspace visibility rules.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Viewer {
    /// A human reviewer who can see public, team, human-reviewer escalations,
    /// and optionally their own private origin entries.
    Human {
        /// Optional origin owned by this human for viewing private entries.
        origin: Option<Origin>,
    },
    /// An agent observing the workspace under its own origin.
    Agent {
        /// The agent's origin, permitted to see its own [`Visibility::Private`]
        /// entries but not [`Audience::HumanReviewers`] escalations.
        origin: Origin,
    },
}

impl VisibilityPolicy<WorkspaceSchema> for Viewer {
    fn allows(&self, context: &VisibilityContext<'_, WorkspaceSchema>) -> bool {
        match (self, context.visibility) {
            (_, Visibility::Public | Visibility::Restricted(Audience::Team)) => true,
            (Self::Human { .. }, Visibility::Restricted(Audience::HumanReviewers)) => true,
            (Self::Agent { .. }, Visibility::Restricted(Audience::HumanReviewers)) => false,
            (Self::Human { origin }, Visibility::Private) => {
                origin.as_ref() == Some(context.origin)
            }
            (Self::Agent { origin }, Visibility::Private) => origin == context.origin,
        }
    }
}

/// Subject projection policy that combines operational urgency, built-in
/// activity/availability dominance, and origin corroboration.
///
/// Precedence:
/// 1. Operational urgency: supervisor-asserted [`AttentionState::Stalled`]
///    outranks everything so a hung runtime cannot be masked by an optimistic
///    self-report, followed by [`AttentionState::NeedsApproval`] and
///    [`AttentionState::BlockedOn`].
/// 2. [`DefaultSubjectProjectionPolicy`] built-in activity and availability
///    ranks.
/// 3. Origin authority tie-breaker (`Supervisor` before `Workspace`, then
///    `HumanClient`, then `AgentSelf`), preferring corroborated ground truth
///    over uncorroborated self-reports when ranks tie.
///
/// Because this comparator does not depend on liveness-only timestamps
/// (`observed_at` / `last_seen`), projected headlines stay invariant across
/// coalesced [`ruthere_store::PublishOutcome::Refreshed`] heartbeats.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WorkspaceProjectionPolicy;

impl WorkspaceProjectionPolicy {
    fn urgency_rank(snapshot: &PresenceSnapshot<WorkspaceSchema>) -> u8 {
        match attention_state(snapshot) {
            Some(AttentionState::Stalled { .. })
                if matches!(snapshot.origin, Origin::Supervisor(..)) =>
            {
                3
            }
            Some(AttentionState::Stalled { .. }) => 2,
            Some(AttentionState::NeedsApproval { .. } | AttentionState::BlockedOn { .. }) => 2,
            Some(AttentionState::Working | AttentionState::Done) | None => 0,
        }
    }

    const fn origin_authority_rank(origin: Origin) -> u8 {
        match origin {
            Origin::Supervisor(..) => 4,
            Origin::Workspace(..) => 3,
            Origin::HumanClient(..) => 2,
            Origin::AgentSelf(..) => 1,
        }
    }
}

impl SubjectProjectionPolicy<WorkspaceSchema> for WorkspaceProjectionPolicy {
    fn compare_dominance(
        &self,
        left: &PresenceSnapshot<WorkspaceSchema>,
        right: &PresenceSnapshot<WorkspaceSchema>,
    ) -> Ordering {
        Self::urgency_rank(left)
            .cmp(&Self::urgency_rank(right))
            .then_with(|| DefaultSubjectProjectionPolicy.compare_dominance(left, right))
            .then_with(|| {
                Self::origin_authority_rank(left.origin)
                    .cmp(&Self::origin_authority_rank(right.origin))
            })
    }
}
