//! JSON golden tests: the Rust payloads serialized and compared with what the
//! TypeScript types and route code produce (camelCase names, `null` versus
//! omitted, numbers versus strings).

use std::collections::BTreeMap;

use hive_api::gx10::parse_gx10_system_activity;
use hive_api::triage::derive::{build_triage, compact_payload};
use hive_api::triage::*;
use hive_api::usage::types::{MetricUnit, UsageMetric, UsagePayload, UsageProvider, UsageProviderStatus};
use serde_json::{json, Value};

const OWNER: &str = "7777777777777777777777777777777777777777777777777777777777777777";
const AGENT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CH1: &str = "11111111-1111-4111-8111-111111111111";
const CH2: &str = "22222222-2222-4222-8222-222222222222";
const CH3: &str = "33333333-3333-4333-8333-333333333333";

fn id(n: u64) -> String {
    format!("{n:064x}")
}

fn now() -> i64 {
    hive_api::jstime::parse_ms("2026-10-03T00:00:00Z").unwrap_or_default()
}

fn facts(root: u64, channel: &str, name: &str) -> ThreadFacts {
    ThreadFacts {
        root_id: id(root),
        channel_id: channel.into(),
        channel_name: name.into(),
        channel_type: "stream".into(),
        root_at: "2026-10-02T10:00:00+00:00".into(),
        root_snippet: "root".into(),
        root_pubkey: OWNER.into(),
        last_id: id(root + 100),
        last_at: "2026-10-02T11:00:00+00:00".into(),
        last_pubkey: AGENT.into(),
        last_snippet: "last".into(),
        owner_last_at: Some("2026-10-02T10:30:00+00:00".into()),
        mention_last_id: Some(id(root + 100)),
        mention_last_at: Some("2026-10-02T11:00:00+00:00".into()),
        report_kind: Some(ReportKind::Done),
        open_ask: None,
        assignees: vec![],
        assignee_done_at: None,
        count: 4,
        workflow_root: false,
    }
}

/// Every field of a thread, with the defaults of a plain needs-you thread.
fn thread_json(root: u64, channel: &str, name: &str, patch: Value) -> Value {
    let mut base = json!({
        "rootId": id(root), "channelId": channel, "channelName": name, "channelType": "stream",
        "rootAt": "2026-10-02T10:00:00+00:00", "rootSnippet": "root", "rootPubkey": OWNER,
        "lastId": id(root + 100), "lastAt": "2026-10-02T11:00:00+00:00", "lastPubkey": AGENT, "lastSnippet": "last",
        "ownerLastAt": "2026-10-02T10:30:00+00:00", "mentionLastId": id(root + 100), "mentionLastAt": "2026-10-02T11:00:00+00:00",
        "reportKind": "done", "openAsk": null, "assignees": [], "assigneeDoneAt": null, "count": 4,
        "status": "needs_you", "warm": false, "lastLabel": "AgentA", "rootLabel": "Owner", "assigneeLabels": [],
        "priority": "normal", "settledAt": null, "snoozeUntil": null, "pinned": false, "followUp": null,
        "waiting": null, "proposal": null
    });
    if let (Some(b), Some(p)) = (base.as_object_mut(), patch.as_object()) {
        b.extend(p.clone());
    }
    base
}

fn labels() -> BTreeMap<String, String> {
    BTreeMap::from([(AGENT.to_string(), "AgentA".to_string()), (OWNER.to_string(), "Owner".to_string())])
}

fn rich_marks() -> TriageMarks {
    let mut marks = TriageMarks::default();
    // X: a current settle suggestion.
    marks.proposals.insert(
        id(1),
        ProposalMark {
            id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
            verdict: ProposalVerdict::Settle,
            reason: "Merged".into(),
            evidence: vec!["PR #1 merged".into()],
            open_question: None,
            up_to: id(101),
            up_to_at: "2026-10-02T11:00:00+00:00".into(),
            truncated: false,
            by: "agent-a".into(),
            at: "2026-10-02T12:00:00.000Z".into(),
        },
    );
    // Y: an explicit follow-up in the future.
    marks
        .follow_ups
        .insert(id(2), FollowUpMark { due: "2026-10-04T00:00:00.000Z".into(), at: "2026-10-02T12:00:00.000Z".into() });
    // Z: snoozed with no expiry.
    marks.snoozed.insert(id(3), SnoozeMark { until: "pool".into(), at: "2026-10-02T12:00:00.000Z".into() });
    // W: settled, with later chatter.
    marks.settled.insert(
        id(4),
        SettleMark {
            up_to: id(104),
            up_to_at: "2026-10-02T11:00:00+00:00".into(),
            at: "2026-10-02T13:00:00.000Z".into(),
        },
    );
    marks.priority.insert(CH2.into(), ChannelPriority::High);
    marks.seeds.insert(
        "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb".into(),
        SeedMark {
            text: "try the hex view".into(),
            resurface_at: "2026-10-02T23:00:00.000Z".into(),
            at: "2026-10-01T00:00:00.000Z".into(),
        },
    );
    marks
}

