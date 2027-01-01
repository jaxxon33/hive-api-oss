//! Port of `triage.test.ts`, plus the empty-project rule.

use std::collections::BTreeMap;

use chrono::{TimeZone, Utc};

use super::derive::*;
use super::model::*;
use super::store::{apply_triage_action, parse_triage_store, SettleInput, TriageAction};
use crate::jstime::iso_ms;

const OWNER: &str = "7777777777777777777777777777777777777777777777777777777777777777";
const AGENT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CH1: &str = "11111111-1111-4111-8111-111111111111";
const CH2: &str = "22222222-2222-4222-8222-222222222222";
const HOUR: i64 = 3_600_000;

fn id(n: u64) -> String {
    format!("{n:064x}")
}
fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> i64 {
    Utc.with_ymd_and_hms(y, m, d, h, min, 0).single().map(|dt| dt.timestamp_millis()).unwrap_or_default()
}
fn t(minute: i64) -> String {
    iso_ms(utc(2026, 9, 30, 0, 0) + minute * 60_000)
}
fn now() -> i64 {
    utc(2026, 9, 30, 1, 0)
}
// After the Status-line rollout, for the waiting-clock tests.
fn t0() -> i64 {
    utc(2026, 10, 1, 0, 0)
}
fn u(minute: i64) -> String {
    iso_ms(t0() + minute * 60_000)
}

fn facts() -> ThreadFacts {
    ThreadFacts {
        root_id: id(1),
        channel_id: CH1.into(),
        channel_name: "buzz-ui".into(),
        channel_type: "stream".into(),
        root_at: t(0),
        root_snippet: "root".into(),
        root_pubkey: OWNER.into(),
        last_id: id(3),
        last_at: t(10),
        last_pubkey: AGENT.into(),
        last_snippet: "done".into(),
        owner_last_at: Some(t(0)),
        mention_last_id: Some(id(3)),
        mention_last_at: Some(t(10)),
        report_kind: None,
        open_ask: None,
        assignees: vec![],
        assignee_done_at: None,
        count: 3,
        workflow_root: false,
    }
}

fn status(f: &ThreadFacts, settle: Option<&SettleMark>, snooze: Option<&SnoozeMark>, at: i64) -> ThreadStatus {
    derive_status(f, settle, snooze, at, None)
}

fn settle_mark(up_to: String, up_to_at: String, at: String) -> SettleMark {
    SettleMark { up_to, up_to_at, at }
}

fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn build(list: &[ThreadFacts], marks: &TriageMarks, at: i64, revision: i64) -> TriagePayload {
    build_triage(list, &[], marks, &labels(&[(AGENT, "AgentA")]), at, revision)
}

#[test]
fn a_mention_after_the_owners_last_post_needs_them() {
    assert_eq!(status(&facts(), None, None, now()), ThreadStatus { status: TriageStatus::NeedsYou, warm: false });
}

#[test]
fn the_owner_posting_after_the_mention_hands_the_thread_back() {
    let f = ThreadFacts {
        owner_last_at: Some(t(11)),
        last_id: id(4),
        last_at: t(11),
        last_pubkey: OWNER.into(),
        ..facts()
    };
    assert_eq!(status(&f, None, None, now()).status, TriageStatus::InFlight);
}

#[test]
fn agent_only_chatter_with_no_mention_is_in_flight_until_settled() {
    let f = ThreadFacts { owner_last_at: None, mention_last_id: None, mention_last_at: None, ..facts() };
    assert_eq!(status(&f, None, None, now()).status, TriageStatus::InFlight);
}

#[test]
fn settle_bookmark_covers_the_mention_and_later_chatter_only_warms_it() {
    let settle = settle_mark(id(3), t(10), t(20));
    assert_eq!(
        status(&facts(), Some(&settle), None, now()),
        ThreadStatus { status: TriageStatus::Settled, warm: false }
    );
    let chatter = ThreadFacts { last_id: id(5), last_at: t(30), ..facts() };
    assert_eq!(
        status(&chatter, Some(&settle), None, now()),
        ThreadStatus { status: TriageStatus::Settled, warm: true }
    );
}

