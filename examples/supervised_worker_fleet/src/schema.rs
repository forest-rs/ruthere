// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Domain schema for a supervised fleet of multi-task autonomous workers.
//!
//! Deliberately uses `ruthere`'s existing six-axis [`PresenceSchema`] without
//! adding a seventh task axis:
//!
//! - [`FleetSubject`] models humans, autonomous workers, and durable task
//!   identities independently.
//! - [`QueueId`] models the team/queue context.
//! - [`FleetResource`] scopes worker-side entries to either a specific
//!   [`TaskId`] (`Some(FleetResource::Task(id))`) or worker-process-level
//!   health (`None`).
//! - [`FleetOrigin`] separates self-reported execution from runtime
//!   supervisors, compliance gates, and task dispatchers.

use core::fmt;

use ruthere_core::{ExtensionFacet, PresenceSchema, PresenceSnapshot, Timestamp};

/// Identifier for a unit of work whose identity survives reassignment and
/// worker crashes.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct TaskId(pub(crate) &'static str);

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// Identifier for one specific assignment of a task to a worker.
///
/// Distinct from both [`TaskId`] and [`WorkerId`]: reassigning the same task
/// back to a previous worker allocates a new `AssignmentId` so an unexpired
/// execution lease from an earlier assignment cannot falsely confirm the new
/// assignment.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct AssignmentId(pub(crate) u64);

impl fmt::Display for AssignmentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// Identifier for an autonomous background worker.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct WorkerId(pub(crate) &'static str);

impl fmt::Display for WorkerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// Identifier for a human operator or reviewer.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct HumanId(pub(crate) &'static str);

impl fmt::Display for HumanId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// A participant that can delegate work or own an approval gate.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum Participant {
    /// A human operator.
    Human(HumanId),
    /// An autonomous worker delegating or handing off work.
    Worker(WorkerId),
}

impl fmt::Display for Participant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Human(id) => write!(f, "human:{id}"),
            Self::Worker(id) => write!(f, "worker:{id}"),
        }
    }
}

/// Subject axis in the supervised fleet.
///
/// Modeling `Task(TaskId)` alongside `Worker(WorkerId)` lets task-level
/// coordination facts (assignment, delegation, approval gates, handoffs)
/// persist even after an individual worker crashes, expires, or hands off.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum FleetSubject {
    /// An autonomous worker executing zero or more concurrent tasks.
    Worker(WorkerId),
    /// A durable task whose lifecycle outlives individual worker leases.
    Task(TaskId),
}

impl fmt::Display for FleetSubject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Worker(id) => write!(f, "worker:{id}"),
            Self::Task(id) => write!(f, "task:{id}"),
        }
    }
}

/// Context axis: a team-owned work queue.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct QueueId(pub(crate) &'static str);

impl fmt::Display for QueueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// Resource axis scoping facts on a [`FleetSubject`].
///
/// On `FleetSubject::Worker`, `Some(FleetResource::Task(id))` scopes an
/// assertion (execution progress or supervisor corroboration) strictly to task
/// `id`, while `None` scopes it to the worker process as a whole.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum FleetResource {
    /// Execution or supervision scoped to one task on a worker.
    Task(TaskId),
}

impl fmt::Display for FleetResource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Task(id) => write!(f, "task:{id}"),
        }
    }
}

/// Provenance axis distinguishing self-reports from independent observers.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum FleetOrigin {
    /// Self-reported execution claims published by a worker.
    WorkerSelf(WorkerId),
    /// Independent runtime or policy supervisor observing a worker or task.
    ///
    /// Multiple supervisors (for example, a runtime watchdog and a compliance
    /// gate) may concurrently observe the same `(worker, queue, task)`.
    Supervisor(&'static str),
    /// Queue dispatcher owning task assignment, handoffs, and durable gates.
    Dispatcher(&'static str),
}

impl fmt::Display for FleetOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WorkerSelf(id) => write!(f, "worker-self/{id}"),
            Self::Supervisor(id) => write!(f, "supervisor/{id}"),
            Self::Dispatcher(id) => write!(f, "dispatcher/{id}"),
        }
    }
}

