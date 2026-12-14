// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Derived operational views for the supervised worker fleet.
//!
//! All views operate strictly over live (unexpired at `now`), viewer-visible
//! snapshots from [`InMemoryStore<FleetSchema>`]:
//!
//! - [`task_health_report`]: per-`(worker, task)` scoped corroboration with
//!   observer-relative epistemology (`Corroborated`, `ObservedFailure`,
//!   `MissingEvidence`, `InsufficientVisibility`) plus independent progress vs.
//!   liveness detection (`AliveWithoutProgress`).
//! - [`approval_queue`]: prioritized approval and dependency gates across
//!   workers and durable task subjects, ordered by semantic `since` timestamps,
//!   suppressing gates for visibly completed tasks, and attributing delegation
//!   strictly to the matching task.
//! - [`orphan_and_handoff_report`]: cross-references durable
//!   `FleetSubject::Task` lifecycles against active worker execution claims,
//!   preserving observer-relative visibility (`Active`, `Orphaned`,
//!   `InsufficientVisibility`) and all concurrent pending gates.

use std::collections::{BTreeMap, BTreeSet};

use ruthere_core::{Activity, Availability, PresenceSnapshot, Timestamp};
use ruthere_store::{InMemoryStore, VisibilityPolicy};

use crate::policy::FleetViewer;
use crate::schema::{
    AssignmentId, Delegation, FleetOrigin, FleetResource, FleetSchema, FleetSubject, GateState,
    Handoff, Participant, QueueId, SupervisorVerdict, TaskId, TaskLifecycle, WorkerId,
    assignment_id, delegation, gate_state, handoff, process_verdict, progress_state,
    task_lifecycle, task_verdict,
};

/// Returns `Some((worker, task))` when `snapshot` represents a live
/// `WorkerSelf` active execution claim.
///
/// Used consistently across [`task_health_report`] and
/// [`orphan_and_handoff_report`] so an explicitly `Offline` or non-active
/// (`Idle` / `Observing` / unset) worker entry never counts as actively
/// executing a task.
fn active_execution_claim(snapshot: &PresenceSnapshot<FleetSchema>) -> Option<(WorkerId, TaskId)> {
    let (
        FleetSubject::Worker(worker),
        Some(FleetResource::Task(task)),
        FleetOrigin::WorkerSelf(self_worker),
    ) = (
        snapshot.address.subject,
        snapshot.address.resource,
        snapshot.origin,
    )
    else {
        return None;
    };
    if self_worker != worker {
        return None;
    }
    if snapshot.availability() == Some(Availability::Offline) {
        return None;
    }
    matches!(
        snapshot.activity(),
        Some(Activity::Acting | Activity::Editing)
    )
    .then_some((worker, task))
}

/// Deterministic sort key for [`GateState`] entries (approval before blocked,
/// then oldest semantic `since` timestamp, then asserting origin).
const fn gate_sort_key(gate: GateState, origin: FleetOrigin) -> (u8, Timestamp, FleetOrigin) {
    match gate {
        GateState::NeedsApproval { since, .. } => (0, since, origin),
        GateState::BlockedOn { since, .. } => (1, since, origin),
    }
}

/// Deterministic priority key for resolving competing authoritative dispatcher
/// [`TaskLifecycle`] assertions (latest semantic timestamp, preferring
/// `Completed` on ties, then assignment epoch, then origin).
const fn lifecycle_rank(
    lifecycle: TaskLifecycle,
    origin: FleetOrigin,
) -> (Timestamp, u8, u64, FleetOrigin) {
    match lifecycle {
        TaskLifecycle::Active {
            assignment,
            assigned_at,
            ..
        } => (assigned_at, 0, assignment.0, origin),
        TaskLifecycle::Completed { completed_at } => (completed_at, 1, u64::MAX, origin),
    }
}

