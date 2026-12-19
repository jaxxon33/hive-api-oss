//! `docs/openapi.json` must match the Rust types, and real replies must match
//! `docs/openapi.json`.
mod common;

use axum::http::StatusCode;
use common::*;
use hive_api::agent_tiles::{AgentQuota, AgentTiles};
use hive_api::db::load::{ThreadEvent, ThreadRead};
use hive_api::routes::api_schema::openapi;
use hive_api::state_file::write_json_atomic;
use hive_api::titles::titles_path;
use hive_api::triage::cards::*;
use hive_api::triage::*;
use serde::Serialize;
use serde_json::{json, Value};

fn checked_in() -> Value {
    serde_json::from_str(include_str!("../docs/openapi.json")).expect("docs/openapi.json is JSON")
}

#[test]
fn the_checked_in_document_matches_the_types() {
    assert!(
        checked_in() == openapi(),
        "The API types changed. Regenerate the document, then check that the apps can read the new shape:\n  \
         cargo run --example print-openapi > docs/openapi.json"
    );
}

/// Check `value` against `schema`. Stricter than JSON Schema: a property the
/// schema does not name is an error, and so is a keyword this does not know.
fn check(doc: &Value, schema: &Value, value: &Value, at: &str) -> Result<(), String> {
    let map = schema.as_object().ok_or(format!("{at}: schema is not an object"))?;
    for (keyword, rule) in map {
        let ok = match keyword.as_str() {
            "$ref" => {
                let pointer = rule.as_str().and_then(|r| r.strip_prefix('#')).ok_or(format!("{at}: bad $ref"))?;
                let target = doc.pointer(pointer).ok_or(format!("{at}: {pointer} is missing"))?;
                check(doc, target, value, at)?;
                true
            }
            "anyOf" => rule.as_array().is_some_and(|any| any.iter().any(|s| check(doc, s, value, at).is_ok())),
            "oneOf" => {
                rule.as_array().is_some_and(|one| one.iter().filter(|s| check(doc, s, value, at).is_ok()).count() == 1)
            }
            "const" => value == rule,
            "enum" => rule.as_array().is_some_and(|names| names.contains(value)),
            "minimum" => value.as_f64() >= rule.as_f64(),
            "maximum" => value.as_f64() <= rule.as_f64(),
            "type" => {
                let is = |name: &Value| match name.as_str() {
                    Some("null") => value.is_null(),
                    Some("boolean") => value.is_boolean(),
                    Some("string") => value.is_string(),
                    Some("integer") => value.is_i64() || value.is_u64(),
                    Some("number") => value.is_number(),
                    Some("array") => value.is_array(),
                    Some("object") => value.is_object(),
                    _ => false,
                };
                rule.as_array().map_or_else(|| is(rule), |names| names.iter().any(is))
            }
            "required" => rule
                .as_array()
                .is_some_and(|names| names.iter().all(|n| value.get(n.as_str().unwrap_or_default()).is_some())),
            "items" => {
                for (i, item) in value.as_array().into_iter().flatten().enumerate() {
                    check(doc, rule, item, &format!("{at}[{i}]"))?;
                }
                true
            }
            "properties" | "additionalProperties" => {
                for (name, item) in value.as_object().into_iter().flatten() {
                    let at = format!("{at}.{name}");
                    let rule = map
                        .get("properties")
                        .and_then(|p| p.get(name))
                        .or_else(|| map.get("additionalProperties"))
                        .ok_or(format!("{at}: not in the schema"))?;
                    check(doc, rule, item, &at)?;
                }
                true
            }
            "description" | "format" => true,
            other => return Err(format!("{at}: teach this test the keyword {other}")),
        };
        if !ok {
            return Err(format!("{at}: {value} breaks {keyword}: {rule}"));
        }
    }
    Ok(())
}

fn check_reply(path: &str, body: &Value) -> Result<(), String> {
    let doc = checked_in();
    let schema = &doc["paths"][path]["get"]["responses"]["200"]["content"]["application/json"]["schema"];
    check(&doc, schema, body, path)
}

fn assert_reply(path: &str, body: &impl Serialize) {
    let body = serde_json::to_value(body).expect("json");
    if let Err(error) = check_reply(path, &body) {
        panic!("{error}");
    }
}

