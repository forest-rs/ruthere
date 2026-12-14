// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Visibility and projection policies for the supervised worker fleet.

use core::cmp::Ordering;

use ruthere_core::{PresenceAddress, PresenceSnapshot, Visibility};
use ruthere_store::{
    DefaultSubjectProjectionPolicy, SubjectProjectionPolicy, VisibilityContext, VisibilityPolicy,
};

use crate::schema::{
    FleetAudience, FleetOrigin, FleetSchema, FleetSubject, GateState, QueueId, SupervisorVerdict,
    WorkerId, gate_state, supervisor_verdict,
};

/// Observer identity with partial cross-team visibility rules.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FleetViewer {
    /// Operations engineer and approver for a specific team/queue.
    ///
    /// Sees `Public`, `CrossTeam`, `TeamOps(home_queue)`, and
    /// `Approvers(home_queue)`, plus `CrossTeam` facts from other queues
    /// (without seeing other queues' internal supervisor telemetry).
    TeamOperator {
        /// The queue whose internal telemetry and approval gates this operator
        /// can view.
        home_queue: QueueId,
    },
    /// Cross-team partner observer who sees shared status (`Public` and
    /// `CrossTeam`) across queues, but no internal `TeamOps` telemetry or
    /// `Approvers` gates.
    PartnerObserver,
    /// A worker viewing shared status plus its own `Visibility::Private`
    /// scratchpad entries.
    Worker {
        /// The observing worker's identity.
        id: WorkerId,
    },
}

impl FleetViewer {
    /// Evaluates whether this viewer's policy permits observing internal
    /// team operational telemetry (`FleetAudience::TeamOps(queue)`) in `queue`.
    ///
    /// Operational views use this observer-relative check — rather than peeking
    /// past visibility filtering — to distinguish *missing evidence* from
    /// *insufficient visibility*.
    #[must_use]
    pub(crate) fn can_observe_team_ops(&self, queue: QueueId) -> bool {
        let probe_address = PresenceAddress::new(FleetSubject::Worker(WorkerId("_")), queue, None);
        let probe_origin = FleetOrigin::Supervisor("_");
        let probe_visibility = Visibility::Restricted(FleetAudience::TeamOps(queue));
        self.allows(&VisibilityContext::new(
            &probe_address,
            &probe_origin,
            &probe_visibility,
        ))
    }
}

impl VisibilityPolicy<FleetSchema> for FleetViewer {
    fn allows(&self, context: &VisibilityContext<'_, FleetSchema>) -> bool {
        match (self, context.visibility) {
            (_, Visibility::Public | Visibility::Restricted(FleetAudience::CrossTeam)) => true,
            (
                Self::TeamOperator { home_queue },
                Visibility::Restricted(
                    FleetAudience::TeamOps(queue) | FleetAudience::Approvers(queue),
                ),
            ) => queue == home_queue,
            (
                Self::PartnerObserver | Self::Worker { .. },
                Visibility::Restricted(FleetAudience::TeamOps(..) | FleetAudience::Approvers(..)),
            ) => false,
            (Self::Worker { id }, Visibility::Private) => {
                *context.origin == FleetOrigin::WorkerSelf(*id)
            }
            (Self::TeamOperator { .. } | Self::PartnerObserver, Visibility::Private) => false,
        }
    }
}

/// Subject projection policy for fleet workers and tasks.
///
/// Precedence:
/// 1. Supervisor-observed failures ([`SupervisorVerdict::Failed`]) outrank
///    everything so a failing task cannot be masked by healthy sibling tasks or
///    optimistic worker self-reports.
/// 2. Actionable gates ([`GateState::NeedsApproval`], [`GateState::BlockedOn`]).
/// 3. [`DefaultSubjectProjectionPolicy`] built-in activity and availability
///    ranks.
/// 4. Origin authority (`Supervisor`, then `Dispatcher`, then `WorkerSelf`).
///
/// Because this comparator does not depend on liveness-only timestamps
/// (`observed_at` or `last_seen`), projected headlines stay invariant across
/// coalesced [`ruthere_store::PublishOutcome::Refreshed`] heartbeats.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FleetProjectionPolicy;

impl FleetProjectionPolicy {
    fn operational_rank(snapshot: &PresenceSnapshot<FleetSchema>) -> u8 {
        if matches!(
            supervisor_verdict(snapshot),
            Some(SupervisorVerdict::Failed { .. })
        ) {
            return 3;
        }
        match gate_state(snapshot) {
            Some(GateState::NeedsApproval { .. }) => 2,
            Some(GateState::BlockedOn { .. }) => 1,
            None => 0,
        }
    }

    const fn origin_rank(origin: FleetOrigin) -> u8 {
        match origin {
            FleetOrigin::Supervisor(..) => 3,
            FleetOrigin::Dispatcher(..) => 2,
            FleetOrigin::WorkerSelf(..) => 1,
        }
    }
}

impl SubjectProjectionPolicy<FleetSchema> for FleetProjectionPolicy {
    fn compare_dominance(
        &self,
        left: &PresenceSnapshot<FleetSchema>,
        right: &PresenceSnapshot<FleetSchema>,
    ) -> Ordering {
        Self::operational_rank(left)
            .cmp(&Self::operational_rank(right))
            .then_with(|| DefaultSubjectProjectionPolicy.compare_dominance(left, right))
            .then_with(|| Self::origin_rank(left.origin).cmp(&Self::origin_rank(right.origin)))
    }
}