/// Observer-relative corroboration state for one `(worker, queue, task)`
/// execution claim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CorroborationStatus {
    /// At least one live visible supervisor independently corroborated this
    /// specific `(worker, task)` and none reported a failure.
    Corroborated {
        /// Number of distinct live supervisors corroborating this task.
        supervisor_count: usize,
    },
    /// At least one live visible supervisor reported a failure on this
    /// `(worker, task)` (even if another supervisor still reports healthy).
    ObservedFailure {
        /// Supervisor that reported the failure.
        supervisor: &'static str,
        /// Failure diagnosis.
        reason: &'static str,
        /// Semantic timestamp when the failure was detected.
        since: Timestamp,
    },
    /// The viewer is authorized to see team operational telemetry for this
    /// queue, yet no live supervisor entry exists for this specific
    /// `(worker, task)`.
    ///
    /// Worker-level process health (`resource: None`) or corroboration of a
    /// sibling task on the same worker does not satisfy task-scoped
    /// corroboration.
    MissingEvidence,
    /// The viewer's visibility policy does not grant access to internal
    /// team operational telemetry for this queue, so absence of visible
    /// supervisor entries cannot be interpreted as missing corroboration.
    InsufficientVisibility,
}

/// Progress-vs-liveness assessment for one `(worker, queue, task)` entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProgressAssessment {
    /// Semantic progress advanced within `progress_stall_threshold` of `now`.
    Advancing {
        /// Current milestone name.
        milestone: &'static str,
        /// Completed work units reported at last progress advance.
        completed_units: u32,
        /// Semantic timestamp of the last progress advance.
        advanced_at: Timestamp,
    },
    /// The worker's lease is still live at `now`, yet semantic progress has not
    /// advanced for at least `progress_stall_threshold` timestamp units.
    AliveWithoutProgress {
        /// Milestone where progress stopped advancing.
        milestone: &'static str,
        /// Completed work units frozen since `advanced_at`.
        completed_units: u32,
        /// Semantic timestamp of the last progress advance.
        advanced_at: Timestamp,
        /// Elapsed units since `advanced_at` at `now`.
        stalled_for: u64,
    },
    /// No explicit `ProgressState` facet was asserted on this task entry.
    Unreported,
}

/// Per-`(worker, queue, task)` operational health summary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TaskHealthEntry {
    /// Queue containing the task.
    pub(crate) queue: QueueId,
    /// Worker claiming execution of the task.
    pub(crate) worker: WorkerId,
    /// Task identifier.
    pub(crate) task: TaskId,
    /// Assignment epoch acknowledged by the worker's execution claim, if any.
    pub(crate) assignment: Option<AssignmentId>,
    /// Observer-relative corroboration verdict for this exact
    /// `(worker, task, assignment)`.
    pub(crate) corroboration: CorroborationStatus,
    /// Progress assessment for this exact assignment epoch, independent of
    /// liveness heartbeats.
    pub(crate) progress: ProgressAssessment,
    /// Whether the worker has live visible process-level supervisor health
    /// (`resource: None`), kept explicitly separate from task corroboration.
    pub(crate) worker_process_corroborated: bool,
}

