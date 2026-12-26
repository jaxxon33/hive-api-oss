//! Port of `triage-store.test.ts`.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::model::*;
use super::store::*;
use super::store_io::{read_triage_store, update_triage_store};
use crate::jstime::now_ms;

fn r1() -> String {
    "1".repeat(64)
}
fn r2() -> String {
    "2".repeat(64)
}
fn e1() -> String {
    "e".repeat(64)
}
fn e2() -> String {
    "f".repeat(64)
}
const CH: &str = "11111111-1111-4111-8111-111111111111";
const PID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

fn now() -> i64 {
    crate::jstime::parse_ms("2026-09-30T01:00:00Z").unwrap_or_default()
}

fn apply(store: &TriageStore, action: &TriageAction) -> TriageStore {
    apply_triage_action(store, action, now()).expect("apply")
}

fn settle(root: String, up_to: String, at: &str) -> TriageAction {
    TriageAction::Settle(vec![SettleInput { root_id: root, up_to, up_to_at: at.into() }])
}

fn parse(raw: Value) -> Result<TriageAction, String> {
    parse_triage_action(&raw, now()).map_err(|e| e.0)
}

#[test]
fn parse_triage_action_validates_every_action_shape() {
    assert_eq!(
        parse(
            json!({"action":"settle","items":[{"rootId": r1().to_uppercase(), "upTo": e1(), "upToAt": "2026-09-30T00:00:00Z"}]})
        ),
        Ok(settle(r1(), e1(), "2026-09-30T00:00:00Z"))
    );
    assert_eq!(
        parse(json!({"action":"snooze","rootIds":[r1()],"preset":"pool"})),
        Ok(TriageAction::Snooze { root_ids: vec![r1()], preset: SnoozePreset::Pool })
    );
    assert!(parse(json!({"action":"settle","items":[]})).is_err());
    assert!(parse(
        json!({"action":"settle","items":[{"rootId": r1(), "upTo": "x", "upToAt": "2026-09-30T00:00:00Z"}]})
    )
    .is_err());
    assert!(parse(json!({"action":"snooze","rootIds":[r1()],"preset":"forever"})).is_err());
    let soon = crate::jstime::iso_ms(now() + 3_600_000);
    assert_eq!(
        parse(json!({"action":"snooze","rootIds":[r1()],"until":soon})),
        Ok(TriageAction::SnoozeUntil { root_ids: vec![r1()], until: soon.clone() })
    );
    let past = crate::jstime::iso_ms(now() - 60_000);
    assert!(parse(json!({"action":"snooze","rootIds":[r1()],"until":past})).is_err());
    assert!(parse(json!({"action":"snooze","rootIds":[r1()],"until":"later"})).is_err());
    assert!(parse(json!({"action":"priority","channelId":"nope","priority":"high"})).is_err());
    assert!(parse(json!({"action":"drop"})).is_err());
    assert!(parse(json!([])).is_err());
}

#[test]
fn settle_never_moves_a_bookmark_backwards_and_clears_snooze() {
    let mut store = TriageStore::default();
    store = apply(&store, &TriageAction::Snooze { root_ids: vec![r1()], preset: SnoozePreset::OneHour });
    assert_eq!(store.revision, 1);
    store = apply(&store, &settle(r1(), e2(), "2026-09-30T00:10:00Z"));
    assert_eq!(store.revision, 2);
    assert_eq!(store.marks.settled[&r1()].up_to, e2());
    assert!(!store.marks.snoozed.contains_key(&r1()));
    let stale = apply(&store, &settle(r1(), e1(), "2026-09-30T00:05:00Z"));
    assert_eq!(stale, store);
    let same = apply(&store, &settle(r1(), e2(), "2026-09-30T00:10:00Z"));
    assert_eq!(same, store);
    store = apply(&store, &TriageAction::Unsettle(vec![r1(), r2()]));
    assert!(store.marks.settled.is_empty());
    assert_eq!(store.revision, 3);
}

#[test]
fn priority_normal_clears_the_override() {
    let mut store = apply(
        &TriageStore::default(),
        &TriageAction::Priority { channel_id: CH.into(), priority: ChannelPriority::High },
    );
    assert_eq!(store.marks.priority, BTreeMap::from([(CH.to_string(), ChannelPriority::High)]));
    store = apply(&store, &TriageAction::Priority { channel_id: CH.into(), priority: ChannelPriority::Normal });
    assert!(store.marks.priority.is_empty());
}