fn rich_facts() -> Vec<ThreadFacts> {
    vec![
        // X: an open question under a later done report.
        ThreadFacts {
            open_ask: Some(OpenAsk { id: id(50), at: "2026-10-02T10:45:00+00:00".into(), kind: AskKind::Question }),
            ..facts(1, CH1, "dev")
        },
        // Y: the owner spoke last, after the Status-line rollout, assigning the agent.
        ThreadFacts {
            owner_last_at: Some("2026-10-02T20:00:00+00:00".into()),
            last_pubkey: OWNER.into(),
            last_at: "2026-10-02T20:00:00+00:00".into(),
            mention_last_id: None,
            mention_last_at: None,
            report_kind: None,
            assignees: vec![AGENT.into()],
            ..facts(2, CH2, "infra")
        },
        // Z: snoozed.
        ThreadFacts { mention_last_at: Some("2026-10-02T11:00:00+00:00".into()), ..facts(3, CH2, "infra") },
        // W: settled; chatter after the bookmark warms it.
        ThreadFacts {
            last_id: id(999),
            last_at: "2026-10-02T14:00:00+00:00".into(),
            mention_last_id: None,
            mention_last_at: None,
            report_kind: None,
            ..facts(4, CH1, "dev")
        },
    ]
}

#[test]
fn full_payload_golden_with_proposals_waiting_snooze_seeds_and_empty_projects() {
    let empty = [EmptyChannel {
        channel_id: CH3.into(),
        channel_name: "fresh".into(),
        channel_type: "stream".into(),
        created_at: "2026-09-20T01:02:03.456789+00:00".into(),
    }];
    let payload = build_triage(&rich_facts(), &empty, &rich_marks(), &labels(), now(), 9);
    let actual = serde_json::to_value(&payload).expect("json");
    let expected = json!({
        "revision": 9,
        "generatedAt": "2026-10-03T00:00:00.000Z",
        "needsYou": 1,
        "counts": {"decisions": 1, "done": 0, "unclassified": 0, "pinned": 0, "waiting": 0, "seedsDue": 1, "suggestedSettles": 0},
        "threads": [
            thread_json(1, CH1, "dev", json!({
                "reportKind": "question",
                "openAsk": {"id": id(50), "at": "2026-10-02T10:45:00+00:00", "kind": "question"},
                "proposal": {
                    "id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", "verdict": "settle", "reason": "Merged",
                    "evidence": ["PR #1 merged"], "openQuestion": null, "upTo": id(101),
                    "upToAt": "2026-10-02T11:00:00+00:00", "truncated": false, "by": "agent-a",
                    "at": "2026-10-02T12:00:00.000Z", "stale": false, "blocked": true
                }
            })),
            thread_json(2, CH2, "infra", json!({
                "status": "in_flight", "lastPubkey": OWNER, "lastAt": "2026-10-02T20:00:00+00:00",
                "lastLabel": "Owner", "ownerLastAt": "2026-10-02T20:00:00+00:00",
                "mentionLastId": null, "mentionLastAt": null, "reportKind": null,
                "assignees": [AGENT], "assigneeLabels": ["AgentA"], "priority": "high",
                "followUp": "2026-10-04T00:00:00.000Z",
                "waiting": {"since": "2026-10-02T20:00:00+00:00", "due": "2026-10-04T00:00:00.000Z", "overdue": false, "source": "follow_up"}
            })),
            thread_json(3, CH2, "infra", json!({
                "status": "snoozed", "priority": "high", "snoozeUntil": "pool"
            })),
            thread_json(4, CH1, "dev", json!({
                "status": "settled", "warm": true, "lastId": id(999), "lastAt": "2026-10-02T14:00:00+00:00",
                "mentionLastId": null, "mentionLastAt": null, "reportKind": null,
                "settledAt": "2026-10-02T13:00:00.000Z"
            })),
        ],
        "channels": [
            {"channelId": CH1, "channelName": "dev", "channelType": "stream", "status": "needs_you", "priority": "normal",
             "counts": {"needs_you": 1, "in_flight": 0, "snoozed": 0, "settled": 1}, "lastAt": "2026-10-02T14:00:00+00:00"},
            {"channelId": CH2, "channelName": "infra", "channelType": "stream", "status": "in_flight", "priority": "high",
             "counts": {"needs_you": 0, "in_flight": 1, "snoozed": 1, "settled": 0}, "lastAt": "2026-10-02T20:00:00+00:00"},
            {"channelId": CH3, "channelName": "fresh", "channelType": "stream", "status": "settled", "priority": "normal",
             "counts": {"needs_you": 0, "in_flight": 0, "snoozed": 0, "settled": 0}, "lastAt": "2026-09-20T01:02:03.456789+00:00"},
        ],
        "seeds": [
            {"text": "try the hex view", "resurfaceAt": "2026-10-02T23:00:00.000Z", "at": "2026-10-01T00:00:00.000Z",
             "id": "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb", "due": true}
        ],
    });
    // Compare thread by thread first so a failure names the field.
    for (a, e) in
        actual["threads"].as_array().unwrap_or(&vec![]).iter().zip(expected["threads"].as_array().unwrap_or(&vec![]))
    {
        assert_eq!(a, e, "thread {}", e["rootId"]);
    }
    assert_eq!(actual, expected);
    // Numbers are numbers, not strings.
    assert!(actual["needsYou"].is_i64() && actual["threads"][0]["count"].is_i64() && actual["revision"].is_i64());
}