/// Evaluates assignment-scoped corroboration and progress-vs-liveness for every
/// live active worker task claim across `queues` at time `now`.
///
/// Both [`TaskVerdict`](crate::schema::TaskVerdict) and
/// [`ProgressState`](crate::schema::ProgressState) embed their [`AssignmentId`]
/// directly and must match the worker claim's current [`AssignmentId`] exactly.
/// Sparse supervisor updates or clearing the worker's assignment facet
/// therefore cannot resurrect stale verdicts or stale progress from an earlier
/// assignment. Snapshots whose [`ruthere_core::Expiry`] has elapsed by `now`
/// are excluded even if [`InMemoryStore::expire`] has not been run yet.
#[must_use]
pub(crate) fn task_health_report(
    store: &InMemoryStore<FleetSchema>,
    queues: &[QueueId],
    viewer: &FleetViewer,
    now: Timestamp,
    progress_stall_threshold: u64,
) -> Vec<TaskHealthEntry> {
    let mut report = Vec::new();

    for &queue in queues {
        let live_snapshots: Vec<PresenceSnapshot<FleetSchema>> = store
            .snapshots_in_context_visible(&queue, viewer)
            .into_iter()
            .filter(|snapshot| !snapshot.expiry.is_expired_by(now))
            .collect();

        let can_see_team_ops = viewer.can_observe_team_ops(queue);

        type SupervisorScopeKey = (WorkerId, TaskId, AssignmentId);
        type SupervisorVerdictList = Vec<(&'static str, SupervisorVerdict)>;

        let mut process_corroborated_workers: BTreeSet<WorkerId> = BTreeSet::new();
        let mut task_supervisors: BTreeMap<SupervisorScopeKey, SupervisorVerdictList> =
            BTreeMap::new();
        let mut self_claims: BTreeMap<(WorkerId, TaskId), &PresenceSnapshot<FleetSchema>> =
            BTreeMap::new();

        for snapshot in &live_snapshots {
            if let Some((worker, task)) = active_execution_claim(snapshot) {
                self_claims.insert((worker, task), snapshot);
                continue;
            }
            let FleetSubject::Worker(worker) = snapshot.address.subject else {
                continue;
            };
            match (snapshot.origin, snapshot.address.resource) {
                (FleetOrigin::Supervisor(..), None) => {
                    if matches!(process_verdict(snapshot), Some(SupervisorVerdict::Healthy)) {
                        process_corroborated_workers.insert(worker);
                    }
                }
                (FleetOrigin::Supervisor(sup_name), Some(FleetResource::Task(task))) => {
                    if let Some(report) = task_verdict(snapshot) {
                        task_supervisors
                            .entry((worker, task, report.assignment))
                            .or_default()
                            .push((sup_name, report.verdict));
                    }
                }
                _ => {}
            }
        }

        for ((worker, task), claim) in self_claims {
            let claim_assignment = assignment_id(claim);
            let corroboration = if let Some(verdicts) = claim_assignment
                .and_then(|assignment| task_supervisors.get(&(worker, task, assignment)))
            {
                // Any supervisor failure overrides healthy verdicts from other
                // concurrent supervisors (e.g., compliance gate vs watchdog).
                let worst_failure = verdicts
                    .iter()
                    .filter_map(|&(supervisor, verdict)| match verdict {
                        SupervisorVerdict::Failed { reason, since } => {
                            Some((since, supervisor, reason))
                        }
                        SupervisorVerdict::Healthy => None,
                    })
                    .min_by_key(|&(since, supervisor, _)| (since, supervisor));

                if let Some((since, supervisor, reason)) = worst_failure {
                    CorroborationStatus::ObservedFailure {
                        supervisor,
                        reason,
                        since,
                    }
                } else {
                    CorroborationStatus::Corroborated {
                        supervisor_count: verdicts.len(),
                    }
                }
            } else if can_see_team_ops {
                CorroborationStatus::MissingEvidence
            } else {
                CorroborationStatus::InsufficientVisibility
            };

            let matching_progress =
                progress_state(claim).filter(|state| claim_assignment == Some(state.assignment));

            let progress = match matching_progress {
                Some(state) => {
                    let stalled_for = now.get().saturating_sub(state.advanced_at.get());
                    if stalled_for >= progress_stall_threshold {
                        ProgressAssessment::AliveWithoutProgress {
                            milestone: state.milestone,
                            completed_units: state.completed_units,
                            advanced_at: state.advanced_at,
                            stalled_for,
                        }
                    } else {
                        ProgressAssessment::Advancing {
                            milestone: state.milestone,
                            completed_units: state.completed_units,
                            advanced_at: state.advanced_at,
                        }
                    }
                }
                None => ProgressAssessment::Unreported,
            };

            report.push(TaskHealthEntry {
                queue,
                worker,
                task,
                assignment: claim_assignment,
                corroboration,
                progress,
                worker_process_corroborated: process_corroborated_workers.contains(&worker),
            });
        }
    }

    report
}

/// One actionable approval or dependency gate surfaced by [`approval_queue`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ApprovalQueueItem {
    /// Queue where the gate lives.
    pub(crate) queue: QueueId,
    /// Task associated with the gate.
    pub(crate) task: TaskId,
    /// Subject carrying the gate (`FleetSubject::Task` for durable gates, or
    /// `FleetSubject::Worker` for worker-asserted gates).
    pub(crate) subject: FleetSubject,
    /// Origin that asserted the gate.
    pub(crate) origin: FleetOrigin,
    /// Delegation strictly scoped to `task`, if visible.
    pub(crate) delegation: Option<Delegation>,
    /// Concrete approval or blocking gate.
    pub(crate) gate: GateState,
    /// Semantic timestamp when the gate opened (stable across heartbeats).
    pub(crate) since: Timestamp,
}