#[tokio::test]
async fn store_round_trips_through_disk_with_0600_and_serialises_concurrent_writes() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("nested").join("triage.json");
    assert_eq!(read_triage_store(&file).await.expect("empty"), TriageStore::default());
    let a = settle(r1(), e1(), "2026-09-30T00:00:00Z");
    let b = TriageAction::Snooze { root_ids: vec![r2()], preset: SnoozePreset::Pool };
    let (x, y) = tokio::join!(update_triage_store(&file, &a, now()), update_triage_store(&file, &b, now()));
    assert!(x.is_ok() && y.is_ok());
    let store = read_triage_store(&file).await.expect("read");
    assert_eq!(store.revision, 2);
    assert_eq!(store.marks.settled[&r1()].up_to, e1());
    assert_eq!(store.marks.snoozed[&r2()].until, "pool");
    let raw: Value = serde_json::from_slice(&std::fs::read(&file).expect("file")).expect("json");
    assert_eq!(parse_triage_store(&raw).expect("parse"), store);
    let mode = std::fs::metadata(&file).expect("meta").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    // No temp files are left behind.
    let leftovers: Vec<_> = std::fs::read_dir(file.parent().expect("parent")).expect("dir").flatten().collect();
    assert_eq!(leftovers.len(), 1);
}