/// Restricted visibility audience labels supporting partial cross-team
/// visibility.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) enum FleetAudience {
    /// High-level task and worker status visible to partner teams.
    CrossTeam,
    /// Full operational view (including supervisor telemetry) restricted to
    /// operators of one team/queue.
    TeamOps(QueueId),
    /// Human approval gates restricted to authorized human approvers for a
    /// queue.
    Approvers(QueueId),
}

/// Durable task lifecycle state published on `FleetSubject::Task(id)`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum TaskLifecycle {
    /// Active task assigned to a worker under an explicit [`AssignmentId`].
    Active {
        /// Identifier for this specific assignment epoch.
        assignment: AssignmentId,
        /// Worker currently assigned to execute this task.
        assignee: WorkerId,
        /// Semantic timestamp when this assignment took effect.
        assigned_at: Timestamp,
    },
    /// Completed task; no longer requires a live worker or approval.
    Completed {
        /// Semantic timestamp when the task completed.
        completed_at: Timestamp,
    },
}

/// Explicit semantic progress distinct from liveness heartbeats.
///
/// Scoped to an [`AssignmentId`] so a sparse reassignment acceptance by the
/// same worker cannot inherit stale progress from an earlier assignment and
/// trigger a false stall. A worker can keep refreshing its lease
/// (`observed_at` / `last_seen`) while `advanced_at` stays frozen, revealing an
/// alive-but-stuck process.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct ProgressState {
    /// Assignment epoch this progress measurement belongs to.
    pub(crate) assignment: AssignmentId,
    /// Current named phase or milestone.
    pub(crate) milestone: &'static str,
    /// Monotonic work-unit count completed so far.
    pub(crate) completed_units: u32,
    /// Semantic timestamp of the last meaningful progress advance.
    pub(crate) advanced_at: Timestamp,
}

/// Explicit operational gate requiring human approval or another participant.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum GateState {
    /// Task or worker is paused at a human approval gate.
    NeedsApproval {
        /// Identifier for the gate (e.g., `"wire-transfer"`).
        gate: &'static str,
        /// Short summary of what requires approval.
        reason: &'static str,
        /// Semantic timestamp when approval was requested.
        since: Timestamp,
    },
    /// Task or worker is blocked waiting on a specific human or worker.
    BlockedOn {
        /// Participant whose input unblocks execution.
        target: Participant,
        /// Short explanation of the dependency.
        reason: &'static str,
        /// Semantic timestamp when the block started.
        since: Timestamp,
    },
}

impl fmt::Display for GateState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NeedsApproval { gate, reason, .. } => {
                write!(f, "needs approval [{gate}] ({reason})")
            }
            Self::BlockedOn { target, reason, .. } => {
                write!(f, "blocked on {target} ({reason})")
            }
        }
    }
}

/// Independent supervisor verdict.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum SupervisorVerdict {
    /// Supervisor independently confirms healthy execution at this scope.
    Healthy,
    /// Supervisor observed a concrete failure, policy violation, or stall.
    Failed {
        /// Human-readable diagnosis from the supervisor.
        reason: &'static str,
        /// Semantic timestamp when the failure was detected.
        since: Timestamp,
    },
}

/// Task-level supervisor verdict bound directly to a single [`AssignmentId`].
///
/// Embedding `assignment` inside the verdict facet ensures a sparse supervisor
/// update cannot retarget an older verdict onto a newer assignment. Process-level
/// supervision (`resource: None`) is represented separately via
/// [`FleetFacet::ProcessVerdict`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct TaskVerdict {
    /// Assignment epoch this verdict applies to.
    pub(crate) assignment: AssignmentId,
    /// Independent supervisor verdict for that assignment.
    pub(crate) verdict: SupervisorVerdict,
}