/// A thread with every optional field set.
fn full_thread() -> TriageThread {
    let text = || "text".to_string();
    TriageThread {
        root_id: id(1),
        channel_id: CH_DEV.into(),
        channel_name: text(),
        channel_type: "stream".into(),
        root_at: text(),
        root_snippet: text(),
        title: Some(text()),
        root_pubkey: id(2),
        last_id: id(3),
        last_at: text(),
        last_pubkey: id(2),
        last_snippet: text(),
        owner_last_at: Some(text()),
        mention_last_id: Some(id(3)),
        mention_last_at: Some(text()),
        report_kind: Some(ReportKind::Question),
        open_ask: Some(OpenAsk { id: id(3), at: text(), kind: AskKind::Review }),
        assignees: vec![id(2)],
        assignee_done_at: Some(text()),
        count: 2,
        status: TriageStatus::NeedsYou,
        warm: true,
        last_label: text(),
        root_label: text(),
        assignee_labels: vec![text()],
        priority: ChannelPriority::High,
        settled_at: Some(text()),
        snooze_until: Some(text()),
        pinned: false,
        follow_up: Some(text()),
        waiting: Some(Waiting { since: text(), due: text(), overdue: true, source: WaitingSource::FollowUp }),
        proposal: Some(ThreadProposal {
            mark: ProposalMark {
                id: text(),
                verdict: ProposalVerdict::Uncertain,
                reason: text(),
                evidence: vec![text()],
                open_question: Some(text()),
                up_to: id(3),
                up_to_at: text(),
                truncated: true,
                by: text(),
                at: text(),
            },
            stale: true,
            blocked: true,
        }),
    }
}

/// The same thread with every optional field empty.
fn bare_thread() -> TriageThread {
    TriageThread {
        title: None,
        owner_last_at: None,
        mention_last_id: None,
        mention_last_at: None,
        report_kind: None,
        open_ask: None,
        assignees: vec![],
        assignee_done_at: None,
        assignee_labels: vec![],
        settled_at: None,
        snooze_until: None,
        follow_up: None,
        waiting: None,
        proposal: None,
        ..full_thread()
    }
}

fn payload() -> TriagePayload {
    TriagePayload {
        revision: 1,
        generated_at: "2026-10-02T00:00:00.000Z".into(),
        needs_you: 1,
        counts: TriageCounts::default(),
        threads: vec![full_thread(), bare_thread()],
        channels: vec![TriageChannel {
            channel_id: CH_DEV.into(),
            channel_name: "dev".into(),
            channel_type: "stream".into(),
            status: TriageStatus::InFlight,
            priority: ChannelPriority::Low,
            counts: StatusCounts::default(),
            last_at: "2026-10-02T00:00:00+00:00".into(),
        }],
        seeds: vec![TriageSeed {
            text: "idea".into(),
            resurface_at: "2026-10-02T00:00:00.000Z".into(),
            at: "2026-10-01T00:00:00.000Z".into(),
            id: "seed".into(),
            due: false,
        }],
    }
}

/// A progress card with every optional field set.
fn full_card() -> ParsedProgressCard {
    ParsedProgressCard {
        agent: "Agent".into(),
        reply_ids: vec![id(1)],
        state: ProgressState::InProgress,
        approval: Some(ParsedApproval {
            action: "create routine \"Check\"".into(),
            decision: Some(ApprovalDecision::Approved),
            superseded: false,
            routine: Some(ParsedRoutineProposal {
                name: "Check".into(),
                schedule: RoutineSchedule {
                    repeat: RepeatKind::Days,
                    hour: 7,
                    minute: 30,
                    days: vec![1, 5],
                    every_hours: 1,
                    time_zone: "UTC".into(),
                },
                agent_pubkey: id(2),
                task: "check".into(),
                routine_id: Some("01234567-89ab-8def-8123-456789abcdef".into()),
                problem: Some("not allowed".into()),
                created: true,
            }),
        }),
    }
}

/// The message, then cards from full to bare.
fn items() -> Vec<ThreadItem> {
    let full = full_card();
    let mut unset = full.clone();
    if let Some(approval) = &mut unset.approval {
        approval.decision = None;
        if let Some(routine) = &mut approval.routine {
            routine.routine_id = None;
            routine.problem = None;
        }
    }
    let mut plain = unset.clone();
    if let Some(approval) = &mut plain.approval {
        approval.routine = None;
    }
    let bare = ParsedProgressCard { approval: None, ..full.clone() };
    let cards = [full, unset, plain, bare].map(|card| ThreadItem::Card { card: Box::new(card) });
    std::iter::once(ThreadItem::Message { event_id: id(1) }).chain(cards).collect()
}