#[test]
fn the_on_disk_format_is_the_one_buzz_ui_writes() {
    let mut store = apply(&TriageStore::default(), &settle(r1(), e1(), "2026-09-30T00:00:00Z"));
    store = apply(&store, &TriageAction::Priority { channel_id: CH.into(), priority: ChannelPriority::Low });
    let text = serde_json::to_string(&store).expect("json");
    let mut value: Value = serde_json::from_str(&text).expect("value");
    // Hive's undo records are the one extra key; buzz-ui ignores it.
    assert!(value.as_object_mut().and_then(|map| map.remove("undo")).is_some());
    assert_eq!(
        value,
        json!({
            "revision": 2,
            "settled": { r1(): { "upTo": e1(), "upToAt": "2026-09-30T00:00:00Z", "at": "2026-09-30T01:00:00.000Z" } },
            "snoozed": {}, "priority": { CH: "low" }, "followUps": {}, "seeds": {}, "proposals": {}
        })
    );
    assert!(text.starts_with(r#"{"revision":2,"settled":"#), "{text}");
}

#[test]
fn parse_triage_store_rejects_corrupt_marks() {
    assert!(parse_triage_store(&json!({"revision": -1})).is_err());
    assert!(parse_triage_store(&json!({"revision": 0, "settled": {"nope": {}}})).is_err());
    assert!(parse_triage_store(
        &json!({"revision": 0, "snoozed": {r1(): {"until": "never", "at": "2026-09-30T00:00:00Z"}}})
    )
    .is_err());
    assert!(parse_triage_store(&json!({"revision": 0, "priority": {CH: "urgent"}})).is_err());
}

#[test]
fn follow_up_and_seed_actions_validate_and_persist() {
    assert!(parse(json!({"action":"pin","rootIds":[r1()]})).is_err());
    assert!(parse(json!({"action":"unpin","rootIds":[r1()]})).is_err());
    assert_eq!(
        parse(json!({"action":"follow_up","rootIds":[r1()],"due":"2026-10-02T23:00:00Z"})),
        Ok(TriageAction::FollowUp { root_ids: vec![r1()], due: "2026-10-02T23:00:00.000Z".into() })
    );
    assert!(parse(json!({"action":"follow_up","rootIds":[r1()],"due":"2031-01-01T00:00:00Z"})).is_err());
    assert!(parse(json!({"action":"seed","text":"  ","resurfaceAt":"2026-10-02T23:00:00Z"})).is_err());
    let seed =
        parse(json!({"action":"seed","text":" try hex view ","resurfaceAt":"2026-10-02T23:00:00Z"})).expect("seed");
    assert!(matches!(&seed, TriageAction::Seed { text, .. } if text == "try hex view"));
    assert!(parse(json!({"action":"seed_done","id":"nope"})).is_err());

    let mut store = TriageStore::default();
    store = apply(&store, &TriageAction::FollowUp { root_ids: vec![r1()], due: "2026-10-02T23:00:00.000Z".into() });
    store = apply(&store, &seed);
    assert_eq!(store.revision, 2);
    assert_eq!(store.marks.follow_ups[&r1()].due, "2026-10-02T23:00:00.000Z");
    assert_eq!(store.marks.seeds.values().next().map(|s| s.text.as_str()), Some("try hex view"));
    let round: Value = serde_json::to_value(&store).expect("value");
    assert_eq!(parse_triage_store(&round).expect("round trip"), store);
    // Settling ends the follow-up.
    let settled = apply(&store, &settle(r1(), e1(), "2026-09-30T00:00:00Z"));
    assert!(settled.marks.follow_ups.is_empty());
    // Clear follow-up / seed lifecycle.
    let seed_id = store.marks.seeds.keys().next().cloned().expect("seed id");
    store = apply(&store, &TriageAction::ClearFollowUp(vec![r1()]));
    store = apply(
        &store,
        &TriageAction::SeedResurface { id: seed_id.clone(), resurface_at: "2026-10-05T22:00:00.000Z".into() },
    );
    assert_eq!(store.marks.seeds[&seed_id].resurface_at, "2026-10-05T22:00:00.000Z");
    store = apply(&store, &TriageAction::SeedDone(seed_id));
    assert!(store.marks.follow_ups.is_empty() && store.marks.seeds.is_empty());
}

#[test]
fn stores_written_before_pins_and_seeds_existed_still_load() {
    let legacy =
        parse_triage_store(&json!({"revision": 3, "settled": {}, "snoozed": {}, "priority": {}})).expect("legacy");
    assert_eq!(legacy, TriageStore { revision: 3, ..TriageStore::default() });
}

fn proposal_json() -> Value {
    json!({
        "rootId": r1(), "truncated": false, "verdict": "settle",
        "reason": "Shipped in #89; nothing asked of the owner.",
        "evidence": ["PR #89 merged", "Owner: 'looks good'"],
        "upTo": e1(), "upToAt": "2026-09-30T00:00:00Z",
    })
}

fn with(mut base: Value, patch: Value) -> Value {
    if let (Some(b), Some(p)) = (base.as_object_mut(), patch.as_object()) {
        b.extend(p.clone());
    }
    base
}

fn batch(item: Value) -> Result<Vec<ProposalInput>, String> {
    parse_proposal_batch(&json!({"proposals": [item]}), "agent-a", now()).map_err(|e| e.0)
}

#[test]
fn proposal_batches_settle_needs_evidence_truncated_or_open_questions_become_uncertain() {
    let items = batch(proposal_json()).expect("batch");
    assert_eq!(items[0].mark.verdict, ProposalVerdict::Settle);
    assert_eq!(items[0].mark.by, "agent-a");
    assert!(batch(with(proposal_json(), json!({"evidence": []}))).expect_err("evidence").contains("evidence"));
    assert_eq!(
        batch(with(proposal_json(), json!({"truncated": true}))).expect("t")[0].mark.verdict,
        ProposalVerdict::Uncertain
    );
    assert_eq!(
        batch(with(proposal_json(), json!({"openQuestion": "Which host?"}))).expect("q")[0].mark.verdict,
        ProposalVerdict::Uncertain
    );
    assert_eq!(
        batch(with(proposal_json(), json!({"verdict": "keep", "evidence": []}))).expect("k")[0].mark.verdict,
        ProposalVerdict::Keep
    );
    assert!(batch(with(proposal_json(), json!({"verdict": "delete"}))).is_err());
    assert!(parse_proposal_batch(&json!({"proposals": []}), "agent-a", now()).is_err());
    assert!(parse_proposal_batch(&json!({"proposals": vec![proposal_json(); 51]}), "agent-a", now()).is_err());
    // The public triage action parser never accepts a proposal.
    assert_eq!(parse(json!({"action":"propose","items":[proposal_json()]})), Err("unknown action".into()));
    // Clients cannot supply the server-side "current" map for accept.
    let parsed = parse(
        json!({"action":"accept","items":[{"rootId": r1(), "proposalId": PID}], "current": {r1(): {"id": e1(), "at": "2099-01-01T00:00:00Z"}}}),
    );
    assert_eq!(
        parsed,
        Ok(TriageAction::Accept { items: vec![AcceptItem { root_id: r1(), proposal_id: PID.into() }], current: None })
    );
}

fn v1() -> ThreadVersion {
    ThreadVersion { last_id: e1(), last_at: "2026-09-30T00:00:00Z".into(), complete: true }
}
fn current() -> Option<BTreeMap<String, CurrentEvent>> {
    Some(BTreeMap::from([(r1(), CurrentEvent { id: e1(), at: "2026-09-30T00:00:00Z".into() })]))
}

fn proposed(patch: Value) -> (ProposalInput, TriageStore) {
    let item = batch(with(proposal_json(), patch)).expect("batch").remove(0);
    let bound = bind_proposal(&item, Some(&v1())).expect("bound");
    let store = apply(&TriageStore::default(), &TriageAction::Propose(vec![bound.clone()]));
    (bound, store)
}

fn accept(proposal_id: &str, current: Option<BTreeMap<String, CurrentEvent>>) -> TriageAction {
    TriageAction::Accept { items: vec![AcceptItem { root_id: r1(), proposal_id: proposal_id.into() }], current }
}

#[test]
fn the_completeness_flag_is_required_and_the_servers_reader_overrides_it() {
    let mut no_flag = proposal_json();
    if let Some(map) = no_flag.as_object_mut() {
        map.remove("truncated");
    }
    assert!(batch(no_flag).expect_err("flag").contains("truncated"));
    assert!(batch(with(proposal_json(), json!({"truncated": "no"}))).expect_err("flag").contains("truncated"));
    let item = batch(proposal_json()).expect("batch").remove(0);
    // The beekeeper says complete, but the server's reader cannot return the whole thread.
    let bound = bind_proposal(&item, Some(&ThreadVersion { complete: false, ..v1() })).expect("bound");
    assert!(bound.mark.truncated);
    assert_eq!(bound.mark.verdict, ProposalVerdict::Uncertain);
    assert_eq!(bind_proposal(&item, Some(&v1())).map(|b| b.mark.verdict), Some(ProposalVerdict::Settle));
    // A read of an older version (or an unknown thread) is refused.
    assert_eq!(bind_proposal(&item, Some(&ThreadVersion { last_id: e2(), ..v1() })), None);
    assert_eq!(bind_proposal(&item, None), None);
}

#[test]
fn the_settle_bookmark_time_comes_from_the_relay_never_from_the_beekeeper() {
    let item = batch(with(proposal_json(), json!({"upToAt": "2099-01-01T00:00:00Z"}))).expect("batch").remove(0);
    let bound = bind_proposal(&item, Some(&v1())).expect("bound");
    assert_eq!(bound.mark.up_to_at, v1().last_at);
    let mut store = apply(&TriageStore::default(), &TriageAction::Propose(vec![bound.clone()]));
    // Even a stored proposal with a forged time settles at the relay's time.
    if let Some(p) = store.marks.proposals.get_mut(&r1()) {
        p.up_to_at = "2099-01-01T00:00:00.000Z".into();
    }
    store = apply(&store, &accept(&bound.mark.id, current()));
    assert_eq!(store.marks.settled[&r1()].up_to_at, "2026-09-30T00:00:00Z");
}

#[test]
fn accept_is_bound_to_the_exact_suggestion_the_owner_reviewed() {
    let (first, initial) = proposed(json!({}));
    // The beekeeper replaces the suggestion (same thread version, new reason).
    let (replacement, _) = proposed(json!({"reason": "Different reason"}));
    assert_ne!(first.mark.id, replacement.mark.id);
    let store = apply(&initial, &TriageAction::Propose(vec![replacement.clone()]));
    // Accepting what the owner reviewed (the first id) is refused.
    assert_eq!(apply(&store, &accept(&first.mark.id, current())), store);
    // The replacement needs its own review.
    let accepted = apply(&store, &accept(&replacement.mark.id, current()));
    assert_eq!(accepted.marks.settled[&r1()].up_to, e1());
    // Root-only accept requests are no longer valid.
    assert!(parse(json!({"action":"accept","rootIds":[r1()]})).expect_err("items").contains("items"));
}

#[test]
fn accept_refuses_stale_versions_and_non_settle_suggestions_and_dismiss_drops_without_settling() {
    let (item, store) = proposed(json!({}));
    let stale = Some(BTreeMap::from([(r1(), CurrentEvent { id: e2(), at: "2026-09-30T00:05:00Z".into() })]));
    assert_eq!(apply(&store, &accept(&item.mark.id, stale)), store);
    assert_eq!(apply(&store, &accept(&item.mark.id, None)), store);
    let (keep, keep_store) = proposed(json!({"verdict": "keep", "evidence": []}));
    assert_eq!(apply(&keep_store, &accept(&keep.mark.id, current())), keep_store);
    let round = serde_json::to_value(&store).expect("value");
    assert_eq!(parse_triage_store(&round).expect("round trip"), store);
    let dismissed = apply(&store, &TriageAction::Dismiss(vec![r1()]));
    assert!(dismissed.marks.proposals.is_empty());
    assert!(!dismissed.marks.settled.contains_key(&r1()));
}

#[tokio::test]
async fn legacy_pins_migrate_losslessly_to_due_follow_ups_and_never_return_on_disk() {
    let at = "2026-09-30T00:00:00.000Z";
    let legacy = json!({
        "revision": 7, "settled": {}, "snoozed": {r2(): {"at": at, "until": "pool"}}, "priority": {},
        "pinned": {r1(): {"at": at}, r2(): {"at": at}},
        "followUps": {
            r1(): {"at": at, "due": "2026-10-03T00:00:00.000Z"},
            r2(): {"at": at, "due": "2026-09-29T00:00:00.000Z"}
        },
    });
    let migrated = parse_triage_store(&legacy).expect("migrated");
    assert_eq!(migrated.marks.follow_ups[&r1()].due, at);
    assert_eq!(migrated.marks.follow_ups[&r2()].due, "2026-09-29T00:00:00.000Z");
    assert_eq!(migrated.marks.snoozed[&r2()].until, "pool");
    let again = serde_json::to_value(&migrated).expect("value");
    assert!(again.get("pinned").is_none());
    assert_eq!(parse_triage_store(&again).expect("again"), migrated);
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("triage.json");
    std::fs::write(&file, serde_json::to_vec(&legacy).expect("bytes")).expect("write");
    let snooze = TriageAction::Snooze { root_ids: vec![r1()], preset: SnoozePreset::OneHour };
    update_triage_store(&file, &snooze, now()).await.expect("update");
    let disk: Value = serde_json::from_slice(&std::fs::read(&file).expect("read")).expect("json");
    assert!(disk.get("pinned").is_none());
    assert_eq!(disk["followUps"][r1()]["due"], json!(at));
    let settled = update_triage_store(&file, &settle(r1(), e1(), at), now_ms()).await.expect("settle");
    assert!(!settled.marks.follow_ups.contains_key(&r1()));
    assert!(!read_triage_store(&file).await.expect("read").marks.follow_ups.contains_key(&r1()));
}

#[test]
fn name_of_each_action_matches_its_wire_name() {
    let names = [
        (
            "settle",
            json!({"action":"settle","items":[{"rootId": r1(), "upTo": e1(), "upToAt": "2026-09-30T00:00:00Z"}]}),
        ),
        ("unsettle", json!({"action":"unsettle","rootIds":[r1()]})),
        ("wake", json!({"action":"wake","rootIds":[r1()]})),
        ("clear_follow_up", json!({"action":"clear_follow_up","rootIds":[r1()]})),
        ("dismiss", json!({"action":"dismiss","rootIds":[r1()]})),
        ("priority", json!({"action":"priority","channelId":CH,"priority":"low"})),
        ("seed_done", json!({"action":"seed_done","id":PID})),
    ];
    for (name, body) in names {
        assert_eq!(parse(body).map(|a| a.name()), Ok(name));
    }
}

#[test]
fn undo_restores_a_settle_or_snooze_only_while_fresh_and_untouched() {
    let snoozed =
        apply(&TriageStore::default(), &TriageAction::Snooze { root_ids: vec![r1()], preset: SnoozePreset::OneHour });
    let settled = apply(&snoozed, &settle(r1(), e1(), "2026-09-30T00:00:00Z"));
    assert!(settled.marks.snoozed.is_empty());
    assert_eq!(settled.marks.undo[&r1()].before, snoozed.marks.root(&r1()));
    // Undo puts the snooze back and forgets the undo record.
    let undone = apply(&settled, &TriageAction::Undo(vec![r1()]));
    assert_eq!(undone.marks.root(&r1()), snoozed.marks.root(&r1()));
    assert!(!undone.marks.undo.contains_key(&r1()));
    assert_eq!(undone.revision, settled.revision + 1);
    // A second undo, or one for a thread with no record, changes nothing.
    assert_eq!(apply(&undone, &TriageAction::Undo(vec![r1(), r2()])), undone);
    // Too late: refused.
    let late = apply_triage_action(&settled, &TriageAction::Undo(vec![r1()]), now() + UNDO_MS).expect("late");
    assert_eq!(late, settled);
    // Something else changed the thread since: refused.
    let woken = apply(&settled, &TriageAction::Unsettle(vec![r1()]));
    assert_eq!(apply(&woken, &TriageAction::Undo(vec![r1()])), woken);
    // Undo itself is not recorded, and expired records are dropped on the next change.
    let later = apply_triage_action(
        &settled,
        &TriageAction::Snooze { root_ids: vec![r2()], preset: SnoozePreset::OneHour },
        now() + UNDO_MS,
    )
    .expect("later");
    assert!(!later.marks.undo.contains_key(&r1()) && later.marks.undo.contains_key(&r2()));
    assert_eq!(parse(json!({"action":"undo","rootIds":[r1()]})).map(|a| a.name()), Ok("undo"));
    assert!(parse(json!({"action":"undo","rootIds":[]})).is_err());
}

#[test]
fn undo_brings_back_an_accepted_suggestion() {
    let proposed = apply(&TriageStore::default(), &TriageAction::Propose(batch(proposal_json()).expect("batch")));
    let accept =
        parse(json!({"action":"accept","items":[{"rootId": r1(), "proposalId": proposed.marks.proposals[&r1()].id}]}))
            .expect("accept");
    let TriageAction::Accept { items, .. } = accept else { panic!("accept") };
    let current = BTreeMap::from([(r1(), CurrentEvent { id: e1(), at: "2026-09-30T00:00:00Z".into() })]);
    let accepted = apply(&proposed, &TriageAction::Accept { items, current: Some(current) });
    assert!(accepted.marks.settled.contains_key(&r1()) && accepted.marks.proposals.is_empty());
    let undone = apply(&accepted, &TriageAction::Undo(vec![r1()]));
    assert_eq!(undone.marks.root(&r1()), proposed.marks.root(&r1()));
}

#[test]
fn stores_without_undo_records_load_and_save_without_the_field() {
    let store =
        parse_triage_store(&json!({"revision": 1, "settled": {}, "snoozed": {}, "priority": {}})).expect("load");
    assert!(store.marks.undo.is_empty());
    assert!(serde_json::to_value(&store).expect("value").get("undo").is_none());
    // Records survive a round trip; a malformed one is dropped, not fatal.
    let settled = apply(&store, &settle(r1(), e1(), "2026-09-30T00:00:00Z"));
    let mut raw = serde_json::to_value(&settled).expect("value");
    assert_eq!(parse_triage_store(&raw).expect("round trip"), settled);
    raw["undo"][r2()] = json!({"before": 1});
    assert_eq!(parse_triage_store(&raw).expect("lenient"), settled);
}

#[test]
fn wake_clears_snooze_and_settlement() {
    let mut store = apply(&TriageStore::default(), &settle(r1(), e1(), "2026-09-30T00:00:00Z"));
    store = apply(&store, &TriageAction::Snooze { root_ids: vec![r2()], preset: SnoozePreset::OneHour });
    assert!(store.marks.settled.contains_key(&r1()));
    assert!(store.marks.snoozed.contains_key(&r2()));
    let rev = store.revision;
    let woken = apply(&store, &TriageAction::Wake(vec![r1(), r2()]));
    assert!(!woken.marks.settled.contains_key(&r1()));
    assert!(!woken.marks.snoozed.contains_key(&r2()));
    assert_eq!(woken.revision, rev + 1);
    // Waking already-awake threads is a no-op.
    assert_eq!(apply(&woken, &TriageAction::Wake(vec![r1(), r2()])), woken);
}