/// Builds a heartbeat-stable queue of open approval gates and dependency blocks
/// targeting `for_participant` across `queues` at time `now`.
///
/// Gates belonging to tasks whose authoritative dispatcher lifecycle is
/// [`TaskLifecycle::Completed`] are suppressed (including gates published by
/// independent origins). Delegation represents **current task ownership**:
/// resolved deterministically across authoritative `FleetOrigin::Dispatcher`
/// snapshots on `FleetSubject::Task(task)` (preferring the resolved dispatcher
/// value over any stale delegation attached to an individual gate snapshot,
/// falling back to the gate snapshot only when no dispatcher delegation is
/// present).
#[must_use]
pub(crate) fn approval_queue<P>(
    store: &InMemoryStore<FleetSchema>,
    queues: &[QueueId],
    viewer: &P,
    for_participant: Participant,
    now: Timestamp,
) -> Vec<ApprovalQueueItem>
where
    P: VisibilityPolicy<FleetSchema>,
{
    let mut items = Vec::new();

    for &queue in queues {
        let live_snapshots: Vec<PresenceSnapshot<FleetSchema>> = store
            .snapshots_in_context_visible(&queue, viewer)
            .into_iter()
            .filter(|snapshot| !snapshot.expiry.is_expired_by(now))
            .collect();

        let mut task_lifecycles: BTreeMap<TaskId, (TaskLifecycle, FleetOrigin)> = BTreeMap::new();
        let mut task_delegations: BTreeMap<TaskId, (Delegation, FleetOrigin)> = BTreeMap::new();

        for snapshot in &live_snapshots {
            let FleetSubject::Task(task) = snapshot.address.subject else {
                continue;
            };
            if !matches!(snapshot.origin, FleetOrigin::Dispatcher(..)) {
                continue;
            }
            if let Some(lifecycle) = task_lifecycle(snapshot) {
                let replace = task_lifecycles
                    .get(&task)
                    .is_none_or(|&(prev, prev_origin)| {
                        lifecycle_rank(lifecycle, snapshot.origin)
                            > lifecycle_rank(prev, prev_origin)
                    });
                if replace {
                    task_lifecycles.insert(task, (lifecycle, snapshot.origin));
                }
            }
            if let Some(info) = delegation(snapshot) {
                let replace = task_delegations
                    .get(&task)
                    .is_none_or(|&(prev, prev_origin)| {
                        (info.delegated_at, snapshot.origin) > (prev.delegated_at, prev_origin)
                    });
                if replace {
                    task_delegations.insert(task, (info, snapshot.origin));
                }
            }
        }

        let completed_tasks: BTreeSet<TaskId> = task_lifecycles
            .iter()
            .filter_map(|(&task, &(lifecycle, _))| {
                matches!(lifecycle, TaskLifecycle::Completed { .. }).then_some(task)
            })
            .collect();

        for snapshot in &live_snapshots {
            let Some(gate) = gate_state(snapshot) else {
                continue;
            };
            let since = match gate {
                GateState::NeedsApproval { since, .. } => Some(since),
                GateState::BlockedOn { target, since, .. } if target == for_participant => {
                    Some(since)
                }
                GateState::BlockedOn { .. } => None,
            };
            let Some(since) = since else {
                continue;
            };

            let task = match (snapshot.address.subject, snapshot.address.resource) {
                (FleetSubject::Task(task), _)
                | (FleetSubject::Worker(..), Some(FleetResource::Task(task))) => task,
                (FleetSubject::Worker(..), None) => continue,
            };

            if completed_tasks.contains(&task) {
                continue;
            }

            // Delegation represents current task ownership: prefer the
            // deterministically resolved dispatcher delegation on
            // FleetSubject::Task(task) over any delegation carried on the gate
            // snapshot itself.
            let task_delegation = task_delegations
                .get(&task)
                .map(|&(d, _)| d)
                .or_else(|| delegation(snapshot));

            items.push(ApprovalQueueItem {
                queue,
                task,
                subject: snapshot.address.subject,
                origin: snapshot.origin,
                delegation: task_delegation,
                gate,
                since,
            });
        }
    }

    items.sort_by_key(|item| {
        let priority = match item.gate {
            GateState::NeedsApproval { .. } => 0_u8,
            GateState::BlockedOn { .. } => 1_u8,
        };
        (priority, item.since, item.queue, item.task, item.origin)
    });

    items
}