#[test]
fn a_new_mention_after_the_bookmark_reopens_and_the_owner_posting_after_it_is_in_flight() {
    let settle = settle_mark(id(3), t(10), t(20));
    let reopened = ThreadFacts {
        last_id: id(6),
        last_at: t(40),
        mention_last_id: Some(id(6)),
        mention_last_at: Some(t(40)),
        ..facts()
    };
    assert_eq!(status(&reopened, Some(&settle), None, now()).status, TriageStatus::NeedsYou);
    let owner_posted = ThreadFacts {
        owner_last_at: Some(t(41)),
        last_id: id(7),
        last_at: t(41),
        last_pubkey: OWNER.into(),
        ..facts()
    };
    assert_eq!(status(&owner_posted, Some(&settle), None, now()).status, TriageStatus::InFlight);
}

#[test]
fn a_same_second_event_sorting_after_the_bookmark_counts_as_new() {
    let settle = settle_mark(id(2), t(10), t(20));
    assert_eq!(status(&facts(), Some(&settle), None, now()).status, TriageStatus::NeedsYou);
}

// Two posts in the same second: the relay's latest is the larger id, so
// settling through it must also cover the smaller-id mention beside it.
#[test]
fn a_same_second_mention_sorting_before_the_bookmark_stays_settled() {
    let settle = settle_mark(id(4), t(10), t(20));
    let tied = ThreadFacts { last_id: id(4), ..facts() };
    assert_eq!(status(&tied, Some(&settle), None, now()), ThreadStatus { status: TriageStatus::Settled, warm: false });
}

#[test]
fn snooze_hides_until_it_expires_and_a_newer_mention_breaks_through() {
    let snooze = SnoozeMark { until: t(90), at: t(15) };
    assert_eq!(status(&facts(), None, Some(&snooze), now()).status, TriageStatus::Snoozed);
    let expired = SnoozeMark { until: t(50), at: t(15) };
    assert_eq!(status(&facts(), None, Some(&expired), now()).status, TriageStatus::NeedsYou);
    let pool = SnoozeMark { until: "pool".into(), at: t(15) };
    assert_eq!(status(&facts(), None, Some(&pool), now()).status, TriageStatus::Snoozed);
    let newer = ThreadFacts {
        last_id: id(8),
        last_at: t(16),
        mention_last_id: Some(id(8)),
        mention_last_at: Some(t(16)),
        ..facts()
    };
    assert_eq!(status(&newer, None, Some(&pool), now()).status, TriageStatus::NeedsYou);
}

#[test]
fn build_triage_rolls_up_channels_by_most_urgent_thread_and_drops_old_settled_threads() {
    let old = utc(2026, 9, 1, 0, 0);
    let list = vec![
        facts(),
        ThreadFacts {
            root_id: id(20),
            channel_id: CH2.into(),
            channel_name: "infra".into(),
            mention_last_id: None,
            mention_last_at: None,
            ..facts()
        },
        ThreadFacts {
            root_id: id(30),
            channel_id: CH2.into(),
            channel_name: "infra".into(),
            last_id: id(31),
            last_at: iso_ms(old),
            owner_last_at: None,
            mention_last_id: Some(id(31)),
            mention_last_at: Some(iso_ms(old)),
            ..facts()
        },
    ];
    let mut marks = TriageMarks::default();
    marks.settled.insert(id(30), settle_mark(id(31), iso_ms(old), t(0)));
    marks.priority.insert(CH2.into(), ChannelPriority::High);
    let payload = build(&list, &marks, now(), 4);
    assert_eq!(payload.needs_you, 1);
    assert_eq!(payload.revision, 4);
    assert_eq!(payload.threads.iter().map(|th| th.root_id.clone()).collect::<Vec<_>>(), vec![id(1), id(20)]);
    assert_eq!(payload.threads[0].last_label, "AgentA");
    let infra = payload.channels.iter().find(|c| c.channel_id == CH2).expect("infra");
    assert_eq!(infra.status, TriageStatus::InFlight);
    assert_eq!(infra.priority, ChannelPriority::High);
    assert_eq!(infra.counts, StatusCounts { needs_you: 0, in_flight: 1, snoozed: 0, settled: 1 });
    assert_eq!(payload.channels[0].channel_id, CH1);
}