#[test]
fn compact_view_drops_settled_threads_and_clips_text_but_keeps_channels_and_counts() {
    let long = "é".repeat(300);
    let list = vec![
        ThreadFacts { root_snippet: long.clone(), last_snippet: long, ..facts(1, CH1, "dev") },
        facts(4, CH1, "dev"),
    ];
    let mut marks = TriageMarks::default();
    marks.settled.insert(
        id(4),
        SettleMark {
            up_to: id(104),
            up_to_at: "2026-10-02T11:00:00+00:00".into(),
            at: "2026-10-02T13:00:00.000Z".into(),
        },
    );
    marks.proposals.insert(
        id(1),
        ProposalMark {
            id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
            verdict: ProposalVerdict::Keep,
            reason: "r".into(),
            evidence: vec!["y".repeat(200)],
            open_question: Some("which?".into()),
            up_to: id(101),
            up_to_at: "2026-10-02T11:00:00+00:00".into(),
            truncated: true,
            by: "agent-a".into(),
            at: "2026-10-02T12:00:00.000Z".into(),
        },
    );
    let full = build_triage(&list, &[], &marks, &labels(), now(), 1);
    let compact = serde_json::to_value(compact_payload(&full)).expect("json");
    assert_eq!(compact["threads"].as_array().map(Vec::len), Some(1));
    let thread = &compact["threads"][0];
    assert_eq!(thread["rootSnippet"].as_str().map(|s| s.chars().count()), Some(161));
    assert!(thread["rootSnippet"].as_str().is_some_and(|s| s.ends_with('…')));
    assert_eq!(thread["proposal"]["evidence"][0].as_str().map(|s| s.chars().count()), Some(161));
    assert_eq!(thread["proposal"]["openQuestion"], json!("which?"));
    assert_eq!(thread["proposal"]["truncated"], json!(true));
    assert_eq!(compact["channels"], serde_json::to_value(&full.channels).expect("json"));
    assert_eq!(compact["counts"], serde_json::to_value(full.counts).expect("json"));
}

