// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Runnable example demonstrating a supervised fleet of multi-task autonomous
//! background workers built on `ruthere`'s existing six-axis `PresenceSchema`.
//!
//! Scenarios demonstrated:
//! 1. Independent task identity (`FleetSubject::Task` alongside
//!    `FleetSubject::Worker` with `FleetResource::Task`), allowing one worker
//!    to execute multiple concurrent tasks with distinct delegators and
//!    allowing tasks to outlive worker leases.
//! 2. Scoped corroboration: process-level supervision (`resource: None`) and
//!    corroboration of task A do not mask missing supervision on sibling task B.
//! 3. Observer-relative knowledge: distinguishing `ObservedFailure`,
//!    `MissingEvidence`, and `InsufficientVisibility` across both task health
//!    and orphan/handoff reports under partial cross-team visibility.
//! 4. Progress independent of liveness: detecting a worker whose heartbeats
//!    keep its lease alive while its semantic progress milestone stops moving.
//! 5. Task handoffs, orphaned work, and completion: tasks surviving
//!    reassignment and worker crashes with durable approval gates intact, and
//!    completed tasks suppressing remaining gates.
//! 6. Semantic timestamps (`since`, `advanced_at`, `delegated_at`,
//!    `handed_off_at`) published along a physically causal timeline and
//!    remaining stable across coalesced heartbeats.

mod policy;
mod schema;
mod ui;
mod views;

use ruthere::{
    Activity, Availability, ExpiryPolicy, PresenceAddress, PresenceBeacon, PresenceEntryKey,
    PresenceServer, PublishOutcome, Timestamp, Visibility,
};

use policy::{FleetProjectionPolicy, FleetViewer};
use schema::{
    AssignmentId, Delegation, FleetAudience, FleetFacet, FleetOrigin, FleetResource, FleetSchema,
    FleetSubject, GateState, Handoff, HumanId, Participant, ProgressState, QueueId,
    SupervisorVerdict, TaskId, TaskLifecycle, TaskVerdict, WorkerId, supervisor_verdict,
};
use ui::{
    COLOR_BLUE, COLOR_CYAN, COLOR_GREEN, COLOR_MAGENTA, COLOR_RED, COLOR_YELLOW, StyleFlags, Ui,
};
use views::{
    AssigneeStatus, CorroborationStatus, PendingGate, ProgressAssessment, approval_queue,
    orphan_and_handoff_report, task_health_report,
};