/// Observer-relative execution status for an assigned or receiving worker on a
/// task.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AssigneeStatus {
    /// A live visible active execution entry confirms the worker is executing
    /// this task.
    Active,
    /// The viewer has `TeamOps` visibility for this queue and no live active
    /// execution entry exists for the worker.
    Orphaned,
    /// No active execution entry is visible to this viewer, and the viewer
    /// lacks `TeamOps` visibility to rule out a live team-internal worker
    /// execution.
    InsufficientVisibility,
}

/// One pending durable gate attached to a task, paired with its asserting
/// origin.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PendingGate {
    /// Origin that asserted this gate (for example, finance vs compliance
    /// approval service).
    pub(crate) origin: FleetOrigin,
    /// The gate state itself.
    pub(crate) gate: GateState,
}

/// An active task whose assigned worker has no live active execution entry
/// matching its current [`AssignmentId`] at `now` (confirmed under full
/// `TeamOps` visibility).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OrphanedTask {
    /// Queue owning the task.
    pub(crate) queue: QueueId,
    /// Orphaned task identifier.
    pub(crate) task: TaskId,
    /// Current assignment epoch that lacks a live active worker.
    pub(crate) assignment: AssignmentId,
    /// Worker that was assigned for this epoch.
    pub(crate) last_assignee: WorkerId,
    /// Semantic timestamp when this assignment began.
    pub(crate) assigned_at: Timestamp,
    /// All visible pending gates still attached to the task, ordered
    /// deterministically by semantic priority and `since`.
    pub(crate) pending_gates: Vec<PendingGate>,
}

/// An active task whose assignee status cannot be determined because the
/// viewer lacks `TeamOps` visibility for the queue.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UnverifiableTask {
    /// Queue owning the task.
    pub(crate) queue: QueueId,
    /// Task identifier.
    pub(crate) task: TaskId,
    /// Current assignment epoch being checked.
    pub(crate) assignment: AssignmentId,
    /// Assigned worker whose execution cannot be verified by this viewer.
    pub(crate) assignee: WorkerId,
    /// Semantic timestamp when this assignment began.
    pub(crate) assigned_at: Timestamp,
}