#[test]
fn usage_payload_golden_omits_undefined_fields_and_prints_integers_like_javascript() {
    let payload = UsagePayload {
        refreshed_at: "2026-10-03T00:00:00.000Z".into(),
        cache_seconds: 300,
        providers: vec![
            UsageProvider {
                id: "claude-code".into(),
                label: "Claude".into(),
                status: UsageProviderStatus::Ok,
                scope: "Max shared provider quota".into(),
                note: "n".into(),
                metrics: vec![
                    UsageMetric {
                        label: "5h window".into(),
                        value: 38.0,
                        unit: MetricUnit::Percent,
                        resets_at: Some("2026-06-01T12:20:00Z".into()),
                        starts_at: None,
                        window_seconds: Some(18000.0),
                    },
                    UsageMetric {
                        label: "Cursor Models".into(),
                        value: 55.27,
                        unit: MetricUnit::Percent,
                        resets_at: Some("a".into()),
                        starts_at: Some("b".into()),
                        window_seconds: Some(2_678_400.0),
                    },
                    UsageMetric::plain("Events", 1029.0, MetricUnit::Count),
                    UsageMetric::plain("Included remaining", 0.0475, MetricUnit::Usd),
                ],
            },
            UsageProvider {
                id: "codex".into(),
                label: "Codex".into(),
                status: UsageProviderStatus::NotConfigured,
                scope: "s".into(),
                note: "n".into(),
                metrics: vec![],
            },
            UsageProvider {
                id: "cursor".into(),
                label: "Cursor".into(),
                status: UsageProviderStatus::Error,
                scope: "s".into(),
                note: "n".into(),
                metrics: vec![],
            },
        ],
    };
    let actual = serde_json::to_value(&payload).expect("json");
    assert_eq!(
        actual,
        json!({
            "refreshedAt": "2026-10-03T00:00:00.000Z", "cacheSeconds": 300,
            "providers": [
                {"id": "claude-code", "label": "Claude", "status": "ok", "scope": "Max shared provider quota", "note": "n", "metrics": [
                    {"label": "5h window", "value": 38, "unit": "percent", "resetsAt": "2026-06-01T12:20:00Z", "windowSeconds": 18000},
                    {"label": "Cursor Models", "value": 55.27, "unit": "percent", "resetsAt": "a", "startsAt": "b", "windowSeconds": 2678400},
                    {"label": "Events", "value": 1029, "unit": "count"},
                    {"label": "Included remaining", "value": 0.0475, "unit": "usd"},
                ]},
                {"id": "codex", "label": "Codex", "status": "not-configured", "scope": "s", "note": "n", "metrics": []},
                {"id": "cursor", "label": "Cursor", "status": "error", "scope": "s", "note": "n", "metrics": []},
            ]
        })
    );
    // The text form prints `38`, not `38.0`.
    let text = serde_json::to_string(&payload).expect("text");
    assert!(text.contains(r#""value":38,"#) && text.contains(r#""windowSeconds":18000"#), "{text}");
}

#[test]
fn gx10_system_golden() {
    let ts = hive_api::jstime::parse_ms("2026-08-29T12:00:10Z").unwrap_or_default();
    let fresh = parse_gx10_system_activity(
        &json!({"ok": true, "cpuPercent": 12.5, "gpuPercent": 80, "collectedAt": "2026-08-29T12:00:05Z", "error": null}),
        ts,
    );
    assert_eq!(
        serde_json::to_value(fresh).expect("json"),
        json!({"ok": true, "cpuPercent": 12.5, "gpuPercent": 80, "collectedAt": "2026-08-29T12:00:05Z", "stale": false, "error": null})
    );
    let unreachable = hive_api::gx10::Gx10SystemActivity::unavailable("ui activity returned invalid JSON");
    assert_eq!(
        serde_json::to_value(unreachable).expect("json"),
        json!({"ok": false, "cpuPercent": null, "gpuPercent": null, "collectedAt": null, "stale": true, "error": "ui activity returned invalid JSON"})
    );
}

#[test]
fn version_golden() {
    let info = hive_api::version::VersionInfo { version: "0.1.0".into(), commit: "".into() };
    assert_eq!(serde_json::to_value(info).expect("json"), json!({"version": "0.1.0", "commit": ""}));
}

#[test]
fn agent_status_golden() {
    use hive_api::agents::*;
    let status = AgentStatus {
        archived: false,
        name: "agent-a".into(),
        display_name: "AgentA".into(),
        unit: "buzz-acp@agent-a".into(),
        restartable: true,
        pubkey: "ab".repeat(32),
        profile_name: Some("AgentA".into()),
        backend: AgentBackend::CodexAcp,
        active_state: "active".into(),
        sub_state: "running".into(),
        main_pid: Some(4242),
        is_active: true,
        model: "gpt-x[effort=high]".into(),
        model_editable: true,
        provider: Some(BuzzAgentProvider::Local),
        provider_editable: true,
        has_api_key: false,
        base_url: "http://llm.example.test/v1".into(),
        respond_to: RespondTo::Allowlist,
        respond_to_allowlist: vec!["cd".repeat(32)],
    };
    assert_eq!(
        serde_json::to_value(status).expect("json"),
        json!({
            "archived": false, "name": "agent-a", "displayName": "AgentA", "unit": "buzz-acp@agent-a", "restartable": true, "pubkey": "ab".repeat(32),
            "profileName": "AgentA", "backend": "codex-acp", "activeState": "active", "subState": "running",
            "mainPid": 4242, "isActive": true, "model": "gpt-x[effort=high]", "modelEditable": true,
            "provider": "local", "providerEditable": true, "hasApiKey": false, "baseUrl": "http://llm.example.test/v1",
            "respondTo": "allowlist", "respondToAllowlist": ["cd".repeat(32)]
        })
    );
}

#[test]
fn channel_member_golden() {
    let member = hive_api::db::load::ChannelMember {
        pubkey: "ab".repeat(32),
        role: "bot".into(),
        label: None,
        joined_at: Some("2026-09-04 00:00:00+00".into()),
    };
    assert_eq!(
        serde_json::to_value(member).expect("json"),
        json!({"pubkey": "ab".repeat(32), "role": "bot", "label": null, "joinedAt": "2026-09-04 00:00:00+00"})
    );
}