#[test]
fn report_kind_open_question_is_not_buried_by_a_later_done_report() {
    // Agent A asks at t(5); agent B reports done at t(10) (the latest mention).
    let f = ThreadFacts {
        report_kind: Some(ReportKind::Done),
        open_ask: Some(OpenAsk { id: id(2), at: t(5), kind: AskKind::Question }),
        ..facts()
    };
    assert_eq!(effective_report_kind(&f, None), Some(ReportKind::Question));
    let payload = build(std::slice::from_ref(&f), &TriageMarks::default(), now(), 0);
    assert_eq!(payload.threads[0].status, TriageStatus::NeedsYou);
    assert_eq!(payload.threads[0].report_kind, Some(ReportKind::Question));
    // Settling past the question clears it; a later done report stays done.
    let settled = settle_mark(id(2), t(5), t(6));
    assert_eq!(effective_report_kind(&f, Some(&settled)), Some(ReportKind::Done));
    // The owner replying after the question answers it.
    let replied = ThreadFacts { owner_last_at: Some(t(7)), ..f.clone() };
    assert_eq!(effective_report_kind(&replied, None), Some(ReportKind::Done));
    // No ask: the latest report decides.
    let review = ThreadFacts { report_kind: Some(ReportKind::Review), ..facts() };
    assert_eq!(effective_report_kind(&review, None), Some(ReportKind::Review));
}

/// The owner assigned the thread at u(0), after the rollout (p-tagging AGENT);
/// nothing has come back since.
fn assigned() -> ThreadFacts {
    ThreadFacts {
        owner_last_at: Some(u(0)),
        last_id: id(2),
        last_at: u(0),
        last_pubkey: OWNER.into(),
        mention_last_id: None,
        mention_last_at: None,
        assignees: vec![AGENT.into()],
        ..facts()
    }
}

fn at() -> i64 {
    t0() + 20 * 60_000
}
fn late() -> i64 {
    t0() + (WAIT_HOURS + 1) * HOUR
}

#[test]
fn a_follow_up_date_surfaces_the_thread_only_once_it_arrives() {
    let f = assigned();
    let follow_up = FollowUpMark { due: iso_ms(at() + HOUR), at: u(1) };
    assert_eq!(derive_status(&f, None, None, at(), Some(&follow_up)).status, TriageStatus::InFlight);
    assert_eq!(derive_status(&f, None, None, at() + 2 * HOUR, Some(&follow_up)).status, TriageStatus::NeedsYou);
    let waiting = waiting_of(&f, None, Some(&follow_up), at()).expect("waiting");
    assert_eq!(waiting.source, WaitingSource::FollowUp);
    assert!(!waiting.overdue);
    // The date persists even after the assignee reports done.
    let reported = ThreadFacts { assignee_done_at: Some(u(5)), ..assigned() };
    assert!(waiting_of(&reported, None, Some(&follow_up), at() + 2 * HOUR).is_some_and(|w| w.overdue));
}

#[test]
fn the_waiting_clock_runs_from_the_owners_post_and_ignores_acks_and_other_agents() {
    let f = assigned();
    let early = waiting_of(&f, None, None, crate::jstime::parse_ms(&u(0)).unwrap_or_default() + HOUR).expect("early");
    assert_eq!(early.source, WaitingSource::Heuristic);
    assert!(!early.overdue);
    assert_eq!(early.since, u(0));
    assert!(waiting_of(&f, None, None, late()).is_some_and(|w| w.overdue));
    // An ack or another agent's report is not an assignee's done: the clock keeps running.
    let chatter = ThreadFacts { last_id: id(5), last_at: u(20), last_pubkey: "b".repeat(64), ..assigned() };
    assert!(waiting_of(&chatter, None, None, late()).is_some_and(|w| w.overdue));
    // With nobody assigned it is never treated as answered.
    let nobody = ThreadFacts { assignees: vec![], ..assigned() };
    assert!(waiting_of(&nobody, None, None, late()).is_some_and(|w| w.overdue));
}