/// A live task whose current winning assignment was created by a worker-to-worker
/// handoff.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TaskHandoffSummary {
    /// Queue owning the task.
    pub(crate) queue: QueueId,
    /// Task identifier.
    pub(crate) task: TaskId,
    /// Recorded handoff metadata matching the winning assignment.
    pub(crate) handoff: Handoff,
    /// Observer-relative status of the receiving worker for this exact
    /// [`AssignmentId`] at `now`.
    pub(crate) receiver_status: AssigneeStatus,
    /// All visible pending gates that survived the handoff, ordered
    /// deterministically by semantic priority and `since`.
    pub(crate) pending_gates: Vec<PendingGate>,
}

/// A previous handoff facet that has been superseded by a newer assignment (or
/// task completion) and is retained only as historical provenance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HistoricalHandoff {
    /// Queue owning the task.
    pub(crate) queue: QueueId,
    /// Task identifier.
    pub(crate) task: TaskId,
    /// The superseded handoff record.
    pub(crate) handoff: Handoff,
}

/// Combined observer-relative report of orphaned tasks, unverifiable tasks,
/// current handoffs, and historical (superseded) handoffs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OrphanAndHandoffReport {
    /// Active tasks confirmed orphaned under full `TeamOps` visibility.
    pub(crate) orphaned: Vec<OrphanedTask>,
    /// Active tasks with no visible active assignee where the viewer lacks
    /// `TeamOps` visibility to rule out team-internal worker execution.
    pub(crate) unverifiable: Vec<UnverifiableTask>,
    /// Active tasks whose winning assignment matches a recorded handoff.
    pub(crate) handoffs: Vec<TaskHandoffSummary>,
    /// Recorded handoffs superseded by a newer assignment or task completion.
    pub(crate) historical_handoffs: Vec<HistoricalHandoff>,
}

