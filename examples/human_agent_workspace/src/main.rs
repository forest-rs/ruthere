// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Runnable example demonstrating mixed human + agent situational awareness
//! built on `ruthere` and `PresenceSchema`.
//!
//! Scenarios demonstrated:
//! 1. Multi-origin publishing (`AgentSelf` + `Supervisor` + `Workspace` +
//!    `HumanClient`) without overwriting one another.
//! 2. Conflict radar detecting a human and an agent concurrently editing the
//!    same file, alongside heartbeat coalescing (`PublishOutcome::Refreshed`).
//! 3. Visibility escalation (`Private` -> `Restricted(HumanReviewers)`)
//!    emitting `StoreChangeKind::Revealed` with full historical facets to a
//!    human reviewer while remaining invisible to other agents, feeding the
//!    cross-context attention queue.
//! 4. Expiry-driven multi-origin stall detection (expired supervisor lease and
//!    long supervisor-observed tool wait) plus `WorkspaceProjectionPolicy`
//!    letting supervisor warnings override optimistic self-reports.
//! 5. Explicit subagent teardown (`retract`) and `StoreStats` accounting.

mod policy;
mod schema;
mod ui;
mod views;

use ruthere::{
    Activity, Availability, ExpiryPolicy, PresenceAddress, PresenceBeacon, PresenceEntryKey,
    PresenceServer, PublishOutcome, StoreChangeKind, Timestamp, Visibility, WatchScope,
};

use policy::{Viewer, WorkspaceProjectionPolicy};
use schema::{
    AttentionState, Audience, ContextId, Origin, Resource, Subject, WorkspaceFacet,
    WorkspaceSchema, attention_state,
};
use ui::{
    COLOR_BLUE, COLOR_CYAN, COLOR_GREEN, COLOR_MAGENTA, COLOR_RED, COLOR_YELLOW, StyleFlags, Ui,
};
use views::{StallKind, attention_queue, conflict_radar, stall_radar};