#[test]
fn an_assignees_done_report_or_a_question_back_stops_the_clock() {
    let done = ThreadFacts { assignee_done_at: Some(u(20)), ..assigned() };
    assert_eq!(waiting_of(&done, None, None, late()), None);
    let ask = ThreadFacts { open_ask: Some(OpenAsk { id: id(6), at: u(20), kind: AskKind::Question }), ..assigned() };
    assert_eq!(waiting_of(&ask, None, None, late()), None);
    // A done report from before the owner's latest post belongs to an older assignment.
    let older = ThreadFacts { assignee_done_at: Some(u(0)), ..assigned() };
    assert!(waiting_of(&older, None, None, late()).is_some_and(|w| w.overdue));
    // Settling covers the assignment.
    let settle = settle_mark(id(2), u(0), u(1));
    assert_eq!(waiting_of(&assigned(), Some(&settle), None, late()), None);
    // Assignments from before agents wrote Status lines can never be answered by the rule.
    let before = ThreadFacts {
        owner_last_at: Some(t(0)),
        mention_last_id: None,
        mention_last_at: None,
        assignees: vec![AGENT.into()],
        ..facts()
    };
    assert_eq!(waiting_of(&before, None, None, late()), None);
    // Assignments older than the tracking window drop out of the heuristic.
    assert_eq!(waiting_of(&assigned(), None, None, late() + 30 * 86_400_000), None);
}

#[test]
fn build_triage_counts_decisions_done_unclassified_waiting_and_due_seeds() {
    let list = vec![
        ThreadFacts { root_id: id(1), report_kind: Some(ReportKind::Question), ..facts() },
        ThreadFacts { root_id: id(2), report_kind: Some(ReportKind::Done), ..facts() },
        ThreadFacts { root_id: id(3), ..facts() },
        ThreadFacts { root_id: id(4), ..assigned() },
        ThreadFacts { root_id: id(5), ..assigned() },
    ];
    let seed_a = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let seed_b = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let mut marks = TriageMarks::default();
    marks.follow_ups.insert(id(5), FollowUpMark { due: u(1), at: u(1) });
    marks.seeds.insert(seed_a.into(), SeedMark { text: "later".into(), resurface_at: iso_ms(late() + HOUR), at: u(0) });
    marks.seeds.insert(seed_b.into(), SeedMark { text: "now".into(), resurface_at: u(30), at: u(0) });
    let payload = build(&list, &marks, late(), 1);
    assert_eq!(
        payload.counts,
        TriageCounts {
            decisions: 1,
            done: 1,
            unclassified: 2,
            pinned: 0,
            waiting: 1,
            seeds_due: 1,
            suggested_settles: 0
        }
    );
    assert_eq!(payload.needs_you, 4);
    let waiting = payload.threads.iter().find(|th| th.root_id == id(4)).expect("waiting thread");
    assert!(waiting.waiting.as_ref().is_some_and(|w| w.overdue));
    assert_eq!(waiting.assignee_labels, vec!["AgentA"]);
    let migrated = payload.threads.iter().find(|th| th.root_id == id(5)).expect("migrated thread");
    assert!(!migrated.pinned);
    assert_eq!(migrated.status, TriageStatus::NeedsYou);
    assert_eq!(
        payload.seeds.iter().map(|s| (s.text.as_str(), s.due)).collect::<Vec<_>>(),
        vec![("now", true), ("later", false)]
    );
}

#[test]
fn a_suggestion_goes_stale_once_the_thread_moves_past_the_event_the_beekeeper_read() {
    let mark = ProposalMark {
        id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
        verdict: ProposalVerdict::Settle,
        reason: "done".into(),
        evidence: vec!["PR merged".into()],
        open_question: None,
        up_to: id(3),
        up_to_at: t(10),
        truncated: false,
        by: "agent-a".into(),
        at: t(11),
    };
    let mut marks = TriageMarks::default();
    marks.proposals.insert(id(1), mark);
    let current = build(&[facts()], &marks, now(), 0);
    assert_eq!(current.threads[0].proposal.as_ref().map(|p| p.stale), Some(false));
    assert_eq!(current.counts.suggested_settles, 1);
    let moved_facts = ThreadFacts { last_id: id(4), last_at: t(20), ..facts() };
    let moved = build(&[moved_facts], &marks, now(), 0);
    assert_eq!(moved.threads[0].proposal.as_ref().map(|p| p.stale), Some(true));
    assert_eq!(moved.counts.suggested_settles, 0);
    // An agent still waiting on the owner blocks the suggestion.
    let asking = ThreadFacts { open_ask: Some(OpenAsk { id: id(3), at: t(10), kind: AskKind::Review }), ..facts() };
    let blocked = build(&[asking], &marks, now(), 0);
    assert_eq!(blocked.threads[0].proposal.as_ref().map(|p| p.blocked), Some(true));
    assert_eq!(blocked.counts.suggested_settles, 0);
    let wire = serde_json::to_value(&current.threads[0].proposal).expect("value");
    assert!(wire.get("blocked").is_none());
}