/// Cross-references durable `FleetSubject::Task` entries against live active
/// worker execution entries at `now` to surface orphaned work, unverifiable
/// assignments, current handoffs, and superseded historical handoffs.
///
/// Worker execution confirms a task assignment only when:
/// - the entry passes [`active_execution_claim`] (live, non-`Offline`, `Acting`
///   or `Editing`),
/// - its acknowledged [`FleetFacet::Assignment`](crate::schema::FleetFacet::Assignment)
///   matches the winning assignment's [`AssignmentId`], and
/// - its `observed_at` is at or after the assignment's `assigned_at`.
///
/// Only `FleetOrigin::Dispatcher` entries are authoritative for
/// [`TaskLifecycle`] and [`Handoff`], resolved deterministically by semantic
/// timestamp. Every visible dispatcher [`Handoff`] facet is retained in
/// deterministic order; one matching the winning active assignment is reported
/// as current in `handoffs`, while all others are classified explicitly in
/// `historical_handoffs`. All concurrent visible [`GateState`] facets on a
/// task are preserved in deterministic order rather than overwriting one
/// another.
#[must_use]
pub(crate) fn orphan_and_handoff_report(
    store: &InMemoryStore<FleetSchema>,
    queues: &[QueueId],
    viewer: &FleetViewer,
    now: Timestamp,
) -> OrphanAndHandoffReport {
    let mut orphaned = Vec::new();
    let mut unverifiable = Vec::new();
    let mut handoffs = Vec::new();
    let mut historical_handoffs = Vec::new();

    for &queue in queues {
        let live_snapshots: Vec<PresenceSnapshot<FleetSchema>> = store
            .snapshots_in_context_visible(&queue, viewer)
            .into_iter()
            .filter(|snapshot| !snapshot.expiry.is_expired_by(now))
            .collect();

        let can_see_team_ops = viewer.can_observe_team_ops(queue);

        // Map (worker, task, assignment_id) -> latest observed_at of live
        // active execution claims acknowledging that exact assignment epoch.
        let mut active_worker_assignments: BTreeMap<(WorkerId, TaskId, AssignmentId), Timestamp> =
            BTreeMap::new();
        for snapshot in &live_snapshots {
            if let Some((worker, task)) = active_execution_claim(snapshot)
                && let Some(acked_assignment) = assignment_id(snapshot)
            {
                active_worker_assignments
                    .entry((worker, task, acked_assignment))
                    .and_modify(|ts| *ts = (*ts).max(snapshot.observed_at))
                    .or_insert(snapshot.observed_at);
            }
        }

        #[derive(Default)]
        struct TaskDurableState {
            lifecycle: Option<(TaskLifecycle, FleetOrigin)>,
            pending_gates: Vec<PendingGate>,
            handoffs: Vec<(Handoff, FleetOrigin)>,
        }

        // Aggregate per-task durable facets deterministically across origins.
        let mut task_entries: BTreeMap<TaskId, TaskDurableState> = BTreeMap::new();
        for snapshot in &live_snapshots {
            let FleetSubject::Task(task) = snapshot.address.subject else {
                continue;
            };
            let entry = task_entries.entry(task).or_default();
            if matches!(snapshot.origin, FleetOrigin::Dispatcher(..)) {
                if let Some(lifecycle) = task_lifecycle(snapshot) {
                    let replace = entry.lifecycle.is_none_or(|(prev, prev_origin)| {
                        lifecycle_rank(lifecycle, snapshot.origin)
                            > lifecycle_rank(prev, prev_origin)
                    });
                    if replace {
                        entry.lifecycle = Some((lifecycle, snapshot.origin));
                    }
                }
                if let Some(info) = handoff(snapshot) {
                    entry.handoffs.push((info, snapshot.origin));
                }
            }
            if let Some(gate) = gate_state(snapshot) {
                entry.pending_gates.push(PendingGate {
                    origin: snapshot.origin,
                    gate,
                });
            }
        }

        for (task, mut state) in task_entries {
            let Some((lifecycle, _)) = state.lifecycle else {
                continue;
            };

            state
                .handoffs
                .sort_by_key(|&(info, origin)| (info.handed_off_at, info.assignment, origin));

            let TaskLifecycle::Active {
                assignment,
                assignee,
                assigned_at,
            } = lifecycle
            else {
                // Completed tasks classify all visible handoff facets as historical.
                for (info, _) in state.handoffs {
                    historical_handoffs.push(HistoricalHandoff {
                        queue,
                        task,
                        handoff: info,
                    });
                }
                continue;
            };

            state
                .pending_gates
                .sort_by_key(|pending| gate_sort_key(pending.gate, pending.origin));

            let has_matching_execution = active_worker_assignments
                .get(&(assignee, task, assignment))
                .is_some_and(|&observed_at| observed_at >= assigned_at);

            let assignee_status = if has_matching_execution {
                AssigneeStatus::Active
            } else if can_see_team_ops {
                AssigneeStatus::Orphaned
            } else {
                AssigneeStatus::InsufficientVisibility
            };

            match assignee_status {
                AssigneeStatus::Active => {}
                AssigneeStatus::Orphaned => {
                    orphaned.push(OrphanedTask {
                        queue,
                        task,
                        assignment,
                        last_assignee: assignee,
                        assigned_at,
                        pending_gates: state.pending_gates.clone(),
                    });
                }
                AssigneeStatus::InsufficientVisibility => {
                    unverifiable.push(UnverifiableTask {
                        queue,
                        task,
                        assignment,
                        assignee,
                        assigned_at,
                    });
                }
            }

            for (info, _) in state.handoffs {
                let is_current_handoff = info.assignment == assignment
                    && info.to == assignee
                    && info.handed_off_at == assigned_at;

                if is_current_handoff {
                    handoffs.push(TaskHandoffSummary {
                        queue,
                        task,
                        handoff: info,
                        receiver_status: assignee_status,
                        pending_gates: state.pending_gates.clone(),
                    });
                } else {
                    historical_handoffs.push(HistoricalHandoff {
                        queue,
                        task,
                        handoff: info,
                    });
                }
            }
        }
    }

    OrphanAndHandoffReport {
        orphaned,
        unverifiable,
        handoffs,
        historical_handoffs,
    }
}