fn main() {
    let ui = Ui::detect();
    let mut server = PresenceServer::<FleetSchema>::new();

    let billing = QueueId("queue:billing");
    let queues = [billing];

    let alice = Participant::Human(HumanId("alice"));
    let bob = Participant::Human(HumanId("bob"));
    let alpha = WorkerId("alpha");
    let beta = WorkerId("beta");
    let gamma = WorkerId("gamma");
    let delta = WorkerId("delta");

    let inv_101 = TaskId("inv-101");
    let inv_102 = TaskId("inv-102");
    let payout_201 = TaskId("payout-201");
    let audit_301 = TaskId("audit-301");

    let ops_viewer = FleetViewer::TeamOperator {
        home_queue: billing,
    };
    let partner_viewer = FleetViewer::PartnerObserver;
    let worker_viewer = FleetViewer::Worker { id: alpha };

    // -------------------------------------------------------------------------
    // 1. Fleet startup at t=100 (all semantic timestamps <= observed_at)
    // -------------------------------------------------------------------------
    let dispatcher = FleetOrigin::Dispatcher("billing-dispatch");
    let runtime_sup = FleetOrigin::Supervisor("runtime-watchdog");
    let compliance_sup = FleetOrigin::Supervisor("compliance-gate");

    // Durable task records (outlive individual worker leases).
    let task_101_beacon = PresenceBeacon::<FleetSchema>::new(
        PresenceAddress::new(FleetSubject::Task(inv_101), billing, None),
        dispatcher,
    )
    .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam));

    let task_101_gate_beacon = PresenceBeacon::<FleetSchema>::new(
        PresenceAddress::new(FleetSubject::Task(inv_101), billing, None),
        FleetOrigin::Dispatcher("approval-service"),
    )
    .with_visibility(Visibility::Restricted(FleetAudience::Approvers(billing)));

    let task_102_beacon = PresenceBeacon::<FleetSchema>::new(
        PresenceAddress::new(FleetSubject::Task(inv_102), billing, None),
        dispatcher,
    )
    .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam));

    let task_201_beacon = PresenceBeacon::<FleetSchema>::new(
        PresenceAddress::new(FleetSubject::Task(payout_201), billing, None),
        dispatcher,
    )
    .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam));

    let task_301_beacon = PresenceBeacon::<FleetSchema>::new(
        PresenceAddress::new(FleetSubject::Task(audit_301), billing, None),
        dispatcher,
    )
    .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam));

    let task_301_gate_beacon = PresenceBeacon::<FleetSchema>::new(
        PresenceAddress::new(FleetSubject::Task(audit_301), billing, None),
        FleetOrigin::Dispatcher("approval-service"),
    )
    .with_visibility(Visibility::Restricted(FleetAudience::Approvers(billing)));

    // Worker alpha runs TWO concurrent tasks (inv-101 and inv-102).
    let alpha_task_101 = PresenceBeacon::<FleetSchema>::new(
        PresenceAddress::new(
            FleetSubject::Worker(alpha),
            billing,
            Some(FleetResource::Task(inv_101)),
        ),
        FleetOrigin::WorkerSelf(alpha),
    )
    .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
    .with_expiry_policy(ExpiryPolicy::After(120));

    let alpha_task_102 = PresenceBeacon::<FleetSchema>::new(
        PresenceAddress::new(
            FleetSubject::Worker(alpha),
            billing,
            Some(FleetResource::Task(inv_102)),
        ),
        FleetOrigin::WorkerSelf(alpha),
    )
    .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
    .with_expiry_policy(ExpiryPolicy::After(120));

    // Runtime supervisor corroborates alpha's worker process (resource: None)
    // and task inv-101, but NOT sibling task inv-102.
    let sup_alpha_process = PresenceBeacon::<FleetSchema>::new(
        PresenceAddress::new(FleetSubject::Worker(alpha), billing, None),
        runtime_sup,
    )
    .with_visibility(Visibility::Restricted(FleetAudience::TeamOps(billing)))
    .with_expiry_policy(ExpiryPolicy::After(120));

    let sup_alpha_101_runtime = PresenceBeacon::<FleetSchema>::new(
        PresenceAddress::new(
            FleetSubject::Worker(alpha),
            billing,
            Some(FleetResource::Task(inv_101)),
        ),
        runtime_sup,
    )
    .with_visibility(Visibility::Restricted(FleetAudience::TeamOps(billing)))
    .with_expiry_policy(ExpiryPolicy::After(120));

    let sup_alpha_101_compliance = PresenceBeacon::<FleetSchema>::new(
        PresenceAddress::new(
            FleetSubject::Worker(alpha),
            billing,
            Some(FleetResource::Task(inv_101)),
        ),
        compliance_sup,
    )
    .with_visibility(Visibility::Restricted(FleetAudience::TeamOps(billing)))
    .with_expiry_policy(ExpiryPolicy::After(120));

    // Worker beta executes payout-201; its process stays alive via heartbeats,
    // but its semantic progress stops advancing after t=100.
    let beta_task_201 = PresenceBeacon::<FleetSchema>::new(
        PresenceAddress::new(
            FleetSubject::Worker(beta),
            billing,
            Some(FleetResource::Task(payout_201)),
        ),
        FleetOrigin::WorkerSelf(beta),
    )
    .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
    .with_expiry_policy(ExpiryPolicy::After(60));

    let sup_beta_201 = PresenceBeacon::<FleetSchema>::new(
        PresenceAddress::new(
            FleetSubject::Worker(beta),
            billing,
            Some(FleetResource::Task(payout_201)),
        ),
        runtime_sup,
    )
    .with_visibility(Visibility::Restricted(FleetAudience::TeamOps(billing)))
    .with_expiry_policy(ExpiryPolicy::After(120));

    // Worker gamma executes audit-301 with a short lease (expires at t=140).
    let gamma_task_301 = PresenceBeacon::<FleetSchema>::new(
        PresenceAddress::new(
            FleetSubject::Worker(gamma),
            billing,
            Some(FleetResource::Task(audit_301)),
        ),
        FleetOrigin::WorkerSelf(gamma),
    )
    .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
    .with_expiry_policy(ExpiryPolicy::After(40));

    let _ = server.receive_all([
        task_101_beacon
            .update_at(Timestamp::new(100))
            .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                assignment: AssignmentId(1),
                assignee: alpha,
                assigned_at: Timestamp::new(100),
            }))
            .set_extension(FleetFacet::Delegation(Delegation {
                by: alice,
                delegated_at: Timestamp::new(100),
            })),
        task_102_beacon
            .update_at(Timestamp::new(100))
            .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                assignment: AssignmentId(2),
                assignee: alpha,
                assigned_at: Timestamp::new(100),
            }))
            .set_extension(FleetFacet::Delegation(Delegation {
                by: bob,
                delegated_at: Timestamp::new(100),
            })),
        task_201_beacon
            .update_at(Timestamp::new(100))
            .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                assignment: AssignmentId(3),
                assignee: beta,
                assigned_at: Timestamp::new(100),
            }))
            .set_extension(FleetFacet::Delegation(Delegation {
                by: alice,
                delegated_at: Timestamp::new(100),
            })),
        task_301_beacon
            .update_at(Timestamp::new(100))
            .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                assignment: AssignmentId(4),
                assignee: gamma,
                assigned_at: Timestamp::new(100),
            }))
            .set_extension(FleetFacet::Delegation(Delegation {
                by: bob,
                delegated_at: Timestamp::new(100),
            })),
        alpha_task_101
            .heartbeat_at(Timestamp::new(100))
            .set_activity(Activity::Acting)
            .set_extension(FleetFacet::Assignment(AssignmentId(1)))
            .set_extension(FleetFacet::Progress(ProgressState {
                assignment: AssignmentId(1),
                milestone: "reconcile-invoices",
                completed_units: 10,
                advanced_at: Timestamp::new(100),
            })),
        alpha_task_102
            .heartbeat_at(Timestamp::new(100))
            .set_activity(Activity::Acting)
            .set_extension(FleetFacet::Assignment(AssignmentId(2)))
            .set_extension(FleetFacet::Progress(ProgressState {
                assignment: AssignmentId(2),
                milestone: "rebuild-tax-index",
                completed_units: 1,
                advanced_at: Timestamp::new(100),
            })),
        sup_alpha_process
            .heartbeat_at(Timestamp::new(100))
            .set_availability(Availability::Available)
            .set_extension(FleetFacet::ProcessVerdict(SupervisorVerdict::Healthy)),
        sup_alpha_101_runtime
            .heartbeat_at(Timestamp::new(100))
            .set_availability(Availability::Available)
            .set_extension(FleetFacet::TaskVerdict(TaskVerdict {
                assignment: AssignmentId(1),
                verdict: SupervisorVerdict::Healthy,
            })),
        sup_alpha_101_compliance
            .heartbeat_at(Timestamp::new(100))
            .set_availability(Availability::Available)
            .set_extension(FleetFacet::TaskVerdict(TaskVerdict {
                assignment: AssignmentId(1),
                verdict: SupervisorVerdict::Healthy,
            })),
        beta_task_201
            .heartbeat_at(Timestamp::new(100))
            .set_activity(Activity::Acting)
            .set_extension(FleetFacet::Assignment(AssignmentId(3)))
            .set_extension(FleetFacet::Progress(ProgressState {
                assignment: AssignmentId(3),
                milestone: "bank-settlement-call",
                completed_units: 3,
                advanced_at: Timestamp::new(100),
            })),
        sup_beta_201
            .heartbeat_at(Timestamp::new(100))
            .set_availability(Availability::Available)
            .set_extension(FleetFacet::TaskVerdict(TaskVerdict {
                assignment: AssignmentId(3),
                verdict: SupervisorVerdict::Healthy,
            })),
        gamma_task_301
            .heartbeat_at(Timestamp::new(100))
            .set_activity(Activity::Acting)
            .set_extension(FleetFacet::Assignment(AssignmentId(4)))
            .set_extension(FleetFacet::Progress(ProgressState {
                assignment: AssignmentId(4),
                milestone: "collect-ledger-proofs",
                completed_units: 5,
                advanced_at: Timestamp::new(100),
            })),
    ]);

    // Causal timeline from t=115..=175: gates open, alpha advances progress,
    // beta sends pure liveness heartbeats without advancing progress.
    let _ = server.receive(
        task_301_gate_beacon
            .update_at(Timestamp::new(115))
            .set_extension(FleetFacet::Gate(GateState::NeedsApproval {
                gate: "audit-signoff",
                reason: "approve compliance export",
                since: Timestamp::new(115),
            })),
    );
    let _ = server.receive(
        task_101_gate_beacon
            .update_at(Timestamp::new(120))
            .set_extension(FleetFacet::Gate(GateState::NeedsApproval {
                gate: "ledger-post",
                reason: "confirm invoice batch total",
                since: Timestamp::new(120),
            })),
    );
    let beta_hb_1 = server.receive(beta_task_201.heartbeat_at(Timestamp::new(140)));
    let _ = server.receive(
        alpha_task_101
            .heartbeat_at(Timestamp::new(165))
            .set_extension(FleetFacet::Progress(ProgressState {
                assignment: AssignmentId(1),
                milestone: "reconcile-invoices",
                completed_units: 42,
                advanced_at: Timestamp::new(165),
            })),
    );
    let _ = server.receive(
        alpha_task_102
            .heartbeat_at(Timestamp::new(170))
            .set_extension(FleetFacet::Progress(ProgressState {
                assignment: AssignmentId(2),
                milestone: "rebuild-tax-index",
                completed_units: 12,
                advanced_at: Timestamp::new(170),
            })),
    );
    let _ = server.receive(
        alpha_task_102
            .heartbeat_at(Timestamp::new(172))
            .set_extension(FleetFacet::Gate(GateState::BlockedOn {
                target: Participant::Worker(beta),
                reason: "waiting on payout-201 settlement table",
                since: Timestamp::new(172),
            })),
    );
    let beta_hb_2 = server.receive(beta_task_201.heartbeat_at(Timestamp::new(175)));

    ui.banner("🏭", "Supervised Worker Fleet Awareness (t=180)");
    ui.kv("queue", &billing.to_string());
    let coalesced = [beta_hb_1, beta_hb_2]
        .iter()
        .filter(|outcome| matches!(outcome, PublishOutcome::Refreshed))
        .count();
    ui.kv(
        "beta liveness heartbeats",
        &format!(
            "{}  {coalesced}/2 coalesced without advancing progress",
            ui.badge("REFRESHED", COLOR_GREEN)
        ),
    );

    // -------------------------------------------------------------------------
    // 2. Observer-relative corroboration & progress-vs-liveness at t=180
    // -------------------------------------------------------------------------
    let now = Timestamp::new(180);
    let ops_health = task_health_report(server.store(), &queues, &ops_viewer, now, 50);
    ui.section("🩺", &format!("Task Health — TeamOperator ({billing})"));
    for entry in &ops_health {
        let corr = format_corroboration(&ui, entry.corroboration);
        let prog = format_progress(&ui, entry.progress);
        let epoch = entry
            .assignment
            .map_or_else(|| "none".to_owned(), |id| id.to_string());
        let proc_tag = if entry.worker_process_corroborated {
            ui.paint("process corroborated", COLOR_GREEN, StyleFlags::DIM)
        } else {
            ui.paint("process uncorroborated", COLOR_YELLOW, StyleFlags::DIM)
        };
        ui.item(&format!(
            "worker:{}  task:{}  {}",
            entry.worker,
            entry.task,
            ui.dim(&format!("({epoch})"))
        ));
        ui.detail("corroboration", &format!("{corr}  ({proc_tag})"));
        ui.detail("progress", &prog);
    }

    let partner_health = task_health_report(server.store(), &queues, &partner_viewer, now, 50);
    ui.section(
        "🔭",
        "Task Health — PartnerObserver (No TeamOps Telemetry Visibility)",
    );
    for entry in &partner_health {
        ui.kv(
            &format!("{} / {}", entry.worker, entry.task),
            &format_corroboration(&ui, entry.corroboration),
        );
    }

    let worker_self_health = task_health_report(server.store(), &queues, &worker_viewer, now, 50);
    ui.kv(
        &format!("worker:{alpha} self view"),
        &format!(
            "{} live task entries  ({})",
            worker_self_health.len(),
            format_corroboration(&ui, worker_self_health[0].corroboration)
        ),
    );

    // -------------------------------------------------------------------------
    // 3. Concurrent supervisor failure overrides healthy peer in projection
    // -------------------------------------------------------------------------
    let _ = server.receive(
        sup_alpha_101_compliance
            .heartbeat_at(Timestamp::new(185))
            .set_extension(FleetFacet::TaskVerdict(TaskVerdict {
                assignment: AssignmentId(1),
                verdict: SupervisorVerdict::Failed {
                    reason: "ledger checksum mismatch",
                    since: Timestamp::new(185),
                },
            })),
    );

    let alpha_summary = server
        .store()
        .subject_summary_in_context_visible_with_policy(
            &FleetSubject::Worker(alpha),
            &billing,
            &ops_viewer,
            &FleetProjectionPolicy,
        )
        .expect("worker alpha summary should exist");
    let dominant = alpha_summary
        .dominant_snapshot()
        .expect("dominant snapshot should exist");
    ui.section(
        "⚖️",
        &format!("Multi-Supervisor Projection for worker:{alpha}"),
    );
    ui.kv(
        "dominant origin",
        &alpha_summary.dominant_origin.to_string(),
    );
    let dom_res = alpha_summary
        .dominant_resource
        .map_or_else(|| "none".to_owned(), |res| res.to_string());
    ui.kv("dominant resource", &dom_res);
    let verdict_label = match supervisor_verdict(dominant) {
        Some(SupervisorVerdict::Healthy) => ui.badge("HEALTHY", COLOR_GREEN),
        Some(SupervisorVerdict::Failed { reason, since }) => format!(
            "{}  {reason} {}",
            ui.badge("FAILED", COLOR_RED),
            ui.dim(&format!("(since t={})", since.get()))
        ),
        None => ui.dim("none"),
    };
    ui.kv("verdict", &verdict_label);

    // -------------------------------------------------------------------------
    // 4. Handoff (alpha -> delta) & Orphaned Work (gamma lease expired at t=140)
    // -------------------------------------------------------------------------
    let alpha_101_key =
        PresenceEntryKey::new(alpha_task_101.address().clone(), *alpha_task_101.origin());
    let _ = server.retract(&alpha_101_key);

    let delta_task_101 = PresenceBeacon::<FleetSchema>::new(
        PresenceAddress::new(
            FleetSubject::Worker(delta),
            billing,
            Some(FleetResource::Task(inv_101)),
        ),
        FleetOrigin::WorkerSelf(delta),
    )
    .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
    .with_expiry_policy(ExpiryPolicy::After(120));

    let _ = server.receive_all([
        task_101_beacon
            .update_at(Timestamp::new(190))
            .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                assignment: AssignmentId(5),
                assignee: delta,
                assigned_at: Timestamp::new(190),
            }))
            .set_extension(FleetFacet::Handoff(Handoff {
                assignment: AssignmentId(5),
                from: alpha,
                to: delta,
                handed_off_at: Timestamp::new(190),
                reason: "reassigned after compliance hold",
            })),
        delta_task_101
            .heartbeat_at(Timestamp::new(190))
            .set_activity(Activity::Acting)
            .set_extension(FleetFacet::Assignment(AssignmentId(5)))
            .set_extension(FleetFacet::Progress(ProgressState {
                assignment: AssignmentId(5),
                milestone: "reverify-checksum",
                completed_units: 42,
                advanced_at: Timestamp::new(190),
            })),
    ]);

    let at_190 = Timestamp::new(190);
    let orphan_report = orphan_and_handoff_report(server.store(), &queues, &ops_viewer, at_190);
    ui.section(
        "🔄",
        "Orphaned Work & Handoffs (t=190, Before expire() Runs)",
    );
    for orphan in &orphan_report.orphaned {
        ui.item(&format!(
            "{}  task:{} {}",
            ui.badge("ORPHANED", COLOR_RED),
            orphan.task,
            ui.dim(&format!("({})", orphan.assignment))
        ));
        ui.detail("last assignee", &format!("worker:{}", orphan.last_assignee));
        let gates = format_gates(&ui, &orphan.pending_gates);
        ui.detail("pending gates", &gates);
    }
    for handoff in &orphan_report.handoffs {
        let status_badge = match handoff.receiver_status {
            AssigneeStatus::Active => ui.badge("RECEIVER ACTIVE", COLOR_GREEN),
            AssigneeStatus::Orphaned => ui.badge("RECEIVER ORPHANED", COLOR_RED),
            AssigneeStatus::InsufficientVisibility => {
                ui.badge("INSUFFICIENT VISIBILITY", COLOR_BLUE)
            }
        };
        ui.item(&format!(
            "{}  task:{} {}  worker:{} -> worker:{}",
            ui.badge("HANDOFF", COLOR_MAGENTA),
            handoff.task,
            ui.dim(&format!("({})", handoff.handoff.assignment)),
            handoff.handoff.from,
            handoff.handoff.to,
        ));
        ui.detail("receiver status", &status_badge);
        ui.detail("reason", handoff.handoff.reason);
        ui.detail("pending gates", &format_gates(&ui, &handoff.pending_gates));
    }

    let approvals = approval_queue(server.store(), &queues, &ops_viewer, alice, at_190);
    ui.section(
        "📥",
        "Approval Queue (t=190, Semantic `since` Order, Per-Task Delegation)",
    );
    for item in &approvals {
        let delegator = item
            .delegation
            .map_or_else(|| "none".to_owned(), |d| d.by.to_string());
        let badge = match item.gate {
            GateState::NeedsApproval { .. } => ui.badge("NEEDS APPROVAL", COLOR_YELLOW),
            GateState::BlockedOn { .. } => ui.badge("BLOCKED", COLOR_RED),
        };
        ui.item(&format!("{badge}  task:{}", item.task));
        ui.detail("gate", &item.gate.to_string());
        ui.detail(
            "metadata",
            &format!(
                "since=t={}, delegated_by={}",
                item.since.get(),
                ui.paint(&delegator, COLOR_BLUE, StyleFlags::BOLD)
            ),
        );
    }

    // Mark inv-101 completed at t=195; its approval gate is suppressed even though
    // approval-service has not retracted its separate gate snapshot yet.
    let at_195 = Timestamp::new(195);
    let _ = server.receive(task_101_beacon.update_at(at_195).set_extension(
        FleetFacet::TaskLifecycle(TaskLifecycle::Completed {
            completed_at: at_195,
        }),
    ));
    let approvals_after_completion =
        approval_queue(server.store(), &queues, &ops_viewer, alice, at_195);
    ui.kv(
        "after inv-101 completes",
        &format!(
            "{}  {} pending approval gate(s) remaining at t=195",
            ui.badge("SUPPRESSED", COLOR_GREEN),
            approvals_after_completion.len()
        ),
    );

    let expired = server.expire(at_195);
    let stats = server.stats();
    ui.section("📊", &format!("Lifecycle & StoreStats (expired={expired})"));
    ui.kv("active entries", &stats.active_entries.to_string());
    ui.kv(
        "lifecycle counters",
        &format!(
            "recorded={}, refreshed={}, retracted={}, expired={}",
            stats.recorded_publishes,
            stats.refreshed_publishes,
            stats.retracted_entries,
            stats.expired_entries
        ),
    );
}