fn main() {
    let ui = Ui::detect();
    let mut server = PresenceServer::<WorkspaceSchema>::new();

    let auth_repo = ContextId("repo:ruthere/auth");
    let payments_repo = ContextId("repo:ruthere/payments");
    let contexts = [auth_repo, payments_repo];

    let bruce = Subject::Human("bruce");
    let refactor_bot = Subject::Agent("refactor-bot");
    let test_bot = Subject::Agent("test-bot");
    let deploy_bot = Subject::Agent("deploy-bot");

    let human_viewer = Viewer::Human {
        origin: Some(Origin::HumanClient("ide/zed")),
    };
    let agent_viewer = Viewer::Agent {
        origin: Origin::AgentSelf("test-bot"),
    };

    let mut reviewer_cursor = server.watcher_cursor();
    let mut agent_cursor = server.watcher_cursor();
    let payments_scope = WatchScope::Context(payments_repo);

    // -------------------------------------------------------------------------
    // 1. Multi-origin publishing across humans and agents
    // -------------------------------------------------------------------------
    let bruce_editor = PresenceBeacon::<WorkspaceSchema>::new(
        PresenceAddress::new(bruce, auth_repo, Some(Resource::File("src/auth.rs"))),
        Origin::HumanClient("ide/zed"),
    )
    .with_visibility(Visibility::Restricted(Audience::Team))
    .with_expiry_policy(ExpiryPolicy::After(120));

    let refactor_self = PresenceBeacon::<WorkspaceSchema>::new(
        PresenceAddress::new(
            refactor_bot,
            auth_repo,
            Some(Resource::Worktree("wt/refactor-auth")),
        ),
        Origin::AgentSelf("refactor-bot"),
    )
    .with_visibility(Visibility::Restricted(Audience::Team))
    .with_expiry_policy(ExpiryPolicy::After(120));

    let refactor_workspace = PresenceBeacon::<WorkspaceSchema>::new(
        PresenceAddress::new(refactor_bot, auth_repo, Some(Resource::File("src/auth.rs"))),
        Origin::Workspace("git-watch"),
    )
    .with_visibility(Visibility::Restricted(Audience::Team))
    .with_expiry_policy(ExpiryPolicy::After(120));

    let refactor_supervisor = PresenceBeacon::<WorkspaceSchema>::new(
        PresenceAddress::new(
            refactor_bot,
            auth_repo,
            Some(Resource::Worktree("wt/refactor-auth")),
        ),
        Origin::Supervisor("orchestrator"),
    )
    .with_visibility(Visibility::Restricted(Audience::Team))
    .with_expiry_policy(ExpiryPolicy::After(120));

    let test_self = PresenceBeacon::<WorkspaceSchema>::new(
        PresenceAddress::new(
            test_bot,
            auth_repo,
            Some(Resource::Terminal("ci/cargo-test")),
        ),
        Origin::AgentSelf("test-bot"),
    )
    .with_visibility(Visibility::Restricted(Audience::Team))
    .with_expiry_policy(ExpiryPolicy::After(120));

    // Supervisor gives test-bot a tighter liveness lease (30 units) so a silent
    // runtime hang expires before the agent's own self-report does.
    let test_supervisor = PresenceBeacon::<WorkspaceSchema>::new(
        PresenceAddress::new(
            test_bot,
            auth_repo,
            Some(Resource::Terminal("ci/cargo-test")),
        ),
        Origin::Supervisor("orchestrator"),
    )
    .with_visibility(Visibility::Restricted(Audience::Team))
    .with_expiry_policy(ExpiryPolicy::After(30));

    let deploy_self = PresenceBeacon::<WorkspaceSchema>::new(
        PresenceAddress::new(
            deploy_bot,
            payments_repo,
            Some(Resource::Worktree("wt/release-v2")),
        ),
        Origin::AgentSelf("deploy-bot"),
    )
    .with_visibility(Visibility::Private)
    .with_expiry_policy(ExpiryPolicy::After(120));

    let deploy_supervisor = PresenceBeacon::<WorkspaceSchema>::new(
        PresenceAddress::new(
            deploy_bot,
            payments_repo,
            Some(Resource::Worktree("wt/release-v2")),
        ),
        Origin::Supervisor("orchestrator"),
    )
    .with_visibility(Visibility::Restricted(Audience::Team))
    .with_expiry_policy(ExpiryPolicy::After(120));

    let _ = server.receive_all([
        bruce_editor
            .heartbeat_at(Timestamp::new(100))
            .set_availability(Availability::Available)
            .set_activity(Activity::Editing),
        refactor_self
            .heartbeat_at(Timestamp::new(100))
            .set_availability(Availability::Busy)
            .set_activity(Activity::Acting)
            .set_extension(WorkspaceFacet::DelegatedBy(bruce))
            .set_extension(WorkspaceFacet::Attention(AttentionState::Working)),
        refactor_workspace
            .heartbeat_at(Timestamp::new(101))
            .set_activity(Activity::Editing),
        refactor_supervisor
            .heartbeat_at(Timestamp::new(101))
            .set_availability(Availability::Available),
        test_self
            .heartbeat_at(Timestamp::new(102))
            .set_activity(Activity::Acting)
            .set_extension(WorkspaceFacet::DelegatedBy(bruce))
            .set_extension(WorkspaceFacet::Attention(AttentionState::Working)),
        test_supervisor
            .heartbeat_at(Timestamp::new(102))
            .set_availability(Availability::Available),
        // deploy-bot starts private while drafting a release plan.
        deploy_self
            .heartbeat_at(Timestamp::new(103))
            .set_activity(Activity::Acting)
            .set_extension(WorkspaceFacet::DelegatedBy(bruce))
            .set_extension(WorkspaceFacet::Attention(AttentionState::Working)),
        deploy_supervisor
            .heartbeat_at(Timestamp::new(103))
            .set_availability(Availability::Available),
    ]);

    // Advance cursors past initial startup.
    let _ = server
        .poll_visible_scoped(&mut reviewer_cursor, &payments_scope, &human_viewer)
        .expect("initial reviewer poll should succeed");
    let _ = server
        .poll_visible_scoped(&mut agent_cursor, &payments_scope, &agent_viewer)
        .expect("initial agent poll should succeed");

    ui.banner("🤖", "Human + Agent Workspace Awareness");
    ui.kv("contexts", &format!("{auth_repo}, {payments_repo}"));
    ui.kv("initial active entries", &server.len().to_string());
    ui.kv("sequence", &format!("#{}", server.last_sequence()));

    // -------------------------------------------------------------------------
    // 2. Conflict Radar & Heartbeat Coalescing
    // -------------------------------------------------------------------------
    let seq_before_heartbeats = server.last_sequence();
    let heartbeat_outcomes = server.receive_all([
        bruce_editor.heartbeat_at(Timestamp::new(110)),
        refactor_self.heartbeat_at(Timestamp::new(110)),
        refactor_workspace.heartbeat_at(Timestamp::new(110)),
        refactor_supervisor.heartbeat_at(Timestamp::new(110)),
    ]);
    let refreshed_count = heartbeat_outcomes
        .iter()
        .filter(|outcome| matches!(outcome, PublishOutcome::Refreshed))
        .count();
    ui.section("💓", "Heartbeat Coalescing");
    ui.kv(
        "liveness heartbeats",
        &format!(
            "{}  {refreshed_count}/{} coalesced",
            ui.badge("REFRESHED", COLOR_GREEN),
            heartbeat_outcomes.len()
        ),
    );
    ui.kv(
        "retained sequence",
        &format!(
            "#{seq_before_heartbeats} -> #{} {}",
            server.last_sequence(),
            ui.dim("(unchanged)")
        ),
    );

    let conflicts = conflict_radar(server.store(), &auth_repo, &human_viewer);
    ui.section("⚠️", &format!("Conflict Radar ({auth_repo})"));
    for conflict in &conflicts {
        ui.item(&format!(
            "{}  {}",
            ui.badge("CONFLICT", COLOR_RED),
            conflict.resource
        ));
        for (subject, origins) in &conflict.editors {
            let origin_list = origins
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            ui.detail(
                &subject.to_string(),
                &format!(
                    "via {}",
                    ui.paint(&origin_list, COLOR_BLUE, StyleFlags::BOLD)
                ),
            );
        }
    }

    // -------------------------------------------------------------------------
    // 3. Visibility Escalation (Private -> HumanReviewers) & Attention Queue
    // -------------------------------------------------------------------------
    let deploy_self = deploy_self.with_visibility(Visibility::Restricted(Audience::HumanReviewers));
    let _ = server.receive(deploy_self.heartbeat_at(Timestamp::new(115)).set_extension(
        WorkspaceFacet::Attention(AttentionState::NeedsApproval {
            reason: "approve production migration",
            since: Timestamp::new(115),
        }),
    ));
    let _ = server.receive(
        refactor_self
            .heartbeat_at(Timestamp::new(116))
            .set_extension(WorkspaceFacet::Attention(AttentionState::BlockedOn {
                target: bruce,
                reason: "confirm auth token expiry policy",
                since: Timestamp::new(116),
            })),
    );

    let reviewer_events = server
        .poll_visible_scoped(&mut reviewer_cursor, &payments_scope, &human_viewer)
        .expect("reviewer poll should succeed");
    let agent_events = server
        .poll_visible_scoped(&mut agent_cursor, &payments_scope, &agent_viewer)
        .expect("agent poll should succeed");

    ui.section(
        "👁️",
        &format!("Scoped Watch on {payments_repo} After Escalation"),
    );
    ui.kv(
        "human reviewer",
        &format!(
            "{} event(s)  {}",
            reviewer_events.len(),
            ui.dim(&format!("cursor=#{}", reviewer_cursor.sequence()))
        ),
    );
    for event in &reviewer_events {
        if let StoreChangeKind::Revealed(snapshot) = &event.kind {
            ui.detail(
                &format!("seq #{}", event.sequence),
                &format!(
                    "{}  {}  {}",
                    ui.badge("REVEALED", COLOR_MAGENTA),
                    snapshot.address.subject,
                    ui.dim(&format!(
                        "({} facets preserved across private -> review)",
                        snapshot.facets.len()
                    ))
                ),
            );
        }
    }
    ui.kv(
        "other agent",
        &format!(
            "{} event(s)  {}",
            agent_events.len(),
            ui.dim(&format!(
                "cursor=#{} (advanced past invisible traffic)",
                agent_cursor.sequence()
            ))
        ),
    );

    let queue = attention_queue(server.store(), &contexts, &human_viewer, bruce);
    ui.section("📥", &format!("Attention Queue for {bruce}"));
    for item in &queue {
        let delegator = item
            .delegated_by
            .map_or_else(|| "none".to_owned(), |subject| subject.to_string());
        let badge = match item.state {
            AttentionState::NeedsApproval { .. } => ui.badge("NEEDS APPROVAL", COLOR_YELLOW),
            AttentionState::BlockedOn { .. } => ui.badge("BLOCKED", COLOR_RED),
            AttentionState::Stalled { .. } => ui.badge("STALLED", COLOR_RED),
            AttentionState::Working => ui.badge("WORKING", COLOR_GREEN),
            AttentionState::Done => ui.badge("DONE", COLOR_CYAN),
        };
        ui.item(&format!(
            "{badge}  {} {}",
            item.subject,
            ui.dim(&format!("in {}", item.context))
        ));
        ui.detail("reason", &item.state.to_string());
        ui.detail(
            "metadata",
            &format!(
                "since=t={}, delegated_by={}",
                item.since.get(),
                ui.paint(&delegator, COLOR_BLUE, StyleFlags::BOLD)
            ),
        );
    }

    // -------------------------------------------------------------------------
    // 4. Multi-Origin Stall Detection & Supervisor Override in Projection
    // -------------------------------------------------------------------------
    // Supervisor observes refactor-bot stuck in a tool wait since t=112, and
    // marks it stalled at t=140 while AgentSelf still reports Working/Blocked.
    let _ = server.receive(
        refactor_supervisor
            .heartbeat_at(Timestamp::new(140))
            .set_extension(WorkspaceFacet::ToolWait {
                tool: "cargo-clippy",
                since: Timestamp::new(112),
            })
            .set_extension(WorkspaceFacet::Attention(AttentionState::Stalled {
                reason: "tool wait exceeded 25 units",
            })),
    );

    // Advance clock to next_expiry (t=132 -> test-bot's supervisor lease expires).
    let next_deadline = server
        .next_expiry()
        .expect("test-bot supervisor lease should be scheduled");
    let expired = server.expire(Timestamp::new(140));
    ui.section("🚨", "Expiry & Multi-Origin Stall Radar (t=140)");
    ui.kv(
        "expiry execution",
        &format!(
            "{}  {expired} entry expired {}",
            ui.badge("EXPIRED", COLOR_YELLOW),
            ui.dim(&format!("(next_expiry was t={})", next_deadline.get()))
        ),
    );

    let alerts = stall_radar(
        server.store(),
        &contexts,
        &human_viewer,
        Timestamp::new(140),
        20,
    );
    for alert in &alerts {
        let (badge, detail) = match alert.kind {
            StallKind::SupervisorReportedStall { reason } => (
                ui.badge("STALLED", COLOR_RED),
                format!("supervisor stalled: {reason}"),
            ),
            StallKind::LongToolWait { tool, elapsed } => (
                ui.badge("TOOL WAIT", COLOR_YELLOW),
                format!("long tool wait on {tool} ({elapsed} units)"),
            ),
            StallKind::UncorroboratedSelfReport => (
                ui.badge("UNCORROBORATED", COLOR_MAGENTA),
                "AgentSelf claims Working with no visible supervisor corroboration".to_owned(),
            ),
        };
        ui.item(&format!(
            "{badge}  {} {}",
            alert.agent,
            ui.dim(&format!("in {}", alert.context))
        ));
        ui.detail("signal", &detail);
    }

    let refactor_summary = server
        .store()
        .subject_summary_in_context_visible_with_policy(
            &refactor_bot,
            &auth_repo,
            &human_viewer,
            &WorkspaceProjectionPolicy,
        )
        .expect("refactor-bot summary should exist");
    let dominant_attention = refactor_summary
        .dominant_snapshot()
        .and_then(attention_state)
        .map_or_else(|| "none".to_owned(), |state| state.to_string());
    ui.kv(
        "projected headline",
        &format!(
            "{} -> {}  {}",
            refactor_summary.subject,
            ui.paint(&dominant_attention, COLOR_RED, StyleFlags::BOLD),
            ui.dim(&format!("(origin={})", refactor_summary.dominant_origin))
        ),
    );

    // -------------------------------------------------------------------------
    // 5. Clean Subagent Completion (Done -> retract) & StoreStats
    // -------------------------------------------------------------------------
    let _ = server.receive(
        deploy_self
            .heartbeat_at(Timestamp::new(145))
            .set_activity(Activity::Idle)
            .set_extension(WorkspaceFacet::Attention(AttentionState::Done)),
    );
    let deploy_self_key =
        PresenceEntryKey::new(deploy_self.address().clone(), *deploy_self.origin());
    let deploy_sup_key = PresenceEntryKey::new(
        deploy_supervisor.address().clone(),
        *deploy_supervisor.origin(),
    );
    let _ = server.retract(&deploy_self_key);
    let _ = server.retract(&deploy_sup_key);

    let stats = server.stats();
    ui.section("📊", "StoreStats After Subagent Retraction");
    ui.kv(
        "live gauges",
        &format!(
            "entries={}, contexts={}, subjects={}, expiring={}",
            stats.active_entries,
            stats.active_contexts,
            stats.active_subjects,
            stats.expiring_entries
        ),
    );
    ui.kv(
        "lifecycle counters",
        &format!(
            "recorded={}, refreshed={}, stale={}, retracted={}, expired={}",
            stats.recorded_publishes,
            stats.refreshed_publishes,
            stats.ignored_stale_publishes,
            stats.retracted_entries,
            stats.expired_entries
        ),
    );
    ui.kv("retained changes", &stats.retained_changes.to_string());
}