#[test]
fn full_and_empty_fields_match_the_document() {
    assert_reply("/api/triage", &payload());

    let event = ThreadEvent {
        id: id(1),
        pubkey: id(2),
        reply_to: Some(id(3)),
        label: "Agent".into(),
        created_at: "2026-10-02T00:00:00+00:00".into(),
        content: "text".into(),
        mentions_owner: true,
        clipped: false,
        images: vec!["https://example.test/a.png".into()],
        choices: Some(ParsedChoices {
            questions: vec![
                ChoiceQuestion {
                    prompt: Some("Which?".into()),
                    options: vec!["A".into(), "B".into()],
                    multiple: false,
                },
                ChoiceQuestion { prompt: None, options: vec!["A".into(), "B".into()], multiple: true },
            ],
            answered: false,
        }),
    };
    let bare = ThreadEvent { reply_to: None, images: vec![], choices: None, ..event.clone() };
    for anchored in [true, false] {
        let events = vec![event.clone(), bare.clone()];
        let read = ThreadRead { owner_pubkey: id(2), events, total: 2, truncated: false, anchored, items: items() };
        assert_reply("/api/triage/thread", &read);
    }

    let quota = AgentQuota {
        pubkey: id(2),
        pool: "example".into(),
        pool_title: "Example".into(),
        free: false,
        left: Some(94.0),
        blocked: false,
        resets_at: Some("2026-10-02T00:00:00.000Z".into()),
        window_seconds: Some(604_800.5),
        small: false,
    };
    let unknown = AgentQuota { left: None, resets_at: None, window_seconds: None, ..quota.clone() };
    let tiles = AgentTiles { agents: vec![quota, unknown], uses: [(id(2), 3)].into() };
    assert_reply("/api/agent-tiles", &tiles);
}

#[tokio::test]
async fn the_routes_send_what_the_document_says() {
    let root = id(1);
    let h = harness_with(|owner| FakeRelay {
        facts: vec![fact_row(1, CH_DEV, "dev", owner, json!({}))],
        events: vec![json!({
            "id": root, "pubkey": owner, "createdAt": "2026-10-02T00:00:00+00:00", "content": "root text",
            "mentionsOwner": false, "clipped": false, "total": 1
        })],
        title_channels: vec![json!({
            "rootId": root, "channelId": CH_DEV, "channelType": "stream", "visibility": "open",
            "member": true, "relayMember": true
        })],
        ..FakeRelay::default()
    });
    let saved = json!({"titles": {&root: {"title": "A title", "count": 1, "at": "2026-10-02T00:00:00.000Z"}}});
    write_json_atomic(&titles_path(&h.state), &saved).await.expect("titles.json");

    let titles_uri = format!("/api/titles?root={root}");
    let signed = nostr_header(&h.owner, &titles_uri, "GET", None);
    let requests = [
        ("/api/triage", "/api/triage".to_string(), "/threads/0"),
        ("/api/triage", "/api/triage?view=compact".to_string(), "/threads/0"),
        ("/api/triage/thread", format!("/api/triage/thread?root={root}"), "/items/0"),
        ("/api/agent-tiles", "/api/agent-tiles".to_string(), "/agents"),
        ("/api/titles", titles_uri, "/titles/0000000000000000000000000000000000000000000000000000000000000001"),
    ];
    for (path, uri, content) in &requests {
        // Only the titles route needs a signature here.
        let auth = [("authorization", signed.as_str())];
        let headers = if *path == "/api/titles" { &auth[..] } else { &[] };
        let reply = get(&h.app, uri, headers).await;
        assert_eq!(reply.status, StatusCode::OK, "{uri}: {}", reply.error());
        assert!(reply.json().pointer(content).is_some(), "{uri} has no {content}, so this checks nothing");
        assert_reply(path, &reply.json());
    }
    // Every documented path is exercised above.
    let doc = checked_in();
    for path in doc["paths"].as_object().expect("paths").keys() {
        assert!(requests.iter().any(|(covered, ..)| covered == path), "{path} has no request in this test");
    }
}

#[test]
fn the_checker_catches_wrong_replies() {
    let good = serde_json::to_value(payload()).expect("json");
    let broken = |edit: &dyn Fn(&mut Value)| {
        let mut body = good.clone();
        edit(&mut body);
        check_reply("/api/triage", &body).expect_err("a wrong reply passed")
    };
    let thread = |body: &mut Value, name: &str, value: Value| body["threads"][0][name] = value;
    assert!(broken(&|b| thread(b, "count", json!("2"))).contains("threads[0].count"));
    assert!(broken(&|b| thread(b, "rootId", Value::Null)).contains("threads[0].rootId"));
    assert!(broken(&|b| thread(b, "status", json!("new"))).contains("threads[0].status"));
    assert!(broken(&|b| thread(b, "extra", json!(1))).contains("threads[0].extra: not in the schema"));
    assert!(broken(&|b| thread(b, "openAsk", json!({"id": "x"}))).contains("threads[0].openAsk"));
    assert!(broken(&|b| drop(b.as_object_mut().and_then(|m| m.remove("revision")))).contains("required"));
}