/// Delegation provenance attached to a specific task (never shared implicitly
/// across sibling tasks on the same worker).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Delegation {
    /// Human or worker who delegated this task.
    pub(crate) by: Participant,
    /// Semantic timestamp when delegation occurred.
    pub(crate) delegated_at: Timestamp,
}

/// Recorded handoff of a task from one worker to another under a new
/// [`AssignmentId`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Handoff {
    /// Assignment epoch created by this handoff.
    pub(crate) assignment: AssignmentId,
    /// Worker relinquishing the task.
    pub(crate) from: WorkerId,
    /// Worker taking over the task.
    pub(crate) to: WorkerId,
    /// Semantic timestamp when the handoff occurred.
    pub(crate) handed_off_at: Timestamp,
    /// Short explanation of why the task moved.
    pub(crate) reason: &'static str,
}

/// Extension facets for the supervised worker fleet.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum FleetFacet {
    /// Durable lifecycle state on `FleetSubject::Task`.
    TaskLifecycle(TaskLifecycle),
    /// Assignment epoch acknowledged by a worker's execution entry.
    Assignment(AssignmentId),
    /// Semantic progress milestone and last advancement timestamp.
    Progress(ProgressState),
    /// Actionable human approval or dependency gate.
    Gate(GateState),
    /// Process-level supervisor verdict (`resource: None`).
    ProcessVerdict(SupervisorVerdict),
    /// Task-level supervisor verdict bound directly to an [`AssignmentId`].
    TaskVerdict(TaskVerdict),
    /// Task-scoped delegation metadata.
    Delegation(Delegation),
    /// Recorded worker-to-worker task handoff.
    Handoff(Handoff),
}

/// Stable facet-kind discriminator for [`FleetFacet`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum FleetFacetKind {
    /// Discriminator for [`FleetFacet::TaskLifecycle`].
    TaskLifecycle,
    /// Discriminator for [`FleetFacet::Assignment`].
    Assignment,
    /// Discriminator for [`FleetFacet::Progress`].
    Progress,
    /// Discriminator for [`FleetFacet::Gate`].
    Gate,
    /// Discriminator for [`FleetFacet::ProcessVerdict`].
    ProcessVerdict,
    /// Discriminator for [`FleetFacet::TaskVerdict`].
    TaskVerdict,
    /// Discriminator for [`FleetFacet::Delegation`].
    Delegation,
    /// Discriminator for [`FleetFacet::Handoff`].
    Handoff,
}

impl ExtensionFacet for FleetFacet {
    type Kind = FleetFacetKind;

    fn kind(&self) -> Self::Kind {
        match self {
            Self::TaskLifecycle(..) => FleetFacetKind::TaskLifecycle,
            Self::Assignment(..) => FleetFacetKind::Assignment,
            Self::Progress(..) => FleetFacetKind::Progress,
            Self::Gate(..) => FleetFacetKind::Gate,
            Self::ProcessVerdict(..) => FleetFacetKind::ProcessVerdict,
            Self::TaskVerdict(..) => FleetFacetKind::TaskVerdict,
            Self::Delegation(..) => FleetFacetKind::Delegation,
            Self::Handoff(..) => FleetFacetKind::Handoff,
        }
    }
}

/// Six-axis [`PresenceSchema`] for the supervised worker fleet.
pub(crate) struct FleetSchema;

impl PresenceSchema for FleetSchema {
    type Subject = FleetSubject;
    type Context = QueueId;
    type Resource = FleetResource;
    type Origin = FleetOrigin;
    type Visibility = FleetAudience;
    type Extension = FleetFacet;
}

/// Returns the [`TaskLifecycle`] facet on `snapshot`, if present.
#[must_use]
pub(crate) fn task_lifecycle(snapshot: &PresenceSnapshot<FleetSchema>) -> Option<TaskLifecycle> {
    snapshot.extension_facets().find_map(|facet| match facet {
        FleetFacet::TaskLifecycle(state) => Some(*state),
        _ => None,
    })
}