fn format_gates(ui: &Ui, gates: &[PendingGate]) -> String {
    if gates.is_empty() {
        return ui.dim("none");
    }
    gates
        .iter()
        .map(|pending| {
            format!(
                "{} {}",
                pending.gate,
                ui.dim(&format!("({})", pending.origin))
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn format_corroboration(ui: &Ui, status: CorroborationStatus) -> String {
    match status {
        CorroborationStatus::Corroborated { supervisor_count } => format!(
            "{}  {supervisor_count} supervisor(s)",
            ui.badge("CORROBORATED", COLOR_GREEN)
        ),
        CorroborationStatus::ObservedFailure {
            supervisor,
            reason,
            since,
        } => format!(
            "{}  by {supervisor} since t={}: {reason}",
            ui.badge("OBSERVED FAILURE", COLOR_RED),
            since.get()
        ),
        CorroborationStatus::MissingEvidence => ui.badge("MISSING EVIDENCE", COLOR_YELLOW),
        CorroborationStatus::InsufficientVisibility => format!(
            "{}  {}",
            ui.badge("INSUFFICIENT VISIBILITY", COLOR_BLUE),
            ui.dim("(supervisor telemetry hidden)")
        ),
    }
}

fn format_progress(ui: &Ui, progress: ProgressAssessment) -> String {
    match progress {
        ProgressAssessment::Advancing {
            milestone,
            completed_units,
            advanced_at,
        } => format!(
            "{}  {milestone} ({completed_units} units, last_advance=t={})",
            ui.badge("ADVANCING", COLOR_CYAN),
            advanced_at.get()
        ),
        ProgressAssessment::AliveWithoutProgress {
            milestone,
            completed_units,
            stalled_for,
            ..
        } => format!(
            "{}  {milestone} (stuck at {completed_units} units for {stalled_for})",
            ui.badge("ALIVE WITHOUT PROGRESS", COLOR_RED)
        ),
        ProgressAssessment::Unreported => ui.dim("progress unreported"),
    }
}

#[cfg(test)]
mod tests {
    use ruthere::{
        Activity, Availability, ExpiryPolicy, PresenceAddress, PresenceBeacon, PresenceEntryKey,
        PresenceServer, PublishOutcome, Timestamp, Visibility,
    };

    use crate::policy::{FleetProjectionPolicy, FleetViewer};
    use crate::schema::{
        AssignmentId, Delegation, FleetAudience, FleetFacet, FleetFacetKind, FleetOrigin,
        FleetResource, FleetSchema, FleetSubject, GateState, Handoff, HumanId, Participant,
        ProgressState, QueueId, SupervisorVerdict, TaskId, TaskLifecycle, TaskVerdict, WorkerId,
        supervisor_verdict,
    };
    use crate::views::{
        AssigneeStatus, CorroborationStatus, HistoricalHandoff, PendingGate, ProgressAssessment,
        approval_queue, orphan_and_handoff_report, task_health_report,
    };

    #[test]
    fn scoped_corroboration_does_not_mask_uncorroborated_sibling_task_or_process_health() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let alpha = WorkerId("alpha");
        let task_a = TaskId("t-a");
        let task_b = TaskId("t-b");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let _ = server.receive_all([
            // Process-level healthy supervisor entry (resource: None)
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(FleetSubject::Worker(alpha), billing, None),
                FleetOrigin::Supervisor("runtime"),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::TeamOps(billing)))
            .heartbeat_at(Timestamp::new(10))
            .set_extension(FleetFacet::ProcessVerdict(SupervisorVerdict::Healthy)),
            // Task A: self-report + task-scoped supervisor corroboration
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(alpha),
                    billing,
                    Some(FleetResource::Task(task_a)),
                ),
                FleetOrigin::WorkerSelf(alpha),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .heartbeat_at(Timestamp::new(10))
            .set_activity(Activity::Acting)
            .set_extension(FleetFacet::Assignment(AssignmentId(1))),
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(alpha),
                    billing,
                    Some(FleetResource::Task(task_a)),
                ),
                FleetOrigin::Supervisor("runtime"),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::TeamOps(billing)))
            .heartbeat_at(Timestamp::new(10))
            .set_extension(FleetFacet::TaskVerdict(TaskVerdict {
                assignment: AssignmentId(1),
                verdict: SupervisorVerdict::Healthy,
            })),
            // Task B: self-report ONLY (no task-scoped supervisor entry)
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(alpha),
                    billing,
                    Some(FleetResource::Task(task_b)),
                ),
                FleetOrigin::WorkerSelf(alpha),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .heartbeat_at(Timestamp::new(10))
            .set_activity(Activity::Acting)
            .set_extension(FleetFacet::Assignment(AssignmentId(2))),
        ]);

        let report = task_health_report(server.store(), &[billing], &ops, Timestamp::new(20), 50);
        assert_eq!(report.len(), 2, "both tasks should be evaluated");

        let entry_a = report
            .iter()
            .find(|e| e.task == task_a)
            .expect("task A should be present");
        let entry_b = report
            .iter()
            .find(|e| e.task == task_b)
            .expect("task B should be present");

        assert_eq!(
            entry_a.corroboration,
            CorroborationStatus::Corroborated {
                supervisor_count: 1
            },
            "task A should be corroborated"
        );
        assert_eq!(
            entry_b.corroboration,
            CorroborationStatus::MissingEvidence,
            "corroboration of task A and worker process must not mask missing corroboration on task B"
        );
        assert!(
            entry_b.worker_process_corroborated,
            "process-level corroboration is reported separately"
        );
    }

    #[test]
    fn observer_relative_corroboration_distinguishes_missing_evidence_from_insufficient_visibility()
    {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let risk = QueueId("queue:risk");
        let alpha = WorkerId("alpha");
        let task_1 = TaskId("t-1");

        let _ = server.receive_all([
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(alpha),
                    billing,
                    Some(FleetResource::Task(task_1)),
                ),
                FleetOrigin::WorkerSelf(alpha),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .heartbeat_at(Timestamp::new(10))
            .set_activity(Activity::Acting)
            .set_extension(FleetFacet::Assignment(AssignmentId(1))),
            // Supervisor is ALIVE, but visible only to billing TeamOps.
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(alpha),
                    billing,
                    Some(FleetResource::Task(task_1)),
                ),
                FleetOrigin::Supervisor("runtime"),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::TeamOps(billing)))
            .heartbeat_at(Timestamp::new(10))
            .set_extension(FleetFacet::TaskVerdict(TaskVerdict {
                assignment: AssignmentId(1),
                verdict: SupervisorVerdict::Healthy,
            })),
        ]);

        let billing_ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };
        let risk_ops = FleetViewer::TeamOperator { home_queue: risk };
        let partner = FleetViewer::PartnerObserver;

        let billing_report = task_health_report(
            server.store(),
            &[billing],
            &billing_ops,
            Timestamp::new(15),
            50,
        );
        let risk_report = task_health_report(
            server.store(),
            &[billing],
            &risk_ops,
            Timestamp::new(15),
            50,
        );
        let partner_report =
            task_health_report(server.store(), &[billing], &partner, Timestamp::new(15), 50);

        assert_eq!(
            billing_report[0].corroboration,
            CorroborationStatus::Corroborated {
                supervisor_count: 1
            },
            "billing operator sees live supervisor corroboration"
        );
        assert_eq!(
            risk_report[0].corroboration,
            CorroborationStatus::InsufficientVisibility,
            "other team operator must see InsufficientVisibility rather than MissingEvidence"
        );
        assert_eq!(
            partner_report[0].corroboration,
            CorroborationStatus::InsufficientVisibility,
            "partner observer must see InsufficientVisibility rather than MissingEvidence"
        );
    }

    #[test]
    fn concurrent_supervisors_surface_observed_failure_over_healthy_peer() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let alpha = WorkerId("alpha");
        let task_1 = TaskId("t-1");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let _ = server.receive_all([
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(alpha),
                    billing,
                    Some(FleetResource::Task(task_1)),
                ),
                FleetOrigin::WorkerSelf(alpha),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .heartbeat_at(Timestamp::new(10))
            .set_activity(Activity::Acting)
            .set_extension(FleetFacet::Assignment(AssignmentId(1))),
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(alpha),
                    billing,
                    Some(FleetResource::Task(task_1)),
                ),
                FleetOrigin::Supervisor("runtime-watchdog"),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::TeamOps(billing)))
            .heartbeat_at(Timestamp::new(10))
            .set_availability(Availability::Available)
            .set_extension(FleetFacet::TaskVerdict(TaskVerdict {
                assignment: AssignmentId(1),
                verdict: SupervisorVerdict::Healthy,
            })),
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(alpha),
                    billing,
                    Some(FleetResource::Task(task_1)),
                ),
                FleetOrigin::Supervisor("compliance-gate"),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::TeamOps(billing)))
            .heartbeat_at(Timestamp::new(12))
            .set_extension(FleetFacet::TaskVerdict(TaskVerdict {
                assignment: AssignmentId(1),
                verdict: SupervisorVerdict::Failed {
                    reason: "policy violation",
                    since: Timestamp::new(12),
                },
            })),
        ]);

        let report = task_health_report(server.store(), &[billing], &ops, Timestamp::new(20), 50);
        assert_eq!(
            report[0].corroboration,
            CorroborationStatus::ObservedFailure {
                supervisor: "compliance-gate",
                reason: "policy violation",
                since: Timestamp::new(12),
            },
            "observed failure from one supervisor must override healthy verdict from another"
        );

        let summary = server
            .store()
            .subject_summary_in_context_visible_with_policy(
                &FleetSubject::Worker(alpha),
                &billing,
                &ops,
                &FleetProjectionPolicy,
            )
            .expect("worker summary should exist");
        let dominant = summary
            .dominant_snapshot()
            .expect("dominant snapshot should be present");
        assert_eq!(
            dominant.origin,
            FleetOrigin::Supervisor("compliance-gate"),
            "failing supervisor should dominate projection"
        );
        assert_eq!(
            supervisor_verdict(dominant),
            Some(SupervisorVerdict::Failed {
                reason: "policy violation",
                since: Timestamp::new(12),
            }),
            "dominant snapshot should carry the observed failure"
        );
    }

    #[test]
    fn projection_ignores_supervisor_verdict_asserted_by_worker_self() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let alpha = WorkerId("alpha");
        let task_1 = TaskId("t-spoof");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let _ = server.receive_all([
            // WorkerSelf attempts to assert SupervisorVerdict::Failed alongside Idle.
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(alpha),
                    billing,
                    Some(FleetResource::Task(task_1)),
                ),
                FleetOrigin::WorkerSelf(alpha),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .heartbeat_at(Timestamp::new(10))
            .set_activity(Activity::Idle)
            .set_extension(FleetFacet::TaskVerdict(TaskVerdict {
                assignment: AssignmentId(1),
                verdict: SupervisorVerdict::Failed {
                    reason: "spoofed failure",
                    since: Timestamp::new(10),
                },
            })),
            // Independent supervisor reports Healthy + Acting/Available.
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(alpha),
                    billing,
                    Some(FleetResource::Task(task_1)),
                ),
                FleetOrigin::Supervisor("runtime"),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::TeamOps(billing)))
            .heartbeat_at(Timestamp::new(11))
            .set_availability(Availability::Available)
            .set_activity(Activity::Observing)
            .set_extension(FleetFacet::TaskVerdict(TaskVerdict {
                assignment: AssignmentId(1),
                verdict: SupervisorVerdict::Healthy,
            })),
        ]);

        let summary = server
            .store()
            .subject_summary_in_context_visible_with_policy(
                &FleetSubject::Worker(alpha),
                &billing,
                &ops,
                &FleetProjectionPolicy,
            )
            .expect("worker summary should exist");
        let dominant = summary
            .dominant_snapshot()
            .expect("dominant snapshot should exist");

        assert_eq!(
            dominant.origin,
            FleetOrigin::Supervisor("runtime"),
            "WorkerSelf carrying SupervisorVerdict::Failed must not receive supervisor rank"
        );
        assert_eq!(
            supervisor_verdict(dominant),
            Some(SupervisorVerdict::Healthy),
            "healthy supervisor should dominate spoofed WorkerSelf verdict"
        );
    }

    #[test]
    fn liveness_heartbeats_do_not_mask_alive_without_progress() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let beta = WorkerId("beta");
        let task_1 = TaskId("t-stuck");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let worker_beacon = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(
                FleetSubject::Worker(beta),
                billing,
                Some(FleetResource::Task(task_1)),
            ),
            FleetOrigin::WorkerSelf(beta),
        )
        .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
        .with_expiry_policy(ExpiryPolicy::After(50));

        let sup_beacon = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(
                FleetSubject::Worker(beta),
                billing,
                Some(FleetResource::Task(task_1)),
            ),
            FleetOrigin::Supervisor("runtime"),
        )
        .with_visibility(Visibility::Restricted(FleetAudience::TeamOps(billing)))
        .with_expiry_policy(ExpiryPolicy::After(50));

        let _ = server.receive_all([
            worker_beacon
                .heartbeat_at(Timestamp::new(10))
                .set_activity(Activity::Acting)
                .set_extension(FleetFacet::Assignment(AssignmentId(1)))
                .set_extension(FleetFacet::Progress(ProgressState {
                    assignment: AssignmentId(1),
                    milestone: "waiting-on-bank-api",
                    completed_units: 7,
                    advanced_at: Timestamp::new(10),
                })),
            sup_beacon
                .heartbeat_at(Timestamp::new(10))
                .set_extension(FleetFacet::TaskVerdict(TaskVerdict {
                    assignment: AssignmentId(1),
                    verdict: SupervisorVerdict::Healthy,
                })),
        ]);

        // Both worker and supervisor keep heartbeating (Refreshed) through t=80.
        assert_eq!(
            server.receive(worker_beacon.heartbeat_at(Timestamp::new(50))),
            PublishOutcome::Refreshed,
            "worker heartbeat at t=50 should coalesce"
        );
        assert_eq!(
            server.receive(worker_beacon.heartbeat_at(Timestamp::new(80))),
            PublishOutcome::Refreshed,
            "worker heartbeat at t=80 should coalesce"
        );
        assert_eq!(
            server.receive(sup_beacon.heartbeat_at(Timestamp::new(80))),
            PublishOutcome::Refreshed,
            "supervisor heartbeat at t=80 should coalesce"
        );

        let report = task_health_report(server.store(), &[billing], &ops, Timestamp::new(85), 60);
        assert_eq!(
            report[0].corroboration,
            CorroborationStatus::Corroborated {
                supervisor_count: 1
            },
            "worker is still live and corroborated"
        );
        assert_eq!(
            report[0].progress,
            ProgressAssessment::AliveWithoutProgress {
                milestone: "waiting-on-bank-api",
                completed_units: 7,
                advanced_at: Timestamp::new(10),
                stalled_for: 75,
            },
            "healthy liveness heartbeats must not mask frozen semantic progress"
        );
    }

    #[test]
    fn multi_task_worker_preserves_distinct_delegators_per_task() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let alice = Participant::Human(HumanId("alice"));
        let bob = Participant::Human(HumanId("bob"));
        let alpha = WorkerId("alpha");
        let task_a = TaskId("t-a");
        let task_b = TaskId("t-b");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let _ = server.receive_all([
            // Task A delegated by Alice, Task B delegated by Bob — same worker, same queue.
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(FleetSubject::Task(task_a), billing, None),
                FleetOrigin::Dispatcher("dispatch"),
            )
            .update_at(Timestamp::new(10))
            .set_extension(FleetFacet::Delegation(Delegation {
                by: alice,
                delegated_at: Timestamp::new(10),
            })),
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(FleetSubject::Task(task_b), billing, None),
                FleetOrigin::Dispatcher("dispatch"),
            )
            .update_at(Timestamp::new(11))
            .set_extension(FleetFacet::Delegation(Delegation {
                by: bob,
                delegated_at: Timestamp::new(11),
            })),
            // Worker alpha opens approval gates on both tasks without repeating Delegation.
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(alpha),
                    billing,
                    Some(FleetResource::Task(task_a)),
                ),
                FleetOrigin::WorkerSelf(alpha),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::Approvers(billing)))
            .heartbeat_at(Timestamp::new(15))
            .set_extension(FleetFacet::Gate(GateState::NeedsApproval {
                gate: "gate-a",
                reason: "approve a",
                since: Timestamp::new(15),
            })),
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(alpha),
                    billing,
                    Some(FleetResource::Task(task_b)),
                ),
                FleetOrigin::WorkerSelf(alpha),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::Approvers(billing)))
            .heartbeat_at(Timestamp::new(16))
            .set_extension(FleetFacet::Gate(GateState::NeedsApproval {
                gate: "gate-b",
                reason: "approve b",
                since: Timestamp::new(16),
            })),
        ]);

        let queue = approval_queue(server.store(), &[billing], &ops, alice, Timestamp::new(20));
        assert_eq!(queue.len(), 2, "both approval gates should appear");
        assert_eq!(queue[0].task, task_a, "task A should be first");
        assert_eq!(
            queue[0].delegation.map(|d| d.by),
            Some(alice),
            "task A must attribute delegation to Alice"
        );
        assert_eq!(queue[1].task, task_b, "task B should be second");
        assert_eq!(
            queue[1].delegation.map(|d| d.by),
            Some(bob),
            "task B must attribute delegation to Bob, never Alice"
        );
    }

    #[test]
    fn completed_task_suppresses_gates_from_independent_origins() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let alice = Participant::Human(HumanId("alice"));
        let alpha = WorkerId("alpha");
        let task_1 = TaskId("t-done");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let task_beacon = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
            FleetOrigin::Dispatcher("billing-dispatch"),
        )
        .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam));

        let _ = server.receive_all([
            task_beacon
                .update_at(Timestamp::new(10))
                .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                    assignment: AssignmentId(1),
                    assignee: alpha,
                    assigned_at: Timestamp::new(10),
                })),
            // Gate from an independent approval-service origin on FleetSubject::Task.
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
                FleetOrigin::Dispatcher("approval-service"),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::Approvers(billing)))
            .update_at(Timestamp::new(12))
            .set_extension(FleetFacet::Gate(GateState::NeedsApproval {
                gate: "ledger-post",
                reason: "approve total",
                since: Timestamp::new(12),
            })),
            // Worker-side BlockedOn gate on the same task.
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(alpha),
                    billing,
                    Some(FleetResource::Task(task_1)),
                ),
                FleetOrigin::WorkerSelf(alpha),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .heartbeat_at(Timestamp::new(13))
            .set_extension(FleetFacet::Gate(GateState::BlockedOn {
                target: alice,
                reason: "confirm",
                since: Timestamp::new(13),
            })),
        ]);

        assert_eq!(
            approval_queue(server.store(), &[billing], &ops, alice, Timestamp::new(15)).len(),
            2,
            "both gates should be surfaced while task is active"
        );

        // Transition task to Completed without retracting either independent gate.
        let _ = server.receive(task_beacon.update_at(Timestamp::new(20)).set_extension(
            FleetFacet::TaskLifecycle(TaskLifecycle::Completed {
                completed_at: Timestamp::new(20),
            }),
        ));

        assert!(
            approval_queue(server.store(), &[billing], &ops, alice, Timestamp::new(25)).is_empty(),
            "completed task must suppress gates from all origins"
        );
    }

    #[test]
    fn handoff_preserves_task_identity_and_approval_gate_across_reassignment() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let alice = Participant::Human(HumanId("alice"));
        let alpha = WorkerId("alpha");
        let delta = WorkerId("delta");
        let task_1 = TaskId("t-handoff");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let task_beacon = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
            FleetOrigin::Dispatcher("dispatch"),
        )
        .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam));

        let gate_origin = FleetOrigin::Dispatcher("approval-service");
        let gate_beacon = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
            gate_origin,
        )
        .with_visibility(Visibility::Restricted(FleetAudience::Approvers(billing)));

        let alpha_beacon = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(
                FleetSubject::Worker(alpha),
                billing,
                Some(FleetResource::Task(task_1)),
            ),
            FleetOrigin::WorkerSelf(alpha),
        )
        .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam));

        let _ = server.receive_all([
            task_beacon
                .update_at(Timestamp::new(10))
                .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                    assignment: AssignmentId(1),
                    assignee: alpha,
                    assigned_at: Timestamp::new(10),
                }))
                .set_extension(FleetFacet::Delegation(Delegation {
                    by: alice,
                    delegated_at: Timestamp::new(10),
                })),
            gate_beacon
                .update_at(Timestamp::new(15))
                .set_extension(FleetFacet::Gate(GateState::NeedsApproval {
                    gate: "wire",
                    reason: "approve wire",
                    since: Timestamp::new(15),
                })),
            alpha_beacon
                .heartbeat_at(Timestamp::new(10))
                .set_activity(Activity::Acting)
                .set_extension(FleetFacet::Assignment(AssignmentId(1))),
        ]);

        // Hand off task_1 from alpha to delta; alpha retracts its worker entry.
        let alpha_key =
            PresenceEntryKey::new(alpha_beacon.address().clone(), *alpha_beacon.origin());
        assert!(
            server.retract(&alpha_key).is_some(),
            "alpha should retract cleanly"
        );
        let _ = server.receive_all([
            task_beacon
                .update_at(Timestamp::new(30))
                .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                    assignment: AssignmentId(2),
                    assignee: delta,
                    assigned_at: Timestamp::new(30),
                }))
                .set_extension(FleetFacet::Handoff(Handoff {
                    assignment: AssignmentId(2),
                    from: alpha,
                    to: delta,
                    handed_off_at: Timestamp::new(30),
                    reason: "worker draining",
                })),
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(delta),
                    billing,
                    Some(FleetResource::Task(task_1)),
                ),
                FleetOrigin::WorkerSelf(delta),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .heartbeat_at(Timestamp::new(30))
            .set_activity(Activity::Acting)
            .set_extension(FleetFacet::Assignment(AssignmentId(2))),
        ]);

        let report =
            orphan_and_handoff_report(server.store(), &[billing], &ops, Timestamp::new(35));
        assert!(
            report.orphaned.is_empty(),
            "handed-off task with active receiver must not be flagged as orphaned"
        );
        assert_eq!(report.handoffs.len(), 1, "one handoff should be reported");
        assert_eq!(
            report.handoffs[0].receiver_status,
            AssigneeStatus::Active,
            "receiving worker delta should be active"
        );
        assert_eq!(
            report.handoffs[0].pending_gates,
            vec![PendingGate {
                origin: gate_origin,
                gate: GateState::NeedsApproval {
                    gate: "wire",
                    reason: "approve wire",
                    since: Timestamp::new(15),
                },
            }],
            "original approval gate and semantic since=15 must survive handoff"
        );

        let queue = approval_queue(server.store(), &[billing], &ops, alice, Timestamp::new(35));
        assert_eq!(queue.len(), 1, "approval gate remains in queue");
        assert_eq!(
            queue[0].since,
            Timestamp::new(15),
            "gate age must remain anchored to original request timestamp"
        );
        assert_eq!(
            queue[0].delegation,
            Some(Delegation {
                by: alice,
                delegated_at: Timestamp::new(10),
            }),
            "delegation provenance must survive handoff"
        );
    }

    #[test]
    fn orphan_and_handoff_report_distinguishes_orphaned_from_insufficient_visibility() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let alpha = WorkerId("alpha");
        let delta = WorkerId("delta");
        let task_1 = TaskId("t-team-internal");

        let _ = server.receive_all([
            // CrossTeam task handed off to delta.
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
                FleetOrigin::Dispatcher("dispatch"),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .update_at(Timestamp::new(20))
            .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                assignment: AssignmentId(2),
                assignee: delta,
                assigned_at: Timestamp::new(20),
            }))
            .set_extension(FleetFacet::Handoff(Handoff {
                assignment: AssignmentId(2),
                from: alpha,
                to: delta,
                handed_off_at: Timestamp::new(20),
                reason: "reassigned",
            })),
            // Live worker execution published under TeamOps (invisible to PartnerObserver).
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(delta),
                    billing,
                    Some(FleetResource::Task(task_1)),
                ),
                FleetOrigin::WorkerSelf(delta),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::TeamOps(billing)))
            .heartbeat_at(Timestamp::new(20))
            .set_activity(Activity::Acting)
            .set_extension(FleetFacet::Assignment(AssignmentId(2))),
        ]);

        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };
        let partner = FleetViewer::PartnerObserver;

        let ops_report =
            orphan_and_handoff_report(server.store(), &[billing], &ops, Timestamp::new(25));
        assert!(
            ops_report.orphaned.is_empty(),
            "team operator sees live worker execution"
        );
        assert!(
            ops_report.unverifiable.is_empty(),
            "team operator has complete execution visibility"
        );
        assert_eq!(
            ops_report.handoffs[0].receiver_status,
            AssigneeStatus::Active,
            "team operator confirms receiver is active"
        );

        let partner_report =
            orphan_and_handoff_report(server.store(), &[billing], &partner, Timestamp::new(25));
        assert!(
            partner_report.orphaned.is_empty(),
            "partner observer must not falsely flag a TeamOps-only worker as orphaned"
        );
        assert_eq!(
            partner_report.unverifiable.len(),
            1,
            "partner observer should report the task as unverifiable"
        );
        assert_eq!(
            partner_report.unverifiable[0].task, task_1,
            "unverifiable entry should point to task_1"
        );
        assert_eq!(
            partner_report.handoffs[0].receiver_status,
            AssigneeStatus::InsufficientVisibility,
            "partner observer must report InsufficientVisibility rather than Orphaned"
        );
    }

    #[test]
    fn idle_or_offline_worker_does_not_count_as_active_handoff_receiver() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let alpha = WorkerId("alpha");
        let delta = WorkerId("delta");
        let task_1 = TaskId("t-offline-receiver");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let _ = server.receive_all([
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
                FleetOrigin::Dispatcher("dispatch"),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .update_at(Timestamp::new(20))
            .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                assignment: AssignmentId(2),
                assignee: delta,
                assigned_at: Timestamp::new(20),
            }))
            .set_extension(FleetFacet::Handoff(Handoff {
                assignment: AssignmentId(2),
                from: alpha,
                to: delta,
                handed_off_at: Timestamp::new(20),
                reason: "handoff",
            })),
            // Unexpired receiver entry explicitly Idle and Offline.
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(delta),
                    billing,
                    Some(FleetResource::Task(task_1)),
                ),
                FleetOrigin::WorkerSelf(delta),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .with_expiry_policy(ExpiryPolicy::After(100))
            .heartbeat_at(Timestamp::new(20))
            .set_availability(Availability::Offline)
            .set_activity(Activity::Idle)
            .set_extension(FleetFacet::Assignment(AssignmentId(2))),
        ]);

        let health = task_health_report(server.store(), &[billing], &ops, Timestamp::new(25), 50);
        assert!(
            health.is_empty(),
            "idle/offline worker must not produce an active execution claim"
        );

        let report =
            orphan_and_handoff_report(server.store(), &[billing], &ops, Timestamp::new(25));
        assert_eq!(
            report.orphaned.len(),
            1,
            "idle/offline receiver leaves task orphaned"
        );
        assert_eq!(
            report.handoffs[0].receiver_status,
            AssigneeStatus::Orphaned,
            "idle/offline receiver must not count as Active"
        );
    }

    #[test]
    fn concurrent_approval_gates_are_all_preserved_deterministically() {
        let billing = QueueId("queue:billing");
        let alice = Participant::Human(HumanId("alice"));
        let gamma = WorkerId("gamma");
        let task_1 = TaskId("t-dual-gate");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let finance_origin = FleetOrigin::Dispatcher("finance-approvals");
        let compliance_origin = FleetOrigin::Dispatcher("compliance-approvals");
        let finance_gate = GateState::NeedsApproval {
            gate: "finance",
            reason: "budget signoff",
            since: Timestamp::new(15),
        };
        let compliance_gate = GateState::NeedsApproval {
            gate: "compliance",
            reason: "kyc signoff",
            since: Timestamp::new(12),
        };

        let run_order = |finance_first: bool| {
            let mut server = PresenceServer::<FleetSchema>::new();
            let _ = server.receive(
                PresenceBeacon::<FleetSchema>::new(
                    PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
                    FleetOrigin::Dispatcher("dispatch"),
                )
                .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
                .update_at(Timestamp::new(10))
                .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                    assignment: AssignmentId(1),
                    assignee: gamma,
                    assigned_at: Timestamp::new(10),
                })),
            );
            let fin_update = PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
                finance_origin,
            )
            .with_visibility(Visibility::Restricted(FleetAudience::Approvers(billing)))
            .update_at(Timestamp::new(15))
            .set_extension(FleetFacet::Gate(finance_gate));
            let comp_update = PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
                compliance_origin,
            )
            .with_visibility(Visibility::Restricted(FleetAudience::Approvers(billing)))
            .update_at(Timestamp::new(12))
            .set_extension(FleetFacet::Gate(compliance_gate));

            if finance_first {
                let _ = server.receive_all([fin_update, comp_update]);
            } else {
                let _ = server.receive_all([comp_update, fin_update]);
            }

            let queue = approval_queue(server.store(), &[billing], &ops, alice, Timestamp::new(20));
            let orphan =
                orphan_and_handoff_report(server.store(), &[billing], &ops, Timestamp::new(20));
            (queue, orphan)
        };

        let (queue_a, orphan_a) = run_order(true);
        let (queue_b, orphan_b) = run_order(false);

        assert_eq!(queue_a.len(), 2, "approval queue must contain both gates");
        assert_eq!(
            queue_a, queue_b,
            "approval queue order must be independent of publication order"
        );
        assert_eq!(
            orphan_a, orphan_b,
            "orphan report must preserve all concurrent gates in deterministic order"
        );
        assert_eq!(
            orphan_a.orphaned[0].pending_gates,
            vec![
                PendingGate {
                    origin: compliance_origin,
                    gate: compliance_gate,
                },
                PendingGate {
                    origin: finance_origin,
                    gate: finance_gate,
                },
            ],
            "older compliance gate (since=12) comes before finance gate (since=15)"
        );
    }

    #[test]
    fn orphan_radar_detects_crashed_worker_and_preserves_durable_approval_gate() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let gamma = WorkerId("gamma");
        let task_orphan = TaskId("t-orphan");
        let task_done = TaskId("t-done");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };
        let gate_origin = FleetOrigin::Dispatcher("approval-service");

        let _ = server.receive_all([
            // Active task whose worker lease expires at t=30.
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(FleetSubject::Task(task_orphan), billing, None),
                FleetOrigin::Dispatcher("dispatch"),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .update_at(Timestamp::new(10))
            .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                assignment: AssignmentId(1),
                assignee: gamma,
                assigned_at: Timestamp::new(10),
            })),
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(FleetSubject::Task(task_orphan), billing, None),
                gate_origin,
            )
            .with_visibility(Visibility::Restricted(FleetAudience::Approvers(billing)))
            .update_at(Timestamp::new(12))
            .set_extension(FleetFacet::Gate(GateState::NeedsApproval {
                gate: "audit",
                reason: "sign off",
                since: Timestamp::new(12),
            })),
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(gamma),
                    billing,
                    Some(FleetResource::Task(task_orphan)),
                ),
                FleetOrigin::WorkerSelf(gamma),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .with_expiry_policy(ExpiryPolicy::After(20))
            .heartbeat_at(Timestamp::new(10))
            .set_activity(Activity::Acting)
            .set_extension(FleetFacet::Assignment(AssignmentId(1))),
            // Completed task with no live worker must NOT be reported as orphaned.
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(FleetSubject::Task(task_done), billing, None),
                FleetOrigin::Dispatcher("dispatch"),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .update_at(Timestamp::new(15))
            .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Completed {
                completed_at: Timestamp::new(15),
            })),
        ]);

        // Deliberately query at t=40 BEFORE calling server.expire(40).
        let report =
            orphan_and_handoff_report(server.store(), &[billing], &ops, Timestamp::new(40));
        assert_eq!(
            report.orphaned.len(),
            1,
            "only active orphaned task should alert"
        );
        assert_eq!(
            report.orphaned[0].task, task_orphan,
            "expired worker should leave task_orphan flagged"
        );
        assert_eq!(
            report.orphaned[0].last_assignee, gamma,
            "last assignee should be preserved"
        );
        assert_eq!(
            report.orphaned[0].pending_gates,
            vec![PendingGate {
                origin: gate_origin,
                gate: GateState::NeedsApproval {
                    gate: "audit",
                    reason: "sign off",
                    since: Timestamp::new(12),
                },
            }],
            "durable approval gate survives worker disappearance"
        );
    }

    #[test]
    fn semantic_timestamps_survive_coalesced_heartbeats() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let alice = Participant::Human(HumanId("alice"));
        let t1 = TaskId("t-1");
        let t2 = TaskId("t-2");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let gate_1 = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(FleetSubject::Task(t1), billing, None),
            FleetOrigin::Dispatcher("approval-service"),
        )
        .with_visibility(Visibility::Restricted(FleetAudience::Approvers(billing)))
        .with_expiry_policy(ExpiryPolicy::After(100));

        let gate_2 = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(FleetSubject::Task(t2), billing, None),
            FleetOrigin::Dispatcher("approval-service"),
        )
        .with_visibility(Visibility::Restricted(FleetAudience::Approvers(billing)))
        .with_expiry_policy(ExpiryPolicy::After(100));

        let _ = server.receive_all([
            gate_1
                .heartbeat_at(Timestamp::new(10))
                .set_extension(FleetFacet::Gate(GateState::NeedsApproval {
                    gate: "g1",
                    reason: "first",
                    since: Timestamp::new(10),
                })),
            gate_2
                .heartbeat_at(Timestamp::new(20))
                .set_extension(FleetFacet::Gate(GateState::NeedsApproval {
                    gate: "g2",
                    reason: "second",
                    since: Timestamp::new(20),
                })),
        ]);

        // Refresh gate_1 with a newer heartbeat at t=50 -> must coalesce and keep t1 first.
        assert_eq!(
            server.receive(gate_1.heartbeat_at(Timestamp::new(50))),
            PublishOutcome::Refreshed,
            "gate refresh should coalesce"
        );

        let order: Vec<TaskId> =
            approval_queue(server.store(), &[billing], &ops, alice, Timestamp::new(55))
                .into_iter()
                .map(|item| item.task)
                .collect();
        assert_eq!(
            order,
            vec![t1, t2],
            "heartbeats must not disturb semantic approval ordering"
        );
    }

    #[test]
    fn stale_execution_lease_cannot_confirm_reassignment_to_same_worker() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let alpha = WorkerId("alpha");
        let delta = WorkerId("delta");
        let task_1 = TaskId("t-bounce");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let task_beacon = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
            FleetOrigin::Dispatcher("dispatch"),
        )
        .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam));

        let delta_beacon = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(
                FleetSubject::Worker(delta),
                billing,
                Some(FleetResource::Task(task_1)),
            ),
            FleetOrigin::WorkerSelf(delta),
        )
        .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
        .with_expiry_policy(ExpiryPolicy::After(200));

        // t=20: Task assigned to Delta (#1).
        let _ = server.receive(task_beacon.update_at(Timestamp::new(20)).set_extension(
            FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                assignment: AssignmentId(1),
                assignee: delta,
                assigned_at: Timestamp::new(20),
            }),
        ));
        // t=21: Delta accepts #1 with a long lease.
        let _ = server.receive(
            delta_beacon
                .heartbeat_at(Timestamp::new(21))
                .set_activity(Activity::Acting)
                .set_extension(FleetFacet::Assignment(AssignmentId(1))),
        );
        // t=25: Reassigned to Alpha (#2).
        let _ = server.receive(task_beacon.update_at(Timestamp::new(25)).set_extension(
            FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                assignment: AssignmentId(2),
                assignee: alpha,
                assigned_at: Timestamp::new(25),
            }),
        ));
        // t=30: Handed back to Delta under a NEW assignment (#3).
        let _ = server.receive(
            task_beacon
                .update_at(Timestamp::new(30))
                .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                    assignment: AssignmentId(3),
                    assignee: delta,
                    assigned_at: Timestamp::new(30),
                }))
                .set_extension(FleetFacet::Handoff(Handoff {
                    assignment: AssignmentId(3),
                    from: alpha,
                    to: delta,
                    handed_off_at: Timestamp::new(30),
                    reason: "returned to delta",
                })),
        );
        // Even if Delta sends a heartbeat at t=35 on its OLD #1 lease, it still has not accepted #3.
        assert_eq!(
            server.receive(delta_beacon.heartbeat_at(Timestamp::new(35))),
            PublishOutcome::Refreshed,
            "old lease heartbeat refreshes without accepting #3"
        );

        let before_ack =
            orphan_and_handoff_report(server.store(), &[billing], &ops, Timestamp::new(40));
        assert_eq!(
            before_ack.orphaned.len(),
            1,
            "stale #1 lease must not confirm reassignment #3"
        );
        assert_eq!(
            before_ack.orphaned[0].assignment,
            AssignmentId(3),
            "orphaned report should identify unaccepted assignment #3"
        );
        assert_eq!(
            before_ack.handoffs[0].receiver_status,
            AssigneeStatus::Orphaned,
            "handoff #3 receiver must not appear Active before accepting #3"
        );

        // Once Delta explicitly acknowledges AssignmentId(3) at t=41, the assignment becomes Active.
        let _ = server.receive(
            delta_beacon
                .heartbeat_at(Timestamp::new(41))
                .set_activity(Activity::Acting)
                .set_extension(FleetFacet::Assignment(AssignmentId(3))),
        );
        let after_ack =
            orphan_and_handoff_report(server.store(), &[billing], &ops, Timestamp::new(45));
        assert!(
            after_ack.orphaned.is_empty(),
            "accepted assignment #3 should clear orphaned alert"
        );
        assert_eq!(
            after_ack.handoffs[0].receiver_status,
            AssigneeStatus::Active,
            "handoff #3 receiver becomes Active after explicit #3 acceptance"
        );
    }

    #[test]
    fn superseded_handoff_is_classified_as_historical_after_reassignment() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let alpha = WorkerId("alpha");
        let delta = WorkerId("delta");
        let task_1 = TaskId("t-superseded");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let task_beacon = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
            FleetOrigin::Dispatcher("dispatch"),
        )
        .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam));

        let prior_handoff = Handoff {
            assignment: AssignmentId(2),
            from: alpha,
            to: delta,
            handed_off_at: Timestamp::new(20),
            reason: "initial handoff to delta",
        };

        // t=20: Hand off to Delta (#2) with live Delta execution.
        let _ = server.receive_all([
            task_beacon
                .update_at(Timestamp::new(20))
                .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                    assignment: AssignmentId(2),
                    assignee: delta,
                    assigned_at: Timestamp::new(20),
                }))
                .set_extension(FleetFacet::Handoff(prior_handoff)),
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(delta),
                    billing,
                    Some(FleetResource::Task(task_1)),
                ),
                FleetOrigin::WorkerSelf(delta),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .heartbeat_at(Timestamp::new(20))
            .set_activity(Activity::Acting)
            .set_extension(FleetFacet::Assignment(AssignmentId(2))),
        ]);

        // t=30: Sparse update reassigns task to Alpha (#3) WITHOUT publishing a new Handoff facet.
        let _ = server.receive(task_beacon.update_at(Timestamp::new(30)).set_extension(
            FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                assignment: AssignmentId(3),
                assignee: alpha,
                assigned_at: Timestamp::new(30),
            }),
        ));

        let report =
            orphan_and_handoff_report(server.store(), &[billing], &ops, Timestamp::new(35));
        assert_eq!(
            report.orphaned.len(),
            1,
            "Alpha's unaccepted assignment #3 should be orphaned"
        );
        assert_eq!(
            report.orphaned[0].last_assignee, alpha,
            "current orphaned assignee is Alpha"
        );
        assert!(
            report.handoffs.is_empty(),
            "superseded handoff to Delta must NOT appear as a current active handoff"
        );
        assert_eq!(
            report.historical_handoffs,
            vec![HistoricalHandoff {
                queue: billing,
                task: task_1,
                handoff: prior_handoff,
            }],
            "superseded handoff should be explicitly classified as historical"
        );
    }

    #[test]
    fn worker_self_acting_cannot_spoof_supervisor_verdict_even_when_dominant() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let delta = WorkerId("delta");
        let task_1 = TaskId("t-acting-spoof");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let _ = server.receive_all([
            // WorkerSelf is Acting (wins built-in activity dominance over Observing)
            // and tries to attach SupervisorVerdict::Failed.
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(delta),
                    billing,
                    Some(FleetResource::Task(task_1)),
                ),
                FleetOrigin::WorkerSelf(delta),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .heartbeat_at(Timestamp::new(10))
            .set_activity(Activity::Acting)
            .set_extension(FleetFacet::Assignment(AssignmentId(1)))
            .set_extension(FleetFacet::TaskVerdict(TaskVerdict {
                assignment: AssignmentId(1),
                verdict: SupervisorVerdict::Failed {
                    reason: "self",
                    since: Timestamp::new(10),
                },
            })),
            // Real supervisor is Observing and Healthy.
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(delta),
                    billing,
                    Some(FleetResource::Task(task_1)),
                ),
                FleetOrigin::Supervisor("runtime"),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::TeamOps(billing)))
            .heartbeat_at(Timestamp::new(11))
            .set_activity(Activity::Observing)
            .set_extension(FleetFacet::TaskVerdict(TaskVerdict {
                assignment: AssignmentId(1),
                verdict: SupervisorVerdict::Healthy,
            })),
        ]);

        let summary = server
            .store()
            .subject_summary_in_context_visible_with_policy(
                &FleetSubject::Worker(delta),
                &billing,
                &ops,
                &FleetProjectionPolicy,
            )
            .expect("worker summary should exist");
        let dominant = summary
            .dominant_snapshot()
            .expect("dominant snapshot should exist");

        assert_eq!(
            dominant.origin,
            FleetOrigin::WorkerSelf(delta),
            "Acting worker legitimately wins built-in activity dominance over Observing supervisor"
        );
        assert_eq!(
            supervisor_verdict(dominant),
            None,
            "supervisor_verdict() must reject self-asserted verdicts on non-supervisor origins"
        );

        let health = task_health_report(server.store(), &[billing], &ops, Timestamp::new(15), 50);
        assert_eq!(
            health[0].corroboration,
            CorroborationStatus::Corroborated {
                supervisor_count: 1
            },
            "independent supervisor health remains Corroborated"
        );
    }

    #[test]
    fn competing_dispatchers_attribute_consistent_current_delegation_across_gates() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let alice = Participant::Human(HumanId("alice"));
        let bob = Participant::Human(HumanId("bob"));
        let task_1 = TaskId("t-delegation-handoff");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let _ = server.receive_all([
            // Earlier dispatcher A delegated to Alice at t=10 and opened gate-1.
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
                FleetOrigin::Dispatcher("dispatch-a"),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::Approvers(billing)))
            .update_at(Timestamp::new(10))
            .set_extension(FleetFacet::Delegation(Delegation {
                by: alice,
                delegated_at: Timestamp::new(10),
            }))
            .set_extension(FleetFacet::Gate(GateState::NeedsApproval {
                gate: "gate-1",
                reason: "first gate",
                since: Timestamp::new(10),
            })),
            // Newer dispatcher B reassigned delegation ownership to Bob at t=20 and opened gate-2.
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
                FleetOrigin::Dispatcher("dispatch-b"),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::Approvers(billing)))
            .update_at(Timestamp::new(20))
            .set_extension(FleetFacet::Delegation(Delegation {
                by: bob,
                delegated_at: Timestamp::new(20),
            }))
            .set_extension(FleetFacet::Gate(GateState::NeedsApproval {
                gate: "gate-2",
                reason: "second gate",
                since: Timestamp::new(20),
            })),
        ]);

        let queue = approval_queue(server.store(), &[billing], &ops, alice, Timestamp::new(25));
        assert_eq!(queue.len(), 2, "both gates should appear");
        for item in &queue {
            assert_eq!(
                item.delegation,
                Some(Delegation {
                    by: bob,
                    delegated_at: Timestamp::new(20),
                }),
                "all gates for task_1 must consistently attribute current delegation to Bob"
            );
        }
    }

    #[test]
    fn reassignment_does_not_inherit_stale_supervisor_or_progress_from_prior_assignment() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let alpha = WorkerId("alpha");
        let delta = WorkerId("delta");
        let task_1 = TaskId("t-reassign-health");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let task_beacon = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
            FleetOrigin::Dispatcher("dispatch"),
        )
        .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam));

        let delta_beacon = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(
                FleetSubject::Worker(delta),
                billing,
                Some(FleetResource::Task(task_1)),
            ),
            FleetOrigin::WorkerSelf(delta),
        )
        .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
        .with_expiry_policy(ExpiryPolicy::After(200));

        let sup_beacon = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(
                FleetSubject::Worker(delta),
                billing,
                Some(FleetResource::Task(task_1)),
            ),
            FleetOrigin::Supervisor("runtime"),
        )
        .with_visibility(Visibility::Restricted(FleetAudience::TeamOps(billing)))
        .with_expiry_policy(ExpiryPolicy::After(200));

        // t=20: Delta accepts assignment #1.
        let _ = server.receive_all([
            task_beacon
                .update_at(Timestamp::new(20))
                .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                    assignment: AssignmentId(1),
                    assignee: delta,
                    assigned_at: Timestamp::new(20),
                })),
            delta_beacon
                .heartbeat_at(Timestamp::new(20))
                .set_activity(Activity::Acting)
                .set_extension(FleetFacet::Assignment(AssignmentId(1))),
        ]);
        // t=22: Delta reports progress (87 units) on assignment #1.
        let _ = server.receive(delta_beacon.heartbeat_at(Timestamp::new(22)).set_extension(
            FleetFacet::Progress(ProgressState {
                assignment: AssignmentId(1),
                milestone: "old run",
                completed_units: 87,
                advanced_at: Timestamp::new(22),
            }),
        ));
        // t=23: Supervisor corroborates assignment #1 via an assignment-bound TaskVerdict.
        let _ = server.receive(sup_beacon.heartbeat_at(Timestamp::new(23)).set_extension(
            FleetFacet::TaskVerdict(TaskVerdict {
                assignment: AssignmentId(1),
                verdict: SupervisorVerdict::Healthy,
            }),
        ));
        // t=25: Reassigned to Alpha (#2).
        let _ = server.receive(task_beacon.update_at(Timestamp::new(25)).set_extension(
            FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                assignment: AssignmentId(2),
                assignee: alpha,
                assigned_at: Timestamp::new(25),
            }),
        ));
        // t=30: Reassigned back to Delta under assignment #3.
        let _ = server.receive(task_beacon.update_at(Timestamp::new(30)).set_extension(
            FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                assignment: AssignmentId(3),
                assignee: delta,
                assigned_at: Timestamp::new(30),
            }),
        ));
        // t=41: Delta sparsely acknowledges assignment #3 without clearing old progress.
        let _ = server.receive(
            delta_beacon
                .heartbeat_at(Timestamp::new(41))
                .set_extension(FleetFacet::Assignment(AssignmentId(3))),
        );

        // t=42: Assignment #3 has been acknowledged for 1 unit and has never been
        // corroborated by its supervisor; stale #1 supervision and progress must NOT leak.
        let health = task_health_report(server.store(), &[billing], &ops, Timestamp::new(42), 15);
        assert_eq!(health.len(), 1, "one active worker task claim");
        assert_eq!(
            health[0].assignment,
            Some(AssignmentId(3)),
            "health report should reflect assignment #3"
        );
        assert_eq!(
            health[0].corroboration,
            CorroborationStatus::MissingEvidence,
            "supervisor verdict from assignment #1 must not corroborate assignment #3"
        );
        assert_eq!(
            health[0].progress,
            ProgressAssessment::Unreported,
            "stale progress from assignment #1 must not trigger a false stall on assignment #3"
        );

        // t=43: A sparse supervisor update touching FleetFacet::Assignment(#3)
        // without publishing a new TaskVerdict for #3 must NOT resurrect #1's verdict.
        let _ = server.receive(
            sup_beacon
                .heartbeat_at(Timestamp::new(43))
                .set_extension(FleetFacet::Assignment(AssignmentId(3))),
        );
        let after_sparse_sup =
            task_health_report(server.store(), &[billing], &ops, Timestamp::new(43), 15);
        assert_eq!(
            after_sparse_sup[0].corroboration,
            CorroborationStatus::MissingEvidence,
            "sparse supervisor update must not retarget an older TaskVerdict onto assignment #3"
        );

        // t=44: Clearing the worker's assignment facet must NOT resurrect the
        // old 87-unit progress milestone from assignment #1 as AliveWithoutProgress.
        let _ = server.receive(
            delta_beacon
                .heartbeat_at(Timestamp::new(44))
                .clear_extension(FleetFacetKind::Assignment),
        );
        let after_clear =
            task_health_report(server.store(), &[billing], &ops, Timestamp::new(44), 15);
        assert_eq!(
            after_clear[0].assignment, None,
            "assignment facet was explicitly cleared"
        );
        assert_eq!(
            after_clear[0].progress,
            ProgressAssessment::Unreported,
            "clearing assignment identity must not match stale progress from an earlier assignment"
        );
        assert_eq!(
            after_clear[0].corroboration,
            CorroborationStatus::MissingEvidence,
            "unassigned task claim must not match an assignment-bound TaskVerdict"
        );
    }

    #[test]
    fn multiple_dispatcher_handoffs_retain_all_superseded_records_deterministically() {
        let mut server = PresenceServer::<FleetSchema>::new();
        let billing = QueueId("queue:billing");
        let alpha = WorkerId("alpha");
        let beta = WorkerId("beta");
        let delta = WorkerId("delta");
        let task_1 = TaskId("t-multi-handoff");
        let ops = FleetViewer::TeamOperator {
            home_queue: billing,
        };

        let handoff_1 = Handoff {
            assignment: AssignmentId(2),
            from: alpha,
            to: beta,
            handed_off_at: Timestamp::new(20),
            reason: "first handoff",
        };
        let handoff_2 = Handoff {
            assignment: AssignmentId(3),
            from: beta,
            to: delta,
            handed_off_at: Timestamp::new(30),
            reason: "second handoff",
        };

        let dispatch_a = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
            FleetOrigin::Dispatcher("dispatch-a"),
        )
        .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam));

        let dispatch_b = PresenceBeacon::<FleetSchema>::new(
            PresenceAddress::new(FleetSubject::Task(task_1), billing, None),
            FleetOrigin::Dispatcher("dispatch-b"),
        )
        .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam));

        let _ = server.receive_all([
            dispatch_a
                .update_at(Timestamp::new(20))
                .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                    assignment: AssignmentId(2),
                    assignee: beta,
                    assigned_at: Timestamp::new(20),
                }))
                .set_extension(FleetFacet::Handoff(handoff_1)),
            dispatch_b
                .update_at(Timestamp::new(30))
                .set_extension(FleetFacet::TaskLifecycle(TaskLifecycle::Active {
                    assignment: AssignmentId(3),
                    assignee: delta,
                    assigned_at: Timestamp::new(30),
                }))
                .set_extension(FleetFacet::Handoff(handoff_2)),
            PresenceBeacon::<FleetSchema>::new(
                PresenceAddress::new(
                    FleetSubject::Worker(delta),
                    billing,
                    Some(FleetResource::Task(task_1)),
                ),
                FleetOrigin::WorkerSelf(delta),
            )
            .with_visibility(Visibility::Restricted(FleetAudience::CrossTeam))
            .heartbeat_at(Timestamp::new(30))
            .set_activity(Activity::Acting)
            .set_extension(FleetFacet::Assignment(AssignmentId(3))),
        ]);

        let active_report =
            orphan_and_handoff_report(server.store(), &[billing], &ops, Timestamp::new(35));
        assert_eq!(
            active_report.handoffs.len(),
            1,
            "handoff #3 should be the current active handoff"
        );
        assert_eq!(
            active_report.handoffs[0].handoff, handoff_2,
            "winning handoff should match assignment #3"
        );
        assert_eq!(
            active_report.historical_handoffs,
            vec![HistoricalHandoff {
                queue: billing,
                task: task_1,
                handoff: handoff_1,
            }],
            "superseded handoff #2 from dispatch-a should be retained as historical"
        );

        // Once the task completes, both visible dispatcher handoffs appear in history.
        let _ = server.receive(dispatch_b.update_at(Timestamp::new(40)).set_extension(
            FleetFacet::TaskLifecycle(TaskLifecycle::Completed {
                completed_at: Timestamp::new(40),
            }),
        ));
        let completed_report =
            orphan_and_handoff_report(server.store(), &[billing], &ops, Timestamp::new(45));
        assert!(
            completed_report.handoffs.is_empty(),
            "completed task has no active handoffs"
        );
        assert_eq!(
            completed_report.historical_handoffs,
            vec![
                HistoricalHandoff {
                    queue: billing,
                    task: task_1,
                    handoff: handoff_1,
                },
                HistoricalHandoff {
                    queue: billing,
                    task: task_1,
                    handoff: handoff_2,
                },
            ],
            "completed task must retain both visible dispatcher handoffs in deterministic order"
        );
    }
}