#[cfg(test)]
mod tests {
    use ruthere::{
        Activity, Availability, Expiry, ExpiryPolicy, PresenceAddress, PresenceBeacon,
        PresenceEntryKey, PresenceServer, PublishOutcome, StoreChangeKind, Timestamp, Visibility,
        WatchScope,
    };

    use crate::policy::{Viewer, WorkspaceProjectionPolicy};
    use crate::schema::{
        AttentionState, Audience, ContextId, Origin, Resource, Subject, WorkspaceFacet,
        WorkspaceSchema, attention_state, delegated_by,
    };
    use crate::views::{StallKind, attention_queue, conflict_radar, stall_radar};

    #[test]
    fn conflict_radar_detects_human_and_agent_concurrent_edit() {
        let mut server = PresenceServer::<WorkspaceSchema>::new();
        let repo = ContextId("repo:core");
        let file = Resource::File("src/auth.rs");
        let bruce = Subject::Human("bruce");
        let agent = Subject::Agent("refactor-bot");
        let viewer = Viewer::Human { origin: None };

        let _ = server.receive_all([
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(bruce, repo, Some(file)),
                Origin::HumanClient("ide/zed"),
            )
            .with_visibility(Visibility::Restricted(Audience::Team))
            .heartbeat_at(Timestamp::new(10))
            .set_activity(Activity::Editing),
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(agent, repo, Some(file)),
                Origin::Workspace("git-watch"),
            )
            .with_visibility(Visibility::Restricted(Audience::Team))
            .heartbeat_at(Timestamp::new(11))
            .set_activity(Activity::Editing),
        ]);

        let conflicts = conflict_radar(server.store(), &repo, &viewer);
        assert_eq!(conflicts.len(), 1, "expected one concurrent file conflict");
        assert_eq!(conflicts[0].resource, file, "conflict should point to file");
        assert_eq!(
            conflicts[0].editors,
            vec![
                (bruce, vec![Origin::HumanClient("ide/zed")]),
                (agent, vec![Origin::Workspace("git-watch")]),
            ],
            "both human and agent editors with corroborated origins should be reported"
        );
    }

    #[test]
    fn attention_queue_surfaces_approvals_and_blocks_across_contexts() {
        let mut server = PresenceServer::<WorkspaceSchema>::new();
        let auth = ContextId("repo:auth");
        let payments = ContextId("repo:payments");
        let bruce = Subject::Human("bruce");
        let maya = Subject::Human("maya");
        let bot_a = Subject::Agent("bot-a");
        let bot_b = Subject::Agent("bot-b");
        let bot_c = Subject::Agent("bot-c");
        let viewer = Viewer::Human { origin: None };

        let _ = server.receive_all([
            // Blocked on bruce at t=10
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(bot_a, auth, Some(Resource::Worktree("wt/a"))),
                Origin::AgentSelf("bot-a"),
            )
            .heartbeat_at(Timestamp::new(10))
            .set_extension(WorkspaceFacet::DelegatedBy(bruce))
            .set_extension(WorkspaceFacet::Attention(AttentionState::BlockedOn {
                target: bruce,
                reason: "confirm schema",
                since: Timestamp::new(10),
            })),
            // NeedsApproval in another context at t=20 (still ranks ahead of BlockedOn)
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(bot_b, payments, Some(Resource::Worktree("wt/b"))),
                Origin::AgentSelf("bot-b"),
            )
            .with_visibility(Visibility::Restricted(Audience::HumanReviewers))
            .heartbeat_at(Timestamp::new(20))
            .set_extension(WorkspaceFacet::DelegatedBy(maya))
            .set_extension(WorkspaceFacet::Attention(AttentionState::NeedsApproval {
                reason: "run migration",
                since: Timestamp::new(20),
            })),
            // Blocked on maya (should NOT appear in bruce's queue)
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(bot_c, auth, Some(Resource::Worktree("wt/c"))),
                Origin::AgentSelf("bot-c"),
            )
            .heartbeat_at(Timestamp::new(5))
            .set_extension(WorkspaceFacet::Attention(AttentionState::BlockedOn {
                target: maya,
                reason: "design review",
                since: Timestamp::new(5),
            })),
        ]);

        let queue = attention_queue(server.store(), &[auth, payments], &viewer, bruce);
        assert_eq!(
            queue.len(),
            2,
            "bruce should see approval request plus block targeting bruce"
        );
        assert_eq!(
            queue[0].subject, bot_b,
            "NeedsApproval should rank ahead of BlockedOn"
        );
        assert_eq!(
            queue[0].delegated_by,
            Some(maya),
            "delegator metadata should be preserved"
        );
        assert_eq!(
            queue[1].subject, bot_a,
            "BlockedOn(bruce) should appear second"
        );
        assert_eq!(
            queue[1].delegated_by,
            Some(bruce),
            "delegator metadata should be preserved"
        );
    }

    #[test]
    fn stall_radar_catches_expired_supervisor_lease_and_long_tool_wait() {
        let mut server = PresenceServer::<WorkspaceSchema>::new();
        let repo = ContextId("repo:core");
        let hung_bot = Subject::Agent("hung-bot");
        let waiting_bot = Subject::Agent("waiting-bot");
        let viewer = Viewer::Human { origin: None };

        // hung-bot: AgentSelf lease lasts until t=100, Supervisor lease expires at t=30.
        let _ = server.receive_all([
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(hung_bot, repo, Some(Resource::Terminal("ci"))),
                Origin::AgentSelf("hung-bot"),
            )
            .with_expiry_policy(ExpiryPolicy::After(90))
            .heartbeat_at(Timestamp::new(10))
            .set_activity(Activity::Acting)
            .set_extension(WorkspaceFacet::Attention(AttentionState::Working)),
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(hung_bot, repo, Some(Resource::Terminal("ci"))),
                Origin::Supervisor("orchestrator"),
            )
            .with_expiry_policy(ExpiryPolicy::After(20))
            .heartbeat_at(Timestamp::new(10))
            .set_availability(Availability::Available),
            // waiting-bot: Supervisor alive, reporting a long ToolWait since t=15.
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(waiting_bot, repo, Some(Resource::Worktree("wt/wait"))),
                Origin::AgentSelf("waiting-bot"),
            )
            .heartbeat_at(Timestamp::new(15))
            .set_activity(Activity::Acting),
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(waiting_bot, repo, Some(Resource::Worktree("wt/wait"))),
                Origin::Supervisor("orchestrator"),
            )
            .heartbeat_at(Timestamp::new(40))
            .set_extension(WorkspaceFacet::ToolWait {
                tool: "cargo-test",
                since: Timestamp::new(15),
            }),
        ]);

        assert_eq!(
            server.next_expiry(),
            Some(Timestamp::new(30)),
            "earliest deadline should be hung-bot supervisor lease"
        );
        assert_eq!(
            server.expire(Timestamp::new(40)),
            1,
            "supervisor lease for hung-bot should expire"
        );

        let alerts = stall_radar(server.store(), &[repo], &viewer, Timestamp::new(40), 20);
        assert_eq!(
            alerts.len(),
            2,
            "both hung-bot and waiting-bot should alert"
        );
        assert!(
            alerts.iter().any(|alert| {
                alert.agent == hung_bot && alert.kind == StallKind::UncorroboratedSelfReport
            }),
            "hung-bot should be flagged as uncorroborated after supervisor lease expiry"
        );
        assert!(
            alerts.iter().any(|alert| {
                alert.agent == waiting_bot
                    && alert.kind
                        == StallKind::LongToolWait {
                            tool: "cargo-test",
                            elapsed: 25,
                        }
            }),
            "waiting-bot should be flagged for exceeding tool-wait threshold"
        );
    }

    #[test]
    fn projection_policy_lets_supervisor_stall_override_optimistic_agent_self() {
        let mut server = PresenceServer::<WorkspaceSchema>::new();
        let repo = ContextId("repo:core");
        let agent = Subject::Agent("refactor-bot");
        let viewer = Viewer::Human { origin: None };

        let _ = server.receive_all([
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(agent, repo, Some(Resource::File("src/lib.rs"))),
                Origin::AgentSelf("refactor-bot"),
            )
            .heartbeat_at(Timestamp::new(10))
            .set_availability(Availability::Busy)
            .set_activity(Activity::Editing)
            .set_extension(WorkspaceFacet::Attention(AttentionState::Working)),
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(agent, repo, Some(Resource::Worktree("wt/refactor"))),
                Origin::Supervisor("orchestrator"),
            )
            .heartbeat_at(Timestamp::new(11))
            .set_availability(Availability::Away)
            .set_extension(WorkspaceFacet::Attention(AttentionState::Stalled {
                reason: "process unresponsive",
            })),
        ]);

        let summary = server
            .store()
            .subject_summary_in_context_visible_with_policy(
                &agent,
                &repo,
                &viewer,
                &WorkspaceProjectionPolicy,
            )
            .expect("projected summary should exist");

        assert_eq!(
            summary.dominant_origin,
            Origin::Supervisor("orchestrator"),
            "supervisor stall should dominate optimistic AgentSelf Editing"
        );
        assert_eq!(
            summary.dominant_resource,
            Some(Resource::Worktree("wt/refactor")),
            "dominant resource should come from supervisor entry"
        );
        let dominant_snapshot = summary
            .dominant_snapshot()
            .expect("dominant snapshot should be present in summary resources");
        assert_eq!(
            attention_state(dominant_snapshot),
            Some(AttentionState::Stalled {
                reason: "process unresponsive"
            }),
            "dominant snapshot should carry supervisor stall reason"
        );
    }

    #[test]
    fn private_to_human_review_escalation_reveals_full_snapshot_only_to_humans() {
        let mut server = PresenceServer::<WorkspaceSchema>::new();
        let repo = ContextId("repo:payments");
        let bruce = Subject::Human("bruce");
        let deploy_bot = Subject::Agent("deploy-bot");
        let human_viewer = Viewer::Human { origin: None };
        let other_agent = Viewer::Agent {
            origin: Origin::AgentSelf("test-bot"),
        };

        let beacon = PresenceBeacon::<WorkspaceSchema>::new(
            PresenceAddress::new(deploy_bot, repo, Some(Resource::Worktree("wt/release"))),
            Origin::AgentSelf("deploy-bot"),
        )
        .with_visibility(Visibility::Private);

        // #1: Private entry sets DelegatedBy and Activity.
        let _ = server.receive(
            beacon
                .heartbeat_at(Timestamp::new(10))
                .set_activity(Activity::Acting)
                .set_extension(WorkspaceFacet::DelegatedBy(bruce)),
        );

        let mut human_cursor = server.watcher_cursor_from_current();
        let mut agent_cursor = server.watcher_cursor_from_current();
        let scope = WatchScope::Context(repo);

        // #2: Escalate visibility to HumanReviewers without re-sending DelegatedBy.
        let _ = server.receive(
            beacon
                .with_visibility(Visibility::Restricted(Audience::HumanReviewers))
                .heartbeat_at(Timestamp::new(20))
                .set_extension(WorkspaceFacet::Attention(AttentionState::NeedsApproval {
                    reason: "ship release",
                    since: Timestamp::new(20),
                })),
        );

        let human_changes = server
            .poll_visible_scoped(&mut human_cursor, &scope, &human_viewer)
            .expect("human poll should succeed");
        let agent_changes = server
            .poll_visible_scoped(&mut agent_cursor, &scope, &other_agent)
            .expect("agent poll should succeed");

        assert_eq!(
            human_changes.len(),
            1,
            "human reviewer should receive one Revealed change"
        );
        match &human_changes[0].kind {
            StoreChangeKind::Revealed(snapshot) => {
                assert_eq!(
                    delegated_by(snapshot),
                    Some(bruce),
                    "Revealed snapshot must retain DelegatedBy asserted while private"
                );
                assert_eq!(
                    snapshot.activity(),
                    Some(Activity::Acting),
                    "Revealed snapshot must retain Activity asserted while private"
                );
                assert_eq!(
                    attention_state(snapshot),
                    Some(AttentionState::NeedsApproval {
                        reason: "ship release",
                        since: Timestamp::new(20),
                    }),
                    "Revealed snapshot must include new approval facet"
                );
            }
            other => panic!("expected StoreChangeKind::Revealed, got {other:?}"),
        }

        assert!(
            agent_changes.is_empty(),
            "other agents must not see HumanReviewers escalations"
        );
        assert_eq!(
            agent_cursor.sequence(),
            server.last_sequence(),
            "agent cursor must still advance past invisible escalation"
        );
    }

    #[test]
    fn heartbeats_coalesce_and_retract_cleans_up_without_ghosts() {
        let mut server = PresenceServer::<WorkspaceSchema>::new();
        let repo = ContextId("repo:core");
        let agent = Subject::Agent("ephemeral-bot");

        let beacon = PresenceBeacon::<WorkspaceSchema>::new(
            PresenceAddress::new(agent, repo, Some(Resource::Worktree("wt/temp"))),
            Origin::AgentSelf("ephemeral-bot"),
        )
        .with_expiry_policy(ExpiryPolicy::After(60));

        assert_eq!(
            server.receive(
                beacon
                    .heartbeat_at(Timestamp::new(10))
                    .set_activity(Activity::Acting),
            ),
            PublishOutcome::Recorded(1),
            "initial publish should be recorded"
        );
        assert_eq!(
            server.receive(beacon.heartbeat_at(Timestamp::new(25))),
            PublishOutcome::Refreshed,
            "heartbeat should coalesce without advancing sequence"
        );

        let key = PresenceEntryKey::new(beacon.address().clone(), *beacon.origin());
        let snap = server
            .store()
            .snapshot(&key)
            .expect("snapshot should exist after heartbeat");
        assert_eq!(
            snap.expiry,
            Expiry::At(Timestamp::new(85)),
            "heartbeat should extend lease deadline"
        );
        assert_eq!(
            server.retract(&key),
            Some(2),
            "retract should remove ephemeral agent immediately"
        );
        assert!(server.is_empty(), "store should have no lingering ghost");

        let stats = server.stats();
        assert_eq!(stats.recorded_publishes, 1, "one recorded publish");
        assert_eq!(stats.refreshed_publishes, 1, "one coalesced refresh");
        assert_eq!(stats.retracted_entries, 1, "one explicit retraction");
    }

    #[test]
    fn attention_queue_order_is_stable_across_heartbeats() {
        let mut server = PresenceServer::<WorkspaceSchema>::new();
        let repo = ContextId("repo:core");
        let bruce = Subject::Human("bruce");
        let agent_a = Subject::Agent("agent-a");
        let agent_b = Subject::Agent("agent-b");
        let viewer = Viewer::Human { origin: None };

        let beacon_a = PresenceBeacon::<WorkspaceSchema>::new(
            PresenceAddress::new(agent_a, repo, Some(Resource::Worktree("wt/a"))),
            Origin::AgentSelf("agent-a"),
        )
        .with_expiry_policy(ExpiryPolicy::After(60));
        let beacon_b = PresenceBeacon::<WorkspaceSchema>::new(
            PresenceAddress::new(agent_b, repo, Some(Resource::Worktree("wt/b"))),
            Origin::AgentSelf("agent-b"),
        )
        .with_expiry_policy(ExpiryPolicy::After(60));

        assert_eq!(
            server.receive(beacon_a.heartbeat_at(Timestamp::new(10)).set_extension(
                WorkspaceFacet::Attention(AttentionState::NeedsApproval {
                    reason: "approve a",
                    since: Timestamp::new(10),
                })
            ),),
            PublishOutcome::Recorded(1),
            "agent A approval should be recorded"
        );
        assert_eq!(
            server.receive(beacon_b.heartbeat_at(Timestamp::new(20)).set_extension(
                WorkspaceFacet::Attention(AttentionState::NeedsApproval {
                    reason: "approve b",
                    since: Timestamp::new(20),
                })
            ),),
            PublishOutcome::Recorded(2),
            "agent B approval should be recorded"
        );

        let before: Vec<Subject> = attention_queue(server.store(), &[repo], &viewer, bruce)
            .into_iter()
            .map(|item| item.subject)
            .collect();
        assert_eq!(before, vec![agent_a, agent_b], "older request comes first");

        // Ordinary liveness heartbeat on A coalesces without changing queue priority.
        assert_eq!(
            server.receive(beacon_a.heartbeat_at(Timestamp::new(30))),
            PublishOutcome::Refreshed,
            "heartbeat should coalesce as Refreshed"
        );

        let after: Vec<Subject> = attention_queue(server.store(), &[repo], &viewer, bruce)
            .into_iter()
            .map(|item| item.subject)
            .collect();
        assert_eq!(
            after,
            vec![agent_a, agent_b],
            "heartbeat must not reorder the attention queue"
        );
    }

    #[test]
    fn dominant_snapshot_selects_stalled_resource_when_supervisor_tracks_multiple_resources() {
        let mut server = PresenceServer::<WorkspaceSchema>::new();
        let repo = ContextId("repo:core");
        let agent = Subject::Agent("multi-resource-bot");
        let supervisor = Origin::Supervisor("orchestrator");
        let viewer = Viewer::Human { origin: None };

        // Same supervisor origin reports Working on Worktree A first, then
        // Stalled on Terminal B for the same subject and context.
        let _ = server.receive_all([
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(agent, repo, Some(Resource::Worktree("wt/a"))),
                supervisor,
            )
            .heartbeat_at(Timestamp::new(10))
            .set_activity(Activity::Acting)
            .set_extension(WorkspaceFacet::Attention(AttentionState::Working)),
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(agent, repo, Some(Resource::Terminal("ci/b"))),
                supervisor,
            )
            .heartbeat_at(Timestamp::new(11))
            .set_availability(Availability::Away)
            .set_extension(WorkspaceFacet::Attention(AttentionState::Stalled {
                reason: "command hung",
            })),
        ]);

        let summary = server
            .store()
            .subject_summary_in_context_visible_with_policy(
                &agent,
                &repo,
                &viewer,
                &WorkspaceProjectionPolicy,
            )
            .expect("summary should exist");
        assert_eq!(
            summary.dominant_origin, supervisor,
            "supervisor should be dominant origin"
        );
        assert_eq!(
            summary.dominant_resource,
            Some(Resource::Terminal("ci/b")),
            "stalled terminal should dominate healthy worktree"
        );

        let dominant = summary
            .dominant_snapshot()
            .expect("dominant snapshot should be found");
        assert_eq!(
            dominant.address.resource,
            Some(Resource::Terminal("ci/b")),
            "dominant_snapshot must match both origin and resource"
        );
        assert_eq!(
            attention_state(dominant),
            Some(AttentionState::Stalled {
                reason: "command hung"
            }),
            "dominant_snapshot must return the stalled facet, not Working"
        );
    }

    #[test]
    fn stall_radar_excludes_expired_supervisor_leases_before_expire_runs() {
        let mut server = PresenceServer::<WorkspaceSchema>::new();
        let repo = ContextId("repo:core");
        let hung_bot = Subject::Agent("hung-bot");
        let dead_bot = Subject::Agent("dead-bot");
        let viewer = Viewer::Human { origin: None };

        let _ = server.receive_all([
            // hung-bot: AgentSelf alive until t=100, Supervisor expires at t=30.
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(hung_bot, repo, Some(Resource::Terminal("ci"))),
                Origin::AgentSelf("hung-bot"),
            )
            .with_expiry_policy(ExpiryPolicy::After(90))
            .heartbeat_at(Timestamp::new(10))
            .set_activity(Activity::Acting)
            .set_extension(WorkspaceFacet::Attention(AttentionState::Working)),
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(hung_bot, repo, Some(Resource::Terminal("ci"))),
                Origin::Supervisor("orchestrator"),
            )
            .with_expiry_policy(ExpiryPolicy::After(20))
            .heartbeat_at(Timestamp::new(10))
            .set_availability(Availability::Available),
            // dead-bot: AgentSelf itself expired at t=25 (should not raise a ghost alert at t=40).
            PresenceBeacon::<WorkspaceSchema>::new(
                PresenceAddress::new(dead_bot, repo, Some(Resource::Worktree("wt/dead"))),
                Origin::AgentSelf("dead-bot"),
            )
            .with_expiry_policy(ExpiryPolicy::After(15))
            .heartbeat_at(Timestamp::new(10))
            .set_activity(Activity::Acting),
        ]);

        // Deliberately do NOT call server.expire(Timestamp::new(40)) first.
        let alerts = stall_radar(server.store(), &[repo], &viewer, Timestamp::new(40), 20);
        assert_eq!(
            alerts.len(),
            1,
            "only hung-bot should alert; expired dead-bot must be excluded"
        );
        assert_eq!(
            alerts[0].agent, hung_bot,
            "hung-bot should be flagged even before store.expire() runs"
        );
        assert_eq!(
            alerts[0].kind,
            StallKind::UncorroboratedSelfReport,
            "expired supervisor lease must not suppress uncorroborated alert"
        );
    }
}