/// Returns the [`ProgressState`] facet on `snapshot`, if present.
#[must_use]
pub(crate) fn progress_state(snapshot: &PresenceSnapshot<FleetSchema>) -> Option<ProgressState> {
    snapshot.extension_facets().find_map(|facet| match facet {
        FleetFacet::Progress(state) => Some(*state),
        _ => None,
    })
}

/// Returns the [`GateState`] facet on `snapshot`, if present.
#[must_use]
pub(crate) fn gate_state(snapshot: &PresenceSnapshot<FleetSchema>) -> Option<GateState> {
    snapshot.extension_facets().find_map(|facet| match facet {
        FleetFacet::Gate(state) => Some(*state),
        _ => None,
    })
}

/// Returns the [`AssignmentId`] acknowledged by `snapshot`, if present.
#[must_use]
pub(crate) fn assignment_id(snapshot: &PresenceSnapshot<FleetSchema>) -> Option<AssignmentId> {
    snapshot.extension_facets().find_map(|facet| match facet {
        FleetFacet::Assignment(id) => Some(*id),
        _ => None,
    })
}

/// Returns the process-level [`SupervisorVerdict`] facet on `snapshot` only
/// when `snapshot.origin` is an authoritative [`FleetOrigin::Supervisor`] and
/// `snapshot.address.resource` is `None`.
#[must_use]
pub(crate) fn process_verdict(
    snapshot: &PresenceSnapshot<FleetSchema>,
) -> Option<SupervisorVerdict> {
    if !matches!(snapshot.origin, FleetOrigin::Supervisor(..))
        || snapshot.address.resource.is_some()
    {
        return None;
    }
    snapshot.extension_facets().find_map(|facet| match facet {
        FleetFacet::ProcessVerdict(verdict) => Some(*verdict),
        _ => None,
    })
}

/// Returns the assignment-bound [`TaskVerdict`] facet on `snapshot` only when
/// `snapshot.origin` is an authoritative [`FleetOrigin::Supervisor`] and
/// `snapshot.address.resource` targets a [`FleetResource::Task`].
#[must_use]
pub(crate) fn task_verdict(snapshot: &PresenceSnapshot<FleetSchema>) -> Option<TaskVerdict> {
    if !matches!(snapshot.origin, FleetOrigin::Supervisor(..))
        || !matches!(snapshot.address.resource, Some(FleetResource::Task(..)))
    {
        return None;
    }
    snapshot.extension_facets().find_map(|facet| match facet {
        FleetFacet::TaskVerdict(report) => Some(*report),
        _ => None,
    })
}

/// Returns the [`SupervisorVerdict`] on `snapshot` only when `snapshot.origin`
/// is an authoritative [`FleetOrigin::Supervisor`] and the verdict facet matches
/// the snapshot's scope (`ProcessVerdict` for `resource: None`, `TaskVerdict`
/// for `resource: Some(FleetResource::Task(..))`).
///
/// Self-asserted verdicts published by `WorkerSelf` or `Dispatcher` are ignored
/// so they cannot be mistaken for independent supervision in projections,
/// health reports, or UI output.
#[must_use]
pub(crate) fn supervisor_verdict(
    snapshot: &PresenceSnapshot<FleetSchema>,
) -> Option<SupervisorVerdict> {
    match snapshot.address.resource {
        None => process_verdict(snapshot),
        Some(FleetResource::Task(..)) => task_verdict(snapshot).map(|report| report.verdict),
    }
}

/// Returns the [`Delegation`] facet on `snapshot`, if present.
#[must_use]
pub(crate) fn delegation(snapshot: &PresenceSnapshot<FleetSchema>) -> Option<Delegation> {
    snapshot.extension_facets().find_map(|facet| match facet {
        FleetFacet::Delegation(info) => Some(*info),
        _ => None,
    })
}

/// Returns the [`Handoff`] facet on `snapshot`, if present.
#[must_use]
pub(crate) fn handoff(snapshot: &PresenceSnapshot<FleetSchema>) -> Option<Handoff> {
    snapshot.extension_facets().find_map(|facet| match facet {
        FleetFacet::Handoff(info) => Some(*info),
        _ => None,
    })
}
