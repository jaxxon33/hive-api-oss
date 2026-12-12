//! `/api/routines`: read-only listing of the owner's scheduled workflows.
mod common;
use axum::http::{Method, StatusCode};
use common::*;
use serde_json::{json, Value};

const MSG: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const REV: &str = "2222222222222222222222222222222222222222222222222222222222222222";

fn row(id: &str, trigger: Value, steps: Value, last_run: Value) -> Value {
    json!({
        "id": id, "name": "Morning check", "ownerPubkey": "AB".repeat(32),
        "channelId": "72b2fcb1-94d6-469b-8915-395255b50b4a", "channelName": "ops",
        "definition": {"name": "Morning check", "enabled": true, "trigger": trigger, "steps": steps,
                       "description": "hive-routine tz=Australia/Melbourne"},
        "enabled": true, "createdAt": "2026-11-21 04:48:09.309957+00",
        "updatedAt": "2026-11-21T04:48:09.309957+00:00", "revision": REV, "lastRun": last_run
    })
}

fn plain_step() -> Value {
    json!([{"id":"ask","action":"send_message","text":"@Sol check","if":null,"channel":null,
            "timeout_secs":null,"reply_in_thread":false}])
}

#[tokio::test]
async fn routines_need_read_auth_and_list_owner_workflows() {
    let relay = FakeRelay {
        routines: vec![
            row(
                "6227e142-2c01-444e-a186-bca47faf27c5",
                json!({"on":"schedule","cron":"0 21 * * *","interval":null}),
                plain_step(),
                json!({"status":"completed","startedAt":"2026-11-20T21:00:00.1+00:00","messageId":MSG,"replies":2}),
            ),
            row(
                "6ad72669-749c-4388-84c9-989735d68b61",
                json!({"on":"schedule","cron":null,"interval":"6h"}),
                json!([{"id":"a","action":"send_message","text":"x"},{"id":"b","action":"delay","duration":"1m"}]),
                json!({"status":"completed","startedAt":"2020-01-01T00:00:00+00:00","messageId":MSG,"replies":0}),
            ),
            json!({"not":"a routine"}),
        ],
        ..Default::default()
    };
    let h = harness(relay);
    let anonymous = send(&h.app, request(Method::GET, "/api/routines", &[], None)).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    let token = pair_device(&h, "view").await;
    let auth = format!("Device {token}");
    let reply = send(&h.app, request(Method::GET, "/api/routines", &[("authorization", &auth)], None)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    let list = reply.json()["routines"].as_array().cloned().unwrap();
    assert_eq!(list.len(), 2);
    let daily = &list[0];
    assert_eq!(daily["cron"], "0 21 * * *");
    assert_eq!(daily["text"], "@Sol check");
    assert_eq!(daily["editable"], true);
    assert_eq!(daily["revision"], REV);
    assert_eq!(daily["ownerPubkey"], "ab".repeat(32));
    assert_eq!(daily["description"], "hive-routine tz=Australia/Melbourne");
    assert_eq!(daily["lastRun"]["result"], "ok");
    assert_eq!(daily["lastRun"]["startedAt"], "2026-11-20T21:00:00.100Z");
    assert!(daily["nextRunAt"].as_str().unwrap().ends_with("T21:00:00.000Z"));
    let multi = &list[1];
    assert_eq!(multi["editable"], false);
    assert_eq!(multi["lastRun"]["result"], "noReply");
    // An interval that already elapsed has no meaningful next time yet.
    assert_eq!(multi["nextRunAt"], Value::Null);
    // Routines are changed by signed relay events, never through hive-api.
    let post =
        send(&h.app, request(Method::POST, "/api/routines", &[("authorization", &auth)], Some(&json!({})))).await;
    assert_eq!(post.status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn routine_counts_as_answered_only_when_its_agent_replied() {
    let agent = "cd".repeat(32);
    let human = "ef".repeat(32);
    let with_agent = |id: &str, authors: Value| {
        let mut r = row(
            id,
            json!({"on":"schedule","cron":"0 21 * * *","interval":null}),
            plain_step(),
            json!({"status":"completed","startedAt":"2020-01-01T00:00:00+00:00","messageId":MSG,
                   "replies":1,"replyAuthors":authors}),
        );
        let d = format!("hive-routine v1 repeat=daily tz=Australia/Melbourne at=07:00 agent={agent}");
        r["lastRun"]["stepId"] = json!(format!("ask_{}", &agent[..60]));
        r["definition"]["description"] = json!(d);
        r
    };
    let relay = FakeRelay {
        routines: vec![
            with_agent("6227e142-2c01-444e-a186-bca47faf27c5", json!([human])),
            with_agent("6ad72669-749c-4388-84c9-989735d68b61", json!([human, agent.to_uppercase()])),
        ],
        ..Default::default()
    };
    let h = harness(relay);
    let token = pair_device(&h, "view").await;
    let auth = format!("Device {token}");
    let reply = send(&h.app, request(Method::GET, "/api/routines", &[("authorization", &auth)], None)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    let list = reply.json()["routines"].as_array().cloned().unwrap();
    assert_eq!(list[0]["agentPubkey"], agent);
    // Only a person answered: the agent never did.
    assert_eq!(list[0]["lastRun"]["result"], "noReply");
    assert_eq!(list[0]["lastRun"]["agentReplied"], false);
    assert_eq!(list[1]["lastRun"]["result"], "ok");
    assert_eq!(list[1]["lastRun"]["agentReplied"], true);
}

#[tokio::test]
async fn each_run_is_judged_by_the_agent_its_executed_step_names() {
    // Today's routine targets Agent B; each run's trace carries the step id of
    // the definition the relay actually ran.
    let agent_a = "cd".repeat(32);
    let agent_b = "ab".repeat(32);
    let casey = "ef".repeat(32);
    let step = |agent: &str| json!(format!("ask_{}", &agent[..60]));
    let edited = |id: &str, authors: Value, step_id: Value| {
        let mut r = row(
            id,
            json!({"on":"schedule","cron":"0 21 * * *","interval":null}),
            plain_step(),
            json!({"status":"completed","startedAt":"2020-01-01T00:00:00+00:00","messageId":MSG,
                   "replies":1,"replyAuthors":authors,"stepId":step_id}),
        );
        r["definition"]["description"] =
            json!(format!("hive-routine v1 repeat=daily tz=Australia/Melbourne at=07:00 agent={agent_b}"));
        r
    };
    let relay = FakeRelay {
        routines: vec![
            // Ran with A before the edit; A answered: stays Answered.
            edited("6227e142-2c01-444e-a186-bca47faf27c5", json!([agent_a]), step(&agent_a)),
            // Ran with A; only Casey (named in the task) replied.
            edited("6ad72669-749c-4388-84c9-989735d68b61", json!([casey]), step(&agent_a)),
            // Ran with A; only today's agent B replied.
            edited("8f13f640-a25e-4f84-bba9-64bba1457781", json!([agent_b]), step(&agent_a)),
            // Older run with the plain `ask` step: no evidence, even though B replied.
            edited("af97563f-01c9-4897-86df-51ba7eb6abc2", json!([agent_b]), json!("ask")),
            // Ran with A; only Casey replied; a later edit removed `agent=`.
            {
                let mut r = edited("e9e8ffb9-6780-41c5-8592-b15e40c11a8c", json!([casey]), step(&agent_a));
                r["definition"]["description"] = json!("hive-routine v1 repeat=daily tz=Australia/Melbourne at=07:00");
                r
            },
        ],
        ..Default::default()
    };
    let h = harness(relay);
    let token = pair_device(&h, "view").await;
    let auth = format!("Device {token}");
    let reply = send(&h.app, request(Method::GET, "/api/routines", &[("authorization", &auth)], None)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
    let list = reply.json()["routines"].as_array().cloned().unwrap();
    assert_eq!(list[0]["agentPubkey"], agent_b);
    assert_eq!(list[0]["lastRun"]["agentPubkey"], agent_a);
    assert_eq!(list[0]["lastRun"]["result"], "ok");
    assert_eq!(list[1]["lastRun"]["result"], "noReply");
    assert_eq!(list[1]["lastRun"]["agentReplied"], false);
    assert_eq!(list[2]["lastRun"]["result"], "noReply");
    assert_eq!(list[3]["lastRun"]["result"], "unknown");
    assert_eq!(list[3]["lastRun"]["agentPubkey"], Value::Null);
    assert_eq!(list[4]["agentPubkey"], Value::Null);
    assert_eq!(list[4]["lastRun"]["result"], "noReply");
    assert_eq!(list[4]["lastRun"]["agentReplied"], false);
}

#[tokio::test]
async fn routine_lookup_is_exact_and_reports_deleted_and_taken() {
    let live = "6227e142-2c01-444e-a186-bca47faf27c5";
    let gone = "6ad72669-749c-4388-84c9-989735d68b61";
    let other = "eeeeeeee-eeee-8eee-aeee-eeeeeeeeeeee";
    let relay = FakeRelay {
        routine_lookups: vec![
            (live.into(), json!({"live": true, "taken": false, "signed": true})),
            (gone.into(), json!({"live": false, "taken": false, "signed": true})),
            (other.into(), json!({"live": false, "taken": true, "signed": false})),
        ],
        ..Default::default()
    };
    let h = harness(relay);
    let path = |id: &str| format!("/api/routines/{id}");
    assert_eq!(send(&h.app, request(Method::GET, &path(live), &[], None)).await.status, StatusCode::UNAUTHORIZED);
    let token = pair_device(&h, "view").await;
    let auth = format!("Device {token}");
    for (id, state) in
        [(live, "live"), (gone, "deleted"), (other, "taken"), ("01234567-89ab-8def-8123-456789abcdef", "none")]
    {
        let reply = send(&h.app, request(Method::GET, &path(id), &[("authorization", &auth)], None)).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.error());
        assert_eq!(reply.json(), json!({"id": id, "state": state}));
    }
    // Only a canonical lowercase UUID is accepted.
    for bad in ["6227E142-2C01-444E-A186-BCA47FAF27C5", "6227e1422c01444ea186bca47faf27c5", "x'%20OR%201=1"] {
        let reply = send(&h.app, request(Method::GET, &path(bad), &[("authorization", &auth)], None)).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{bad}");
    }
}