#[test]
fn compact_payload_drops_settled_threads_and_shortens_text() {
    let long = "x".repeat(400);
    let list = vec![
        ThreadFacts { root_snippet: long.clone(), last_snippet: long, ..facts() },
        ThreadFacts { root_id: id(9), mention_last_id: None, mention_last_at: None, ..facts() },
    ];
    let mut marks = TriageMarks::default();
    marks.settled.insert(id(9), settle_mark(id(3), t(10), t(11)));
    let payload = build(&list, &marks, now(), 0);
    assert_eq!(payload.threads.len(), 2);
    let compact = compact_payload(&payload);
    assert_eq!(compact.threads.iter().map(|th| th.root_id.clone()).collect::<Vec<_>>(), vec![id(1)]);
    assert_eq!(compact.threads[0].root_snippet.chars().count(), 161);
    assert_eq!(compact.needs_you, payload.needs_you);
    assert_eq!(compact.channels, payload.channels);
}

#[test]
fn retired_pins_preserve_attention_snooze_and_explicit_settle_after_migration() {
    let at_ms = at();
    let f = ThreadFacts {
        root_id: id(7),
        root_at: u(-3000),
        last_at: u(-2000),
        owner_last_at: Some(u(-2000)),
        ..assigned()
    };
    let legacy = serde_json::json!({"revision": 4, "settled": {}, "snoozed": {}, "priority": {}, "pinned": {id(7): {"at": u(1)}}});
    let migrated = parse_triage_store(&legacy).expect("migrated");
    let status_of = |marks: &TriageMarks| build(std::slice::from_ref(&f), marks, at_ms, 4).threads[0].status;
    assert_eq!(status_of(&migrated.marks), TriageStatus::NeedsYou);
    assert_eq!(build(std::slice::from_ref(&f), &migrated.marks, at_ms, 4).threads[0].follow_up, Some(u(1)));
    let mut snoozed = migrated.marks.clone();
    snoozed.snoozed.insert(id(7), SnoozeMark { at: u(2), until: "pool".into() });
    assert_eq!(status_of(&snoozed), TriageStatus::Snoozed);
    let action = TriageAction::Settle(vec![SettleInput {
        root_id: f.root_id.clone(),
        up_to: f.last_id.clone(),
        up_to_at: f.last_at.clone(),
    }]);
    let settled = apply_triage_action(&migrated, &action, at_ms).expect("settle");
    assert!(!settled.marks.follow_ups.contains_key(&f.root_id));
    assert_eq!(
        derive_status(&f, settled.marks.settled.get(&f.root_id), None, at_ms, None).status,
        TriageStatus::Settled
    );
    assert_eq!(build(std::slice::from_ref(&f), &settled.marks, at_ms, 4).needs_you, 0);
}

// ---- projects with no threads --------------------------------------------

fn empty(channel_id: &str, name: &str, created: &str) -> EmptyChannel {
    EmptyChannel {
        channel_id: channel_id.into(),
        channel_name: name.into(),
        channel_type: "stream".into(),
        created_at: created.into(),
    }
}

#[test]
fn an_empty_project_is_listed_as_settled_with_zero_counts_and_its_creation_time() {
    let created = "2026-09-01T03:04:05.123456+00:00";
    let mut marks = TriageMarks::default();
    marks.priority.insert(CH2.into(), ChannelPriority::High);
    let payload = build_triage(&[facts()], &[empty(CH2, "fresh", created)], &marks, &BTreeMap::new(), now(), 0);
    let fresh = payload.channels.iter().find(|c| c.channel_id == CH2).expect("empty project");
    assert_eq!(fresh.status, TriageStatus::Settled);
    assert_eq!(fresh.counts, StatusCounts::default());
    assert_eq!(fresh.last_at, created);
    assert_eq!(fresh.channel_name, "fresh");
    assert_eq!(fresh.channel_type, "stream");
    // It keeps the owner's priority override, and sorts after the live project.
    assert_eq!(fresh.priority, ChannelPriority::High);
    assert_eq!(payload.channels[0].channel_id, CH1);
    // Projects with threads keep their derivation and the payload's threads and counts are untouched.
    assert_eq!(payload.channels[0].status, TriageStatus::NeedsYou);
    assert_eq!(payload.threads.len(), 1);
    assert_eq!(payload.needs_you, 1);
}

#[test]
fn a_project_that_has_threads_is_never_replaced_by_its_empty_candidate() {
    let payload = build_triage(
        &[facts()],
        &[empty(CH1, "stale-name", "2020-01-01T00:00:00+00:00")],
        &TriageMarks::default(),
        &BTreeMap::new(),
        now(),
        0,
    );
    assert_eq!(payload.channels.len(), 1);
    assert_eq!(payload.channels[0].channel_name, "buzz-ui");
    assert_eq!(payload.channels[0].counts.needs_you, 1);
}

#[test]
fn compact_view_keeps_empty_projects() {
    let payload = build_triage(
        &[],
        &[empty(CH2, "fresh", "2026-09-01T00:00:00+00:00")],
        &TriageMarks::default(),
        &BTreeMap::new(),
        now(),
        0,
    );
    assert_eq!(compact_payload(&payload).channels.len(), 1);
}

#[test]
fn workflow_triggered_threads_stay_hidden_until_mentioned_or_interacted() {
    let silent = ThreadFacts {
        root_id: id(81),
        owner_last_at: None,
        mention_last_id: None,
        mention_last_at: None,
        workflow_root: true,
        ..facts()
    };
    let hidden = build(std::slice::from_ref(&silent), &TriageMarks::default(), now(), 1);
    assert!(hidden.threads.is_empty());
    assert!(hidden.channels.is_empty());
    assert_eq!(hidden.needs_you, 0);

    // A channel with only hidden workflow threads still falls back to empty_channels cleanly.
    let with_empty = build_triage(
        std::slice::from_ref(&silent),
        &[empty(CH1, "general", "2026-09-01T00:00:00+00:00")],
        &TriageMarks::default(),
        &BTreeMap::new(),
        now(),
        1,
    );
    assert!(with_empty.threads.is_empty());
    assert_eq!(with_empty.channels.len(), 1);
    assert_eq!(with_empty.channels[0].status, TriageStatus::Settled);
    assert_eq!(with_empty.channels[0].counts, StatusCounts::default());

    // An agent mentioning the owner surfaces the thread immediately as NeedsYou.
    let mentioned = ThreadFacts {
        mention_last_id: Some(id(82)),
        mention_last_at: Some(t(15)),
        report_kind: Some(ReportKind::Done),
        ..silent.clone()
    };
    let surfaced = build(&[mentioned], &TriageMarks::default(), now(), 1);
    assert_eq!(surfaced.threads.len(), 1);
    assert_eq!(surfaced.threads[0].status, TriageStatus::NeedsYou);
    assert_eq!(surfaced.needs_you, 1);

    // Owner replying in a workflow thread surfaces it as InFlight.
    let replied = ThreadFacts { owner_last_at: Some(t(16)), ..silent.clone() };
    let active = build(&[replied], &TriageMarks::default(), now(), 1);
    assert_eq!(active.threads.len(), 1);
    assert_eq!(active.threads[0].status, TriageStatus::InFlight);

    // Explicit snooze remains respected.
    let mut marks = TriageMarks::default();
    marks.snoozed.insert(silent.root_id.clone(), SnoozeMark { until: "pool".into(), at: t(10) });
    let snoozed = build(&[silent], &marks, now(), 1);
    assert_eq!(snoozed.threads.len(), 1);
    assert_eq!(snoozed.threads[0].status, TriageStatus::Snoozed);
}
