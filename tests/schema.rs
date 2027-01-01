//! Runs every relay query hive-api issues against a real Postgres database
//! migrated with the relay's own `migrations/`. Gated on `DATABASE_URL`: without
//! it each test prints a note and passes, so a plain `cargo test` stays green.
//!
//! The database must already carry the relay schema (`scripts/test-schema.sh`
//! creates a scratch one from a migrations directory). Every test seeds rows
//! under its own random community id and deletes them afterwards. Run this
//! against each new Block relay release before upgrading.

use chrono::{DateTime, Utc};
use hive_api::config::Config;
use hive_api::db::load::{
    empty_channels_from_rows, facts_from_rows, identity_labels, list_channel_members, load_thread_events,
    load_thread_versions, load_triage, parse_profile_labels, search_messages,
};
use hive_api::db::pg::PgRelay;
use hive_api::db::RelayData;
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use uuid::Uuid;

const OWNER: &str = "7777777777777777777777777777777777777777777777777777777777777777";
const AGENT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const AGENT2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const STRANGER: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

fn database_url() -> Option<String> {
    std::env::var("DATABASE_URL").ok().filter(|u| !u.trim().is_empty())
}

fn hid(prefix: u8, n: u32) -> String {
    format!("{prefix:02x}{n:062x}")
}

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text).map(|d| d.with_timezone(&Utc)).expect("timestamp")
}

struct Seed {
    pool: PgPool,
    community: Uuid,
}

impl Seed {
    async fn new(pool: PgPool) -> Self {
        let community = Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community)
            .bind(format!("{community}.schema.test"))
            .execute(&pool)
            .await
            .expect("insert community");
        Self { pool, community }
    }

    async fn channel(
        &self,
        name: &str,
        kind: &str,
        visibility: &str,
        created: &str,
        archived: bool,
        deleted: bool,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by, created_at, archived_at, deleted_at)
             VALUES ($1, $2, $3, $4::channel_type, $5::channel_visibility, decode($6, 'hex'), $7,
                     CASE WHEN $8 THEN $7 END, CASE WHEN $9 THEN $7 END)",
        )
        .bind(id)
        .bind(self.community)
        .bind(name)
        .bind(kind)
        .bind(visibility)
        .bind(OWNER)
        .bind(at(created))
        .bind(archived)
        .bind(deleted)
        .execute(&self.pool)
        .await
        .expect("insert channel");
        id
    }

    async fn member(&self, channel: Uuid, pubkey: &str, role: &str, joined: &str, removed: bool) {
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role, joined_at, removed_at)
             VALUES ($1, $2, decode($3, 'hex'), $4::member_role, $5, CASE WHEN $6 THEN $5 END)",
        )
        .bind(self.community)
        .bind(channel)
        .bind(pubkey)
        .bind(role)
        .bind(at(joined))
        .bind(removed)
        .execute(&self.pool)
        .await
        .expect("insert member");
    }

    #[allow(clippy::too_many_arguments)]
    async fn event(
        &self,
        channel: Option<Uuid>,
        id: &str,
        pubkey: &str,
        created: &str,
        kind: i32,
        tags: Value,
        content: &str,
        deleted: bool,
    ) {
        sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, channel_id, deleted_at)
             VALUES ($1, decode($2, 'hex'), decode($3, 'hex'), $4, $5, $6, $7, decode(repeat('00', 64), 'hex'), $8,
                     CASE WHEN $9 THEN $4 END)",
        )
        .bind(self.community)
        .bind(id)
        .bind(pubkey)
        .bind(at(created))
        .bind(kind)
        .bind(tags)
        .bind(content)
        .bind(channel)
        .bind(deleted)
        .execute(&self.pool)
        .await
        .expect("insert event");
    }

    /// Link an event into a thread (`root` None = the event is a root).
    async fn thread(&self, channel: Uuid, id: &str, created: &str, root: Option<(&str, &str)>) {
        sqlx::query(
            "INSERT INTO thread_metadata (community_id, event_created_at, event_id, channel_id, root_event_id, root_event_created_at, depth)
             VALUES ($1, $2, decode($3, 'hex'), $4, decode($5, 'hex'), $6, $7)",
        )
        .bind(self.community)
        .bind(at(created))
        .bind(id)
        .bind(channel)
        .bind(root.map(|r| r.0))
        .bind(root.map(|r| at(r.1)))
        .bind(i32::from(root.is_some()))
        .execute(&self.pool)
        .await
        .expect("insert thread_metadata");
    }

    #[allow(clippy::too_many_arguments)]
    async fn post(
        &self,
        channel: Uuid,
        id: &str,
        pubkey: &str,
        created: &str,
        tags: Value,
        content: &str,
        root: Option<(&str, &str)>,
    ) {
        self.event(Some(channel), id, pubkey, created, 9, tags, content, false).await;
        self.thread(channel, id, created, root).await;
    }

    async fn cleanup(&self) {
        for sql in [
            "DELETE FROM reactions WHERE community_id = $1",
            "DELETE FROM thread_metadata WHERE community_id = $1",
            "DELETE FROM events WHERE community_id = $1",
            "DELETE FROM channel_members WHERE community_id = $1",
            "DELETE FROM channels WHERE community_id = $1",
            "DELETE FROM relay_members WHERE community_id = $1",
            "DELETE FROM communities WHERE id = $1",
        ] {
            let _ = sqlx::query(sql).bind(self.community).execute(&self.pool).await;
        }
    }
}

/// Everything the queries returned, gathered before cleanup so a failed
/// assertion never leaves seeded rows behind.
struct Observed {
    facts: Vec<String>,
    candidates: Vec<String>,
    profile_labels: std::collections::BTreeMap<String, String>,
    versions: Vec<String>,
    t1_events: Vec<String>,
    t4_events: Vec<String>,
    t5_events: Vec<String>,
    members: Vec<(String, String, Option<String>)>,
    settings: Vec<String>,
    write_error: String,
    payload: Value,
    thread_read: Value,
    member_json: Value,
    versions_typed: Vec<(String, bool, String)>,
    channel_ids: Channels,
    roots: Roots,
    bad_inputs: (String, String),
}

#[derive(Clone)]
struct Channels {
    alpha: Uuid,
    dm_threads: Uuid,
    archived_threads: Uuid,
    fresh_open: Uuid,
    private_member: Uuid,
    forum_empty: Uuid,
    excluded: Vec<(&'static str, Uuid)>,
}

#[derive(Clone)]
struct Roots {
    t1: String,
    t2: String,
    t3: String,
    t4: String,
    t5: String,
    dm: String,
}

async fn seed_and_observe(url: &str) -> (Seed, Observed) {
    let seed_pool = PgPoolOptions::new().max_connections(2).connect(url).await.expect("connect (seed)");
    let seed = Seed::new(seed_pool).await;
    let c = seed.community;

    // Channels: threads, empty projects that qualify, and ones that must not.
    let alpha = seed.channel("alpha", "stream", "open", "2026-09-01T00:00:00Z", false, false).await;
    let fresh_open = seed.channel("fresh-open", "stream", "open", "2026-09-20T01:02:03.456789Z", false, false).await;
    let private_member =
        seed.channel("private-member", "stream", "private", "2026-09-21T00:00:00Z", false, false).await;
    let forum_empty = seed.channel("forum-empty", "forum", "open", "2026-09-22T00:00:00Z", false, false).await;
    let private_stranger =
        seed.channel("private-stranger", "stream", "private", "2026-09-23T00:00:00Z", false, false).await;
    let private_removed =
        seed.channel("private-removed", "stream", "private", "2026-09-23T00:00:00Z", false, false).await;
    let archived_empty = seed.channel("archived-empty", "stream", "open", "2026-09-24T00:00:00Z", true, false).await;
    let deleted_empty = seed.channel("deleted-empty", "stream", "open", "2026-09-24T00:00:00Z", false, true).await;
    let dm_empty = seed.channel("DM", "dm", "private", "2026-09-25T00:00:00Z", false, false).await;
    let workflow_empty = seed.channel("flows", "workflow", "open", "2026-09-25T00:00:00Z", false, false).await;
    let dm_threads = seed.channel("DM", "dm", "private", "2026-09-26T00:00:00Z", false, false).await;
    let archived_threads =
        seed.channel("archived-threads", "stream", "open", "2026-09-27T00:00:00Z", true, false).await;

    // Members: alpha has every role, joined out of order, plus a removed member.
    seed.member(alpha, STRANGER, "member", "2026-09-05T00:00:00Z", false).await;
    seed.member(alpha, AGENT, "bot", "2026-09-04T00:00:00Z", false).await;
    seed.member(alpha, AGENT2, "admin", "2026-09-03T00:00:00.123456Z", false).await;
    seed.member(alpha, OWNER, "owner", "2026-09-06T00:00:00Z", false).await;
    seed.member(alpha, "dd".repeat(32).as_str(), "member", "2026-09-02T00:00:00Z", true).await;
    seed.member(private_member, OWNER, "owner", "2026-09-21T00:00:00Z", false).await;
    seed.member(private_stranger, STRANGER, "owner", "2026-09-23T00:00:00Z", false).await;
    seed.member(private_removed, OWNER, "member", "2026-09-23T00:00:00Z", true).await;
    for dm in [dm_empty, dm_threads] {
        seed.member(dm, OWNER, "member", "2026-09-25T00:00:00Z", false).await;
        seed.member(dm, AGENT, "member", "2026-09-25T00:00:00Z", false).await;
    }

    // Profiles: the latest kind 0 wins; a deleted newer one is ignored.
    seed.event(None, &hid(0xf0, 1), AGENT, "2026-09-01T00:00:00Z", 0, json!([]), r#"{"name":"old-name"}"#, false).await;
    seed.event(None, &hid(0xf0, 2), AGENT, "2026-09-02T00:00:00Z", 0, json!([]), r#"{"display_name":"AgentA"}"#, false)
        .await;
    seed.event(None, &hid(0xf0, 3), AGENT, "2026-09-03T00:00:00Z", 0, json!([]), r#"{"display_name":"Deleted"}"#, true)
        .await;
    seed.event(None, &hid(0xf0, 4), AGENT2, "2026-09-02T00:00:00Z", 0, json!([]), "{broken", false).await;

    let p_agent = json!([["p", AGENT]]);
    let p_owner = json!([["p", OWNER]]);
    // T1: owner assigns AGENT; AGENT asks a question; AGENT2 reports done.
    let (e1, e2, e3) = (hid(0x01, 1), hid(0x01, 2), hid(0x01, 3));
    let t1 = "2026-10-02T00:00:00Z";
    seed.post(alpha, &e1, OWNER, t1, p_agent.clone(), "Please look at the build", None).await;
    seed.post(
        alpha,
        &e2,
        AGENT,
        "2026-10-02T00:10:00Z",
        p_owner.clone(),
        "Which DB?\n\n**Status: question**",
        Some((&e1, t1)),
    )
    .await;
    seed.post(alpha, &e3, AGENT2, "2026-10-02T00:20:00Z", p_owner.clone(), "Done.\nStatus: done", Some((&e1, t1)))
        .await;
    // T2: owner assigns AGENT, who reports done (no mention) -> assigneeDoneAt.
    let (f1, f2) = (hid(0x02, 1), hid(0x02, 2));
    let t2 = "2026-10-02T01:00:00Z";
    seed.post(alpha, &f1, OWNER, t2, p_agent.clone(), "Run the migration", None).await;
    seed.post(alpha, &f2, AGENT, "2026-10-02T01:30:00Z", json!([]), "All good.\nStatus: done", Some((&f1, t2))).await;
    // T3: a mention, plus a deleted reply that must not count.
    let (g1, g2) = (hid(0x03, 1), hid(0x03, 2));
    let t3 = "2026-10-02T02:00:00Z";
    seed.post(alpha, &g1, AGENT, t3, p_owner.clone(), "FYI", None).await;
    seed.event(Some(alpha), &g2, AGENT, "2026-10-02T02:05:00Z", 9, json!([]), "deleted", true).await;
    seed.thread(alpha, &g2, "2026-10-02T02:05:00Z", Some((&g1, t3))).await;
    // A non-kind-9 event linked into a thread must not count either.
    let g3 = hid(0x03, 3);
    seed.event(Some(alpha), &g3, AGENT, "2026-10-02T02:06:00Z", 7, json!([]), "+", false).await;
    seed.thread(alpha, &g3, "2026-10-02T02:06:00Z", Some((&g1, t3))).await;
    // T4: a root with very long content (clipped for readers).
    let h1 = hid(0x04, 1);
    seed.post(alpha, &h1, AGENT, "2026-10-02T03:00:00Z", json!([]), &"x".repeat(13_000), None).await;
    // T5: 201 events (more than the reader returns).
    let k1 = hid(0x05, 0);
    let t5 = "2026-10-02T04:00:00Z";
    seed.post(alpha, &k1, AGENT, t5, json!([]), "big thread", None).await;
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, channel_id)
         SELECT $1, decode('05' || lpad(to_hex(g), 62, '0'), 'hex'), decode($2, 'hex'),
                $3::timestamptz + (g || ' seconds')::interval, 9, '[]'::jsonb, 'reply ' || g,
                decode(repeat('00', 64), 'hex'), $4
         FROM generate_series(1, 200) g",
    )
    .bind(c)
    .bind(AGENT)
    .bind(t5)
    .bind(alpha)
    .execute(&seed.pool)
    .await
    .expect("bulk events");
    sqlx::query(
        "INSERT INTO thread_metadata (community_id, event_created_at, event_id, channel_id, root_event_id, root_event_created_at, depth)
         SELECT $1, $2::timestamptz + (g || ' seconds')::interval, decode('05' || lpad(to_hex(g), 62, '0'), 'hex'), $3,
                decode($4, 'hex'), $2::timestamptz, 1
         FROM generate_series(1, 200) g",
    )
    .bind(c)
    .bind(t5)
    .bind(alpha)
    .bind(&k1)
    .execute(&seed.pool)
    .await
    .expect("bulk thread_metadata");
    // A thread in a DM, and one in an archived channel (excluded from triage).
    let (d1, d2) = (hid(0x06, 1), hid(0x06, 2));
    let t6 = "2026-10-02T05:00:00Z";
    seed.post(dm_threads, &d1, AGENT, t6, p_owner.clone(), "psst", None).await;
    seed.post(dm_threads, &d2, OWNER, "2026-10-02T05:05:00Z", json!([]), "hi", Some((&d1, t6))).await;
    let a1 = hid(0x07, 1);
    seed.post(archived_threads, &a1, AGENT, "2026-10-02T06:00:00Z", p_owner.clone(), "old", None).await;

    // ---- the queries, through the read-only connection hive-api uses ----
    let relay = PgRelay::connect(url, &c.to_string(), OWNER).await.expect("connect (relay)");
    // An alias must not change the SQL's validity (it widens the owner sets).
    relay.set_owner_aliases(&["ef".repeat(32)]).expect("aliases");
    let rows = relay.triage_rows().await.expect("triage rows");
    let profile_rows = relay.profile_rows().await.expect("profile rows");
    let roots = vec![e1.clone(), h1.clone(), k1.clone(), hid(0x09, 9)];
    let versions = relay.thread_version_rows(&roots).await.expect("version rows");
    let t1_events = relay.thread_event_rows(&e1).await.expect("t1 events");
    let t4_events = relay.thread_event_rows(&h1).await.expect("t4 events");
    let t5_events = relay.thread_event_rows(&k1).await.expect("t5 events");
    let members = relay.member_rows(&alpha.to_string()).await.expect("members");
    let blob_ref = relay.thread_references_blob(&e1, &"0".repeat(64)).await.expect("blob reference query");
    assert!(!blob_ref, "an unrelated hash is not referenced");
    let settings = relay.probe_settings().await.expect("settings");
    let write_error = sqlx::query("UPDATE channels SET name = 'hacked'")
        .execute(relay.pool())
        .await
        .map_or_else(|e| e.to_string(), |_| "write succeeded".to_string());
    let mut config = Config::for_tests(std::env::temp_dir().join(format!("hive-schema-{c}")));
    config.community_id = c.to_string();
    config.owner_pubkey = OWNER.to_string();
    let now = at("2026-10-03T00:00:00Z").timestamp_millis();
    let payload = serde_json::to_value(load_triage(&relay, &config, now).await.expect("load_triage")).expect("payload");
    let thread_read =
        serde_json::to_value(load_thread_events(&relay, &config, &e1, None).await.expect("thread read")).expect("json");
    let member_json =
        serde_json::to_value(list_channel_members(&relay, &config, &alpha.to_string()).await.expect("members"))
            .expect("json");
    let versions_typed = load_thread_versions(&relay, &roots)
        .await
        .expect("versions")
        .into_iter()
        .map(|(root, v)| (root, v.complete, v.last_id))
        .collect();
    let bad_inputs = (
        list_channel_members(&relay, &config, "not-a-uuid").await.expect_err("uuid").0,
        load_thread_events(&relay, &config, "xyz", None).await.expect_err("hex").0,
    );
    // identity_labels merges profiles with the owner label.
    let labels = identity_labels(&relay, &config).await.expect("labels");
    assert_eq!(labels.get(OWNER).map(String::as_str), Some("Owner"));

    let observed = Observed {
        facts: rows.facts,
        candidates: rows.empty_channels,
        profile_labels: parse_profile_labels(&profile_rows),
        versions,
        t1_events,
        t4_events,
        t5_events,
        members,
        settings,
        write_error,
        payload,
        thread_read,
        member_json,
        versions_typed,
        channel_ids: Channels {
            alpha,
            dm_threads,
            archived_threads,
            fresh_open,
            private_member,
            forum_empty,
            excluded: vec![
                ("private-stranger", private_stranger),
                ("private-removed", private_removed),
                ("archived-empty", archived_empty),
                ("deleted-empty", deleted_empty),
                ("dm-empty", dm_empty),
                ("workflow-empty", workflow_empty),
            ],
        },
        roots: Roots { t1: e1, t2: f1, t3: g1, t4: h1, t5: k1, dm: d1 },
        bad_inputs,
    };
    (seed, observed)
}

fn parse_rows(rows: &[String]) -> Vec<Value> {
    rows.iter().map(|r| serde_json::from_str(r).expect("row is JSON")).collect()
}

#[tokio::test]
async fn relay_queries_run_against_the_migrated_schema() {
    let Some(url) = database_url() else {
        eprintln!("DATABASE_URL not set: skipping the schema integration test");
        return;
    };
    let (seed, o) = seed_and_observe(&url).await;
    seed.cleanup().await;
    let (alpha, ids, roots) = (o.channel_ids.alpha.to_string(), o.channel_ids.clone(), o.roots.clone());

    // -- session settings: planner, read-only, UTC --------------------------------
    assert_eq!(o.settings[0], "off", "enable_nestloop must be off for the triage query");
    assert_eq!(o.settings[1], "on", "reads run in read-only transactions");
    assert_eq!(o.settings[2], "UTC");
    assert_eq!(o.settings[3], "30s");
    assert_eq!(o.settings[4], "32MB", "triage sorts must not spill to temp files");
    assert!(o.write_error.contains("read-only"), "writes are refused: {}", o.write_error);

    // -- triage facts ---------------------------------------------------------------
    let facts = parse_rows(&o.facts);
    let by_root = |root: &str| facts.iter().find(|f| f["rootId"] == json!(root)).cloned().unwrap_or(Value::Null);
    assert_eq!(facts.len(), 6, "5 alpha threads + the DM thread; the archived channel's thread is excluded");
    assert!(facts.iter().all(|f| f["channelId"] != json!(ids.archived_threads.to_string())));
    let t1 = by_root(&roots.t1);
    assert_eq!(t1["count"], json!(3));
    assert_eq!(t1["channelName"], json!("alpha"));
    assert_eq!(t1["ownerLastAt"], json!("2026-10-02T00:00:00+00:00"));
    assert_eq!(t1["lastId"], json!(hid(0x01, 3)));
    assert_eq!(t1["mentionLastId"], json!(hid(0x01, 3)));
    assert_eq!(t1["askId"], json!(hid(0x01, 2)), "the open question stays visible under a later done report");
    assert_eq!(t1["assignees"], json!([AGENT]));
    assert_eq!(t1["assigneeDoneAt"], json!(null), "the done report came from someone who was not assigned");
    let t2 = by_root(&roots.t2);
    assert_eq!(t2["assigneeDoneAt"], json!("2026-10-02T01:30:00+00:00"));
    assert_eq!(t2["mentionLastId"], json!(null));
    let t3 = by_root(&roots.t3);
    assert_eq!(t3["count"], json!(1), "deleted and non-kind-9 events do not count");
    assert_eq!(t3["lastId"], json!(hid(0x03, 1)));
    assert_eq!(by_root(&roots.t5)["count"], json!(201));
    assert_eq!(by_root(&roots.t4)["rootContent"].as_str().map(|s| s.chars().count()), Some(600));
    let dm = by_root(&roots.dm);
    assert_eq!(dm["channelType"], json!("dm"));
    assert_eq!(dm["peers"].as_array().map(Vec::len), Some(2));

    // -- parsed facts and the payload ---------------------------------------------------
    let mut labels = std::collections::BTreeMap::new();
    labels.insert(AGENT.to_string(), "AgentA".to_string());
    let typed = facts_from_rows(&o.facts, &labels, OWNER);
    let typed_dm = typed.iter().find(|f| f.root_id == roots.dm).expect("dm facts");
    assert_eq!(typed_dm.channel_name, "AgentA", "DMs are named after the other participants");
    let typed_t1 = typed.iter().find(|f| f.root_id == roots.t1).expect("t1 facts");
    assert_eq!(typed_t1.open_ask.as_ref().map(|a| a.id.clone()), Some(hid(0x01, 2)));
    assert_eq!(typed_t1.assignees, vec![AGENT.to_string()]);

    // -- candidates and the payload's channels (the Hive app team's requirement) --------------
    let candidates = parse_rows(&o.candidates);
    let candidate_ids: Vec<String> =
        candidates.iter().filter_map(|c| c["channelId"].as_str().map(str::to_string)).collect();
    for (name, id) in &ids.excluded {
        assert!(!candidate_ids.contains(&id.to_string()), "{name} must not be a project candidate");
    }
    let parsed_empty = empty_channels_from_rows(&o.candidates);
    assert!(parsed_empty.iter().any(|c| c.channel_id == ids.fresh_open.to_string()));
    let channels = o.payload["channels"].as_array().cloned().unwrap_or_default();
    let channel = |id: &Uuid| channels.iter().find(|c| c["channelId"] == json!(id.to_string())).cloned();
    let listed: Vec<&str> = channels.iter().filter_map(|c| c["channelId"].as_str()).collect();
    assert_eq!(channels.len(), 5, "alpha, the DM, and the three qualifying empty projects: {listed:?}");
    for (name, id) in &ids.excluded {
        assert!(channel(id).is_none(), "{name} must not be listed");
    }
    assert!(channel(&ids.archived_threads).is_none());
    let zero = json!({"needs_you": 0, "in_flight": 0, "snoozed": 0, "settled": 0});
    for (id, name, kind, created) in [
        (&ids.fresh_open, "fresh-open", "stream", "2026-09-20T01:02:03.456789+00:00"),
        (&ids.private_member, "private-member", "stream", "2026-09-21T00:00:00+00:00"),
        (&ids.forum_empty, "forum-empty", "forum", "2026-09-22T00:00:00+00:00"),
    ] {
        assert_eq!(
            channel(id),
            Some(json!({
                "channelId": id.to_string(), "channelName": name, "channelType": kind, "status": "settled",
                "priority": "normal", "counts": zero, "lastAt": created
            })),
            "{name}"
        );
    }
    let alpha_channel = channel(&ids.alpha).expect("alpha is listed");
    assert_eq!(
        alpha_channel["counts"]["needs_you"].as_i64().unwrap_or(0)
            + alpha_channel["counts"]["in_flight"].as_i64().unwrap_or(0),
        5
    );
    assert_eq!(
        alpha_channel["lastAt"],
        json!("2026-10-02T04:03:20+00:00"),
        "alpha keeps its derivation from its threads"
    );
    assert_eq!(channels.iter().filter(|c| c["channelId"] == json!(alpha)).count(), 1);
    let dm_channel = channel(&ids.dm_threads).expect("dm listed");
    assert_eq!(dm_channel["channelName"], json!("AgentA"));
    assert_eq!(dm_channel["channelType"], json!("dm"));
    assert_eq!(o.payload["threads"].as_array().map(Vec::len), Some(6));

    // -- versions -----------------------------------------------------------------------------
    let versions = parse_rows(&o.versions);
    let version = |root: &str| versions.iter().find(|v| v["root"] == json!(root)).cloned().unwrap_or(Value::Null);
    assert_eq!(versions.len(), 3, "the unknown root has no row");
    assert_eq!(version(&roots.t1)["lastId"], json!(hid(0x01, 3)));
    assert_eq!(version(&roots.t1)["n"], json!(3));
    assert_eq!(version(&roots.t1)["lastAt"], json!("2026-10-02T00:20:00+00:00"));
    assert_eq!(version(&roots.t4)["clipped"], json!(true));
    assert_eq!(version(&roots.t5)["n"], json!(201));
    let complete = |root: &str| o.versions_typed.iter().find(|v| v.0 == root).map(|v| v.1);
    assert_eq!(complete(&roots.t1), Some(true));
    assert_eq!(complete(&roots.t4), Some(false), "clipped content is not a complete read");
    assert_eq!(complete(&roots.t5), Some(false), "more events than the reader returns");

    // -- thread events ---------------------------------------------------------------------------
    let t1_events = parse_rows(&o.t1_events);
    assert_eq!(
        t1_events.iter().map(|e| e["id"].as_str().unwrap_or("")).collect::<Vec<_>>(),
        vec![hid(0x01, 1), hid(0x01, 2), hid(0x01, 3)]
    );
    assert_eq!(
        t1_events.iter().map(|e| e["mentionsOwner"].as_bool().unwrap_or(false)).collect::<Vec<_>>(),
        vec![false, true, true]
    );
    assert_eq!(t1_events[0]["total"], json!(3));
    assert_eq!(o.thread_read["total"], json!(3));
    assert_eq!(o.thread_read["truncated"], json!(false));
    assert_eq!(o.thread_read["events"][1]["label"], json!("AgentA"));
    let t4_events = parse_rows(&o.t4_events);
    assert_eq!(t4_events[0]["clipped"], json!(true));
    assert_eq!(t4_events[0]["content"].as_str().map(str::len), Some(12_000));
    let t5_events = parse_rows(&o.t5_events);
    assert_eq!(t5_events.len(), 200);
    assert_eq!(t5_events[0]["total"], json!(201));
    assert_eq!(t5_events[199]["id"], json!(format!("05{:062x}", 200)), "oldest first, newest last");

    // -- members ---------------------------------------------------------------------------------------
    let roles: Vec<&str> = o.members.iter().map(|m| m.1.as_str()).collect();
    assert_eq!(roles, vec!["owner", "admin", "bot", "member"], "owners first; the removed member is excluded");
    assert_eq!(o.members[0].0, OWNER);
    assert_eq!(o.members[1].2.as_deref(), Some("2026-09-03 00:00:00.123456+00"));
    assert_eq!(o.members[0].2.as_deref(), Some("2026-09-06 00:00:00+00"));
    assert_eq!(
        o.member_json[2],
        json!({"pubkey": AGENT, "role": "bot", "label": "AgentA", "joinedAt": "2026-09-04 00:00:00+00"})
    );
    assert_eq!(o.member_json[0]["label"], json!("Owner"));
    assert_eq!(o.member_json[3]["label"], json!(null));

    // -- profile labels ------------------------------------------------------------------------------------
    assert_eq!(o.profile_labels.get(AGENT).map(String::as_str), Some("AgentA"), "latest live profile wins");
    assert!(!o.profile_labels.contains_key(AGENT2), "malformed profile is ignored");

    // -- input validation happens before any SQL ---------------------------------------------------------
    assert_eq!(o.bad_inputs.0, "invalid uuid");
    assert!(o.bad_inputs.1.contains("must be 64 hex"));
}

#[tokio::test]
async fn the_connection_is_read_only_even_outside_a_read_helper() {
    let Some(url) = database_url() else {
        eprintln!("DATABASE_URL not set: skipping the schema integration test");
        return;
    };
    let relay = PgRelay::connect(&url, &Uuid::new_v4().to_string(), OWNER).await.expect("connect");
    let row = sqlx::query("SHOW default_transaction_read_only").fetch_one(relay.pool()).await.expect("show");
    assert_eq!(row.get::<String, _>(0), "on");
    let tz = sqlx::query("SHOW TimeZone").fetch_one(relay.pool()).await.expect("show");
    assert_eq!(tz.get::<String, _>(0), "UTC");
    // A community with no rows yields empty results, not errors.
    let rows = relay.triage_rows().await.expect("rows");
    assert!(rows.facts.is_empty() && rows.empty_channels.is_empty());
}

#[tokio::test]
async fn working_reactions_follow_exact_threads_and_readable_bot_memberships() {
    let Some(url) = database_url() else { return };
    let pool = PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap();
    let seed = Seed::new(pool.clone()).await;
    let channel = seed.channel("work", "stream", "open", "2026-09-01T00:00:00Z", false, false).await;
    let private = seed.channel("private", "stream", "private", "2026-09-01T00:00:00Z", false, false).await;
    seed.member(channel, AGENT, "bot", "2026-09-01T00:00:00Z", false).await;
    seed.member(channel, STRANGER, "member", "2026-09-01T00:00:00Z", false).await;
    seed.member(private, AGENT, "bot", "2026-09-01T00:00:00Z", false).await;
    let root = hid(90, 1);
    let reply = hid(90, 2);
    let hidden = hid(90, 3);
    let created = "2026-09-01T00:00:00Z";
    seed.post(channel, &root, OWNER, created, json!([]), "old thread", None).await;
    seed.post(channel, &reply, OWNER, "2026-09-01T01:00:00Z", json!([]), "reply", Some((&root, created))).await;
    seed.post(private, &hidden, OWNER, created, json!([]), "hidden", None).await;
    for (event, stamp, pubkey, emoji, age) in [
        (&root, created, AGENT, "💬", "0 seconds"),
        (&reply, "2026-09-01T01:00:00Z", AGENT, "💬", "0 seconds"),
        (&root, created, STRANGER, "💬", "0 seconds"),
        (&hidden, created, AGENT, "💬", "0 seconds"),
        (&root, created, AGENT2, "💬", "2 hours"),
        (&root, created, AGENT, "+", "0 seconds"),
    ] {
        sqlx::query("INSERT INTO reactions (community_id,event_id,event_created_at,pubkey,emoji,created_at) VALUES ($1,decode($2,'hex'),$3,decode($4,'hex'),$5,now()-$6::interval)")
            .bind(seed.community).bind(event).bind(at(stamp)).bind(pubkey).bind(emoji).bind(age)
            .execute(&pool).await.unwrap();
    }
    let relay = PgRelay::new(pool.clone(), &seed.community.to_string(), OWNER).unwrap();
    let versions = relay.change_rows().await.unwrap();
    assert_eq!(versions.len(), 1, "private channels the owner cannot read are excluded");
    assert_eq!(serde_json::from_str::<Value>(&versions[0]).unwrap()["count"], json!(2));
    seed.post(channel, &hid(90, 4), OWNER, "2026-09-01T02:00:00Z", json!([]), "new reply", Some((&root, created)))
        .await;
    let changed = relay.change_rows().await.unwrap();
    assert_ne!(changed, versions, "a reply changes the lightweight version");
    let rows = relay.working_rows().await.unwrap();
    let entries = hive_api::working::entries_from_rows(&rows, hive_api::jstime::now_ms());
    let result = entries.iter().map(|e| (&e.channel_id, &e.root_id, &e.pubkey)).collect::<Vec<_>>();
    assert_eq!(result, vec![(&channel.to_string(), &root, &AGENT.to_string())]);
    sqlx::query("UPDATE reactions SET removed_at=now() WHERE community_id=$1")
        .bind(seed.community)
        .execute(&pool)
        .await
        .unwrap();
    assert!(relay.working_rows().await.unwrap().is_empty());
    seed.cleanup().await;
}

#[tokio::test]
async fn recipient_uses_count_recent_owner_messages_per_tagged_pubkey() {
    let Some(url) = database_url() else { return };
    let pool = PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap();
    let seed = Seed::new(pool.clone()).await;
    let channel = seed.channel("work", "stream", "open", "2026-09-01T00:00:00Z", false, false).await;
    let ago = |days: i64| (Utc::now() - chrono::Duration::days(days)).to_rfc3339();
    let (recent, older, stale) = (ago(1), ago(2), ago(60));
    let p = |keys: &[&str]| json!(keys.iter().map(|k| json!(["p", k])).collect::<Vec<_>>());
    seed.post(channel, &hid(95, 1), OWNER, &recent, p(&[AGENT, AGENT2]), "both", None).await;
    seed.post(
        channel,
        &hid(95, 2),
        OWNER,
        &older,
        json!([["p", AGENT.to_uppercase()], ["p", AGENT], ["p", OWNER]]),
        "dup",
        None,
    )
    .await;
    seed.post(channel, &hid(95, 3), OWNER, &stale, p(&[AGENT2]), "too old", None).await;
    seed.post(channel, &hid(95, 4), STRANGER, &recent, p(&[AGENT2]), "not the owner", None).await;
    let relay = PgRelay::new(pool.clone(), &seed.community.to_string(), OWNER).unwrap();
    let rows = relay.recipient_use_rows().await;
    seed.cleanup().await;
    let uses = hive_api::agent_tiles::uses_from_rows(&rows.unwrap());
    assert_eq!(uses.get(AGENT), Some(&2), "one count per message, any case");
    assert_eq!(uses.get(AGENT2), Some(&1), "old and other people's messages do not count");
    assert!(!uses.contains_key(OWNER));
}

#[tokio::test]
async fn working_reactions_include_dm_agents_but_not_the_owner() {
    let Some(url) = database_url() else { return };
    let pool = PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap();
    let seed = Seed::new(pool.clone()).await;
    let dm = seed.channel("dm", "dm", "private", "2026-09-01T00:00:00Z", false, false).await;
    seed.member(dm, OWNER, "member", "2026-09-01T00:00:00Z", false).await;
    seed.member(dm, AGENT, "member", "2026-09-01T00:00:00Z", false).await;
    let root = hid(91, 1);
    let created = "2026-09-01T00:00:00Z";
    seed.post(dm, &root, OWNER, created, json!([]), "hello", None).await;
    for pubkey in [AGENT, OWNER, STRANGER] {
        sqlx::query("INSERT INTO reactions (community_id,event_id,event_created_at,pubkey,emoji,created_at) VALUES ($1,decode($2,'hex'),$3,decode($4,'hex'),'💬',now())")
            .bind(seed.community).bind(&root).bind(at(created)).bind(pubkey)
            .execute(&pool).await.unwrap();
    }
    let relay = PgRelay::new(pool.clone(), &seed.community.to_string(), OWNER).unwrap();
    let rows = relay.working_rows().await.unwrap();
    let entries = hive_api::working::entries_from_rows(&rows, hive_api::jstime::now_ms());
    let result = entries.iter().map(|e| (&e.channel_id, &e.root_id, &e.pubkey)).collect::<Vec<_>>();
    assert_eq!(result, vec![(&dm.to_string(), &root, &AGENT.to_string())]);
    seed.cleanup().await;
}

#[tokio::test]
async fn unanswered_root_is_visible_readable_and_live_before_any_reply() {
    let Some(url) = database_url() else { return };
    let pool = PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap();
    let seed = Seed::new(pool.clone()).await;
    let channel = seed.channel("new thread", "stream", "open", "2026-09-01T00:00:00Z", false, false).await;
    seed.member(channel, AGENT, "bot", "2026-09-01T00:00:00Z", false).await;
    let relay = PgRelay::new(pool.clone(), &seed.community.to_string(), OWNER).unwrap();
    let empty_version = relay.change_rows().await.unwrap();
    let root = hid(91, 1);
    let created = "2026-10-07T09:00:00Z";
    let hash = "d".repeat(64);
    // The relay does not create thread_metadata for this initial owner post.
    seed.event(
        Some(channel),
        &root,
        OWNER,
        created,
        9,
        json!([["p", AGENT], ["imeta", format!("x {hash}")]]),
        "Please check this",
        false,
    )
    .await;
    let initial_version = relay.change_rows().await.unwrap();
    let facts = relay.triage_rows().await.unwrap();
    let events = relay.thread_event_rows(&root).await.unwrap();
    let versions = relay.thread_version_rows(std::slice::from_ref(&root)).await.unwrap();
    let labels = std::collections::BTreeMap::new();
    let typed = facts_from_rows(&facts.facts, &labels, OWNER);
    let payload = hive_api::triage::derive::build_triage(
        &typed,
        &[],
        &hive_api::triage::model::TriageMarks::default(),
        &labels,
        at(created).timestamp_millis() + 1000,
        0,
    );
    let referenced = relay.thread_references_blob(&root, &hash).await.unwrap();
    assert!(!relay.thread_references_drive_file(&root, "1AbCdEfGhIjKlMnOpQrStUvWxYz012345").await.unwrap());
    assert!(relay.thread_references_drive_file(&root, "1AbCdEfGhIjKlMnOpQr'--").await.is_err());
    sqlx::query("INSERT INTO reactions (community_id,event_id,event_created_at,pubkey,emoji,created_at) VALUES ($1,decode($2,'hex'),$3,decode($4,'hex'),'💬',now())")
        .bind(seed.community).bind(&root).bind(at(created)).bind(AGENT).execute(&pool).await.unwrap();
    let working = relay.working_rows().await.unwrap();
    // A reply adds the root stub; neither the root nor the reply may be counted twice.
    seed.thread(channel, &root, created, None).await;
    seed.post(
        channel,
        &hid(91, 2),
        AGENT,
        "2026-10-07T09:00:01Z",
        json!([["p", OWNER]]),
        "Checking",
        Some((&root, created)),
    )
    .await;
    let replied = relay.triage_rows().await.unwrap();
    let replied_events = relay.thread_event_rows(&root).await.unwrap();
    let replied_version = relay.change_rows().await.unwrap();
    seed.cleanup().await;
    assert_ne!(initial_version, empty_version, "The first post must wake the change feed.");
    assert_eq!(parse_rows(&initial_version)[0]["count"], json!(1));
    assert_eq!(facts.facts.len(), 1);
    let fact = parse_rows(&facts.facts).remove(0);
    assert_eq!(fact["rootId"], json!(root));
    assert_eq!(fact["count"], json!(1));
    assert_eq!(payload.threads.len(), 1);
    assert_eq!(payload.threads[0].status, hive_api::triage::model::TriageStatus::InFlight);
    assert_eq!(events.len(), 1, "The new cell must open its initial message.");
    assert_eq!(parse_rows(&versions)[0]["n"], json!(1));
    assert!(referenced, "Attachments on the initial message remain authorized.");
    assert_eq!(parse_rows(&working)[0]["rootId"], json!(root));
    assert_eq!(parse_rows(&replied.facts)[0]["count"], json!(2));
    assert_eq!(replied_events.len(), 2);
    assert_eq!(parse_rows(&replied_version)[0]["count"], json!(2));
}

#[tokio::test]
async fn search_returns_the_thread_root_and_skips_unreadable_channels() {
    let Some(url) = database_url() else { return };
    let pool = PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap();
    let seed = Seed::new(pool.clone()).await;
    let created = "2026-09-01T00:00:00Z";
    let open = seed.channel("open", "stream", "open", created, false, false).await;
    let hidden = seed.channel("hidden", "stream", "private", created, false, false).await;
    let mine = seed.channel("mine", "dm", "private", created, false, false).await;
    seed.member(mine, OWNER, "member", created, false).await;
    let root = hid(94, 2);
    seed.post(open, &root, OWNER, created, json!([]), "yellowfin yellowfin report", None).await; // ranks higher, but older
    let long_body = format!("{}yellowfin {}", "word ".repeat(160), "tail ".repeat(60));
    assert_eq!(long_body.chars().position(|c| c == 'y'), Some(800));
    seed.post(open, &hid(94, 3), AGENT, "2026-09-01T00:00:01Z", json!([]), &long_body, Some((&root, created))).await;
    seed.post(hidden, &hid(94, 1), STRANGER, created, json!([]), "secretword banana", None).await;
    seed.post(mine, &hid(94, 5), OWNER, created, json!([]), "yellowfin dm", None).await;
    seed.event(Some(open), &hid(94, 4), OWNER, created, 9, json!([]), "yellowfin deleted", true).await;
    let relay = PgRelay::new(pool, &seed.community.to_string(), OWNER).unwrap();
    let mut config = Config::for_tests(std::env::temp_dir().join(format!("hive-search-{}", seed.community)));
    config.community_id = seed.community.to_string();
    config.owner_pubkey = OWNER.to_string();
    let hits = search_messages(&relay, &config, "yellowfin", None).await.unwrap();
    let scoped = search_messages(&relay, &config, "yellowfin", Some(&root)).await.unwrap();
    let secret = search_messages(&relay, &config, "secretword", None).await.unwrap();
    seed.cleanup().await;
    assert_eq!(hits.len(), 3, "open thread and the member DM, not the stranger channel or a deleted post");
    assert!(hits.iter().any(|hit| hit.event_id == root && hit.root_id == root));
    assert!(hits.iter().any(|hit| hit.event_id == hid(94, 3) && hit.root_id == root));
    assert!(hits.iter().any(|hit| hit.event_id == hid(94, 5)));
    assert_eq!(hits[0].event_id, hid(94, 3), "newest match first, not best rank");
    assert!(hits[0].snippet.contains("yellowfin"), "char-800 match must appear in snippet: {}", hits[0].snippet);
    assert!(scoped.len() == 2 && scoped.iter().all(|hit| hit.root_id == root));
    assert!(secret.is_empty());
}

#[tokio::test]
async fn thread_focus_includes_an_event_older_than_the_newest_page() {
    let Some(url) = database_url() else { return };
    let pool = PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap();
    let seed = Seed::new(pool.clone()).await;
    let created = "2026-01-01T00:00:00Z";
    let channel = seed.channel("long", "stream", "open", created, false, false).await;
    let root = hid(93, 1);
    seed.post(channel, &root, OWNER, created, json!([]), "oldest", None).await;
    for n in 2..=201 {
        let when = (at(created) + chrono::Duration::seconds(i64::from(n))).to_rfc3339();
        seed.post(channel, &hid(93, n), AGENT, &when, json!([]), &format!("note {n}"), Some((&root, created))).await;
    }
    let relay = PgRelay::new(pool, &seed.community.to_string(), OWNER).unwrap();
    let mut config = Config::for_tests(std::env::temp_dir().join(format!("hive-focus-{}", seed.community)));
    config.community_id = seed.community.to_string();
    config.owner_pubkey = OWNER.to_string();
    let request = hid(93, 2);
    let approval = hid(93, 3);
    sqlx::query(
        "UPDATE thread_metadata SET parent_event_id = decode($1, 'hex')
         WHERE community_id = $2 AND event_id = decode($3, 'hex')",
    )
    .bind(&request)
    .bind(seed.community)
    .bind(&approval)
    .execute(&seed.pool)
    .await
    .unwrap();
    let around = load_thread_events(&relay, &config, &root, Some(&root)).await.unwrap();
    let newest = load_thread_events(&relay, &config, &root, Some(&hid(93, 201))).await.unwrap();
    let plain = load_thread_events(&relay, &config, &root, None).await.unwrap();
    seed.cleanup().await;
    for read in [&around, &newest, &plain] {
        assert_eq!(read.owner_pubkey, OWNER);
        let reply = read.events.iter().find(|event| event.id == approval).unwrap();
        assert_eq!(reply.reply_to.as_deref(), Some(request.as_str()));
        let wire = serde_json::to_value(read).unwrap();
        assert_eq!(wire["ownerPubkey"], OWNER);
        let event = wire["events"].as_array().unwrap().iter().find(|event| event["id"] == approval).unwrap();
        assert_eq!(event["replyTo"], request.as_str());
    }
    assert!(around.anchored, "an old hit is not the newest page");
    assert!(around.events.iter().any(|event| event.id == root));
    assert!(!around.events.iter().any(|event| event.id == hid(93, 201)));
    assert!(!newest.anchored);
    assert!(newest.events.iter().any(|event| event.id == hid(93, 201)));
    assert!(!newest.events.iter().any(|event| event.id == root));
    assert_eq!(newest.events.len(), 200);
}

#[tokio::test]
async fn canvas_is_the_latest_live_kind_40100_of_a_readable_channel() {
    let Some(url) = database_url() else { return };
    let pool = PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap();
    let seed = Seed::new(pool.clone()).await;
    let created = "2026-09-01T00:00:00Z";
    let open = seed.channel("open", "stream", "open", created, false, false).await;
    let private = seed.channel("private", "stream", "private", created, false, false).await;
    let mine = seed.channel("mine", "stream", "private", created, true, false).await;
    let gone = seed.channel("gone", "stream", "open", created, false, true).await;
    let bare = seed.channel("bare", "stream", "open", created, false, false).await;
    seed.member(mine, OWNER, "owner", created, false).await;
    let h = |c: Uuid| json!([["h", c.to_string()]]);
    seed.event(Some(open), &hid(95, 1), AGENT, "2026-09-02T00:00:00Z", 40100, h(open), "old plan", false).await;
    seed.event(Some(open), &hid(95, 2), AGENT, "2026-09-03T00:00:00Z", 40100, h(open), "new plan", false).await;
    seed.event(Some(open), &hid(95, 3), AGENT, "2026-09-04T00:00:00Z", 40100, h(open), "deleted plan", true).await;
    seed.event(Some(private), &hid(95, 4), AGENT, created, 40100, h(private), "secret", false).await;
    seed.event(Some(mine), &hid(95, 5), OWNER, created, 40100, h(mine), "archived but mine", false).await;
    seed.event(Some(gone), &hid(95, 6), OWNER, created, 40100, h(gone), "gone", false).await;
    let relay = PgRelay::new(pool, &seed.community.to_string(), OWNER).unwrap();
    let read = |c: Uuid| {
        let relay = relay.clone();
        async move { hive_api::db::load::load_channel_canvas(&relay, &c.to_string()).await.unwrap() }
    };
    let (open_c, private_c, mine_c, gone_c, bare_c) =
        (read(open).await, read(private).await, read(mine).await, read(gone).await, read(bare).await);
    let missing = read(Uuid::new_v4()).await;
    seed.cleanup().await;
    let open_c = open_c.expect("open canvas");
    assert_eq!(open_c.content.as_deref(), Some("new plan"));
    assert!(
        open_c.updated_at.as_deref().is_some_and(|t| t.starts_with("2026-09-03T00:00:00")),
        "{:?}",
        open_c.updated_at
    );
    assert_eq!(private_c, None, "a private channel the owner is not in");
    assert_eq!(mine_c.and_then(|c| c.content).as_deref(), Some("archived but mine"));
    assert_eq!(gone_c, None, "deleted channel");
    assert_eq!(bare_c.map(|c| (c.content, c.updated_at)), Some((None, None)));
    assert_eq!(missing, None);
}

#[tokio::test]
async fn reactions_cover_the_whole_thread_in_readable_channels_only() {
    let Some(url) = database_url() else { return };
    let pool = PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap();
    let seed = Seed::new(pool.clone()).await;
    let created = "2026-09-01T00:00:00Z";
    let later = "2026-09-01T01:00:00Z";
    let open = seed.channel("open", "stream", "open", created, false, false).await;
    let private = seed.channel("private", "stream", "private", created, false, false).await;
    let (root, reply, other, hidden) = (hid(96, 1), hid(96, 2), hid(96, 3), hid(96, 4));
    seed.post(open, &root, OWNER, created, json!([]), "root", None).await;
    seed.post(open, &reply, AGENT, later, json!([]), "reply", Some((&root, created))).await;
    seed.post(open, &other, OWNER, created, json!([]), "other thread", None).await;
    seed.post(private, &hidden, STRANGER, created, json!([]), "hidden", None).await;
    for (event, stamp, pubkey, emoji, source, removed) in [
        (&root, created, AGENT, "👍", Some(hid(97, 1)), false),
        (&reply, later, OWNER, "🎉", Some(hid(97, 2)), false),
        (&reply, later, AGENT2, "+", None, false),
        (&root, created, STRANGER, "👎", Some(hid(97, 3)), true),
        (&other, created, AGENT, "👍", Some(hid(97, 4)), false),
        (&hidden, created, AGENT, "👍", Some(hid(97, 5)), false),
    ] {
        sqlx::query("INSERT INTO reactions (community_id,event_id,event_created_at,pubkey,emoji,reaction_event_id,removed_at) VALUES ($1,decode($2,'hex'),$3,decode($4,'hex'),$5,decode($6,'hex'),CASE WHEN $7 THEN now() END)")
            .bind(seed.community).bind(event).bind(at(stamp)).bind(pubkey).bind(emoji).bind(source).bind(removed)
            .execute(&pool).await.unwrap();
    }
    let relay = PgRelay::new(pool, &seed.community.to_string(), OWNER).unwrap();
    let thread = hive_api::db::load::load_thread_reactions(&relay, &root).await.unwrap();
    let private_thread = hive_api::db::load::load_thread_reactions(&relay, &hidden).await.unwrap();
    let capped = relay.reaction_rows(&root, 1).await.unwrap();
    seed.cleanup().await;
    let mut got: Vec<(String, String, String, Option<String>)> =
        thread.items.into_iter().map(|r| (r.event_id, r.pubkey, r.emoji, r.reaction_event_id)).collect();
    got.sort();
    let mut want = vec![
        (root.clone(), AGENT.to_string(), "👍".to_string(), Some(hid(97, 1))),
        (reply.clone(), OWNER.to_string(), "🎉".to_string(), Some(hid(97, 2))),
        (reply.clone(), AGENT2.to_string(), "+".to_string(), None),
    ];
    want.sort();
    assert_eq!(got, want);
    assert!(!thread.truncated);
    assert!(private_thread.items.is_empty());
    assert_eq!(capped.len(), 1, "the relay applies the limit");
}

#[tokio::test]
async fn people_and_dm_lookup_read_relay_members_and_the_participant_hash() {
    let Some(url) = database_url() else { return };
    let pool = PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap();
    let seed = Seed::new(pool.clone()).await;
    for (pubkey, role) in [(OWNER, "owner"), (AGENT, "member"), (STRANGER, "admin")] {
        sqlx::query("INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, $3)")
            .bind(seed.community)
            .bind(pubkey)
            .bind(role)
            .execute(&pool)
            .await
            .unwrap();
    }
    let created = "2026-09-01T00:00:00Z";
    let hash_of = |keys: &[&str]| {
        hive_api::db::load::dm_participant_hash(&keys.iter().map(|k| (*k).to_string()).collect::<Vec<_>>()).unwrap()
    };
    let set_hash = |channel: Uuid, keys: &[&str]| {
        let pool = pool.clone();
        let hash = hash_of(keys);
        async move {
            sqlx::query("UPDATE channels SET participant_hash = decode($2, 'hex') WHERE id = $1")
                .bind(channel)
                .bind(hash)
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    let pair = seed.channel("dm", "dm", "private", created, false, false).await;
    let trio = seed.channel("dm", "dm", "private", created, false, false).await;
    let deleted = seed.channel("dm", "dm", "private", created, false, true).await;
    let stream = seed.channel("project", "stream", "private", created, false, false).await;
    set_hash(pair, &[OWNER, AGENT]).await;
    set_hash(trio, &[AGENT2, OWNER, AGENT]).await;
    set_hash(deleted, &[OWNER, STRANGER]).await;
    set_hash(stream, &[OWNER, AGENT2]).await;
    for (channel, pubkey) in [(pair, OWNER), (pair, AGENT), (trio, OWNER), (trio, AGENT), (trio, AGENT2)] {
        seed.member(channel, pubkey, "member", created, false).await;
    }
    sqlx::query("UPDATE channel_members SET hidden_at = now() WHERE channel_id = $1 AND pubkey = decode($2, 'hex')")
        .bind(trio)
        .bind(OWNER)
        .execute(&pool)
        .await
        .unwrap();
    let relay = PgRelay::new(pool.clone(), &seed.community.to_string(), OWNER).unwrap();
    let members = relay.relay_member_rows().await.unwrap();
    let dm = |others: &[&str]| {
        let relay = relay.clone();
        let mut all = vec![OWNER.to_string()];
        all.extend(others.iter().map(|o| (*o).to_string()));
        async move { hive_api::db::load::find_dm(&relay, &all).await.unwrap() }
    };
    let (with_agent, with_both, with_stranger, with_agent2) =
        (dm(&[AGENT]).await, dm(&[AGENT, AGENT2]).await, dm(&[STRANGER]).await, dm(&[AGENT2]).await);
    seed.cleanup().await;
    let roles: Vec<(String, String)> = members
        .iter()
        .map(|row| {
            let v: Value = serde_json::from_str(row).unwrap();
            (v["pubkey"].as_str().unwrap().to_string(), v["role"].as_str().unwrap().to_string())
        })
        .collect();
    assert_eq!(
        roles,
        vec![
            (OWNER.to_string(), "owner".to_string()),
            (STRANGER.to_string(), "admin".to_string()),
            (AGENT.to_string(), "member".to_string())
        ]
    );
    let found = |lookup: hive_api::db::load::DmLookup| (lookup.channel_id, lookup.hidden);
    assert_eq!(found(with_agent), (Some(pair.to_string()), false), "exact pair, not the trio");
    assert_eq!(found(with_both), (Some(trio.to_string()), true), "the owner hid it");
    assert_eq!(found(with_stranger), (None, false), "a deleted DM is skipped");
    assert_eq!(found(with_agent2), (None, false), "a stream channel is not a DM");
}

#[tokio::test]
async fn title_access_names_the_channel_and_the_callers_membership() {
    let Some(url) = database_url() else { return };
    let pool = PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap();
    let seed = Seed::new(pool.clone()).await;
    sqlx::query("INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'member')")
        .bind(seed.community)
        .bind(AGENT)
        .execute(&pool)
        .await
        .unwrap();
    let created = "2026-09-01T00:00:00Z";
    let open = seed.channel("open", "stream", "open", created, false, false).await;
    let hidden = seed.channel("hidden", "stream", "private", created, false, false).await;
    let joined = seed.channel("joined", "forum", "private", created, false, false).await;
    let dm = seed.channel("dm", "dm", "private", created, false, false).await;
    let gone = seed.channel("gone", "stream", "private", created, false, true).await;
    seed.member(joined, AGENT, "member", created, false).await;
    seed.member(dm, AGENT, "member", created, false).await;
    seed.member(hidden, OWNER, "owner", created, false).await;
    let (open_root, hidden_root, joined_root, dm_root, gone_root) =
        (hid(11, 1), hid(11, 2), hid(11, 3), hid(11, 4), hid(11, 5));
    for (channel, id) in
        [(&open, &open_root), (&hidden, &hidden_root), (&joined, &joined_root), (&dm, &dm_root), (&gone, &gone_root)]
    {
        seed.post(*channel, id, OWNER, created, json!([]), "hello", None).await;
    }
    let relay = PgRelay::new(pool, &seed.community.to_string(), OWNER).unwrap();
    let rows = hive_api::db::load::load_title_access(
        &relay,
        AGENT,
        &[open_root.clone(), hidden_root.clone(), joined_root.clone(), dm_root.clone(), gone_root.clone(), hid(11, 9)],
    )
    .await
    .unwrap();
    seed.cleanup().await;
    let row = |id: &str| rows.iter().find(|row| row.root_id == id).expect(id);
    let open_row = row(&open_root);
    assert_eq!(open_row.channel_id, open.to_string());
    assert_eq!(open_row.visibility, "open");
    assert!(open_row.relay_member);
    assert!(!open_row.member);
    assert!(!row(&hidden_root).member);
    assert_eq!(row(&hidden_root).visibility, "private");
    assert!(row(&joined_root).member);
    assert_eq!(row(&dm_root).channel_type, "dm");
    assert!(row(&dm_root).member);
    assert!(rows.iter().all(|row| row.root_id != gone_root && row.root_id != hid(11, 9)));
}

/// A newer reply in an open channel must not move a private or DM root into
/// that open channel. The caller here is only a relay member, so those titles
/// must stay hidden.
#[tokio::test]
async fn title_access_does_not_follow_a_reply_into_another_channel() {
    let Some(url) = database_url() else { return };
    let pool = PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap();
    let seed = Seed::new(pool.clone()).await;
    sqlx::query("INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'member')")
        .bind(seed.community)
        .bind(AGENT)
        .execute(&pool)
        .await
        .unwrap();
    let root_at = "2026-09-01T00:00:00Z";
    let reply_at = "2026-10-02T00:00:00Z";
    let private = seed.channel("hidden", "stream", "private", root_at, false, false).await;
    let dm = seed.channel("dm", "dm", "private", root_at, false, false).await;
    let open = seed.channel("open", "stream", "open", root_at, false, false).await;
    seed.member(private, OWNER, "owner", root_at, false).await;
    seed.member(dm, OWNER, "member", root_at, false).await;
    let private_root = hid(12, 1);
    let dm_root = hid(12, 2);
    let open_root = hid(12, 3);
    seed.post(private, &private_root, OWNER, root_at, json!([]), "private root", None).await;
    seed.post(dm, &dm_root, OWNER, root_at, json!([]), "dm root", None).await;
    seed.post(open, &open_root, OWNER, root_at, json!([]), "open root", None).await;
    seed.post(
        open,
        &hid(12, 4),
        AGENT,
        reply_at,
        json!([]),
        "reply about the private thread",
        Some((&private_root, root_at)),
    )
    .await;
    seed.post(open, &hid(12, 5), AGENT, reply_at, json!([]), "reply about the dm", Some((&dm_root, root_at))).await;
    let relay = PgRelay::new(pool, &seed.community.to_string(), OWNER).unwrap();
    let rows = hive_api::db::load::load_title_access(
        &relay,
        AGENT,
        &[private_root.clone(), dm_root.clone(), open_root.clone()],
    )
    .await
    .unwrap();
    seed.cleanup().await;
    let row = |id: &str| rows.iter().find(|row| row.root_id == id).unwrap_or_else(|| panic!("missing {id}"));
    assert_eq!(row(&private_root).channel_id, private.to_string(), "private root stays in its channel");
    assert_eq!(row(&private_root).visibility, "private");
    assert!(!row(&private_root).member);
    assert_eq!(row(&dm_root).channel_id, dm.to_string(), "DM root stays in its channel");
    assert_eq!(row(&dm_root).channel_type, "dm");
    assert!(!row(&dm_root).member);
    assert_eq!(row(&open_root).channel_id, open.to_string());
    assert_eq!(row(&open_root).visibility, "open");
    let mut saved = std::collections::BTreeMap::new();
    saved.insert(private_root.clone(), "Secret".into());
    saved.insert(dm_root.clone(), "Whisper".into());
    saved.insert(open_root.clone(), "Public".into());
    let visible = hive_api::title_access::visible_titles(
        &[private_root.clone(), dm_root.clone(), open_root.clone()],
        &saved,
        &rows,
    );
    assert!(!visible.contains_key(&private_root), "relay member must not see the private title");
    assert!(!visible.contains_key(&dm_root), "relay member must not see the DM title");
    assert_eq!(visible[&open_root].title, "Public");
    assert_eq!(visible[&open_root].channel_id, open.to_string());
}

#[tokio::test]
async fn thread_reads_skip_channels_the_owner_cannot_read() {
    let Some(url) = database_url() else { return };
    let pool = PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap();
    let seed = Seed::new(pool.clone()).await;
    let created = "2026-09-01T00:00:00Z";
    let open = seed.channel("open", "stream", "open", created, false, false).await;
    let mine = seed.channel("mine", "stream", "private", created, false, false).await;
    let hidden = seed.channel("hidden", "stream", "private", created, false, false).await;
    let removed = seed.channel("removed", "stream", "private", created, false, false).await;
    let dm_hidden = seed.channel("DM", "dm", "private", created, false, false).await;
    let deleted = seed.channel("gone", "stream", "open", created, false, true).await;
    seed.member(mine, OWNER, "owner", created, false).await;
    seed.member(hidden, STRANGER, "owner", created, false).await;
    seed.member(removed, OWNER, "member", created, true).await;
    seed.member(dm_hidden, STRANGER, "member", created, false).await;
    seed.member(dm_hidden, AGENT, "member", created, false).await;
    seed.member(open, OWNER, "owner", created, false).await;
    seed.member(hidden, AGENT, "bot", created, false).await;
    let open_root = hid(13, 1);
    let mine_root = hid(13, 2);
    let hidden_root = hid(13, 3);
    let removed_root = hid(13, 4);
    let dm_root = hid(13, 5);
    let deleted_root = hid(13, 6);
    let hash = "e".repeat(64);
    seed.post(open, &open_root, OWNER, created, json!([]), "open thread", None).await;
    let mine_body = format!("mine {hash}");
    seed.post(mine, &mine_root, OWNER, created, json!([]), &mine_body, None).await;
    seed.post(hidden, &hidden_root, STRANGER, created, json!([["imeta", format!("x {hash}")]]), "secretword", None)
        .await;
    seed.post(removed, &removed_root, STRANGER, created, json!([]), "removed thread", None).await;
    seed.post(dm_hidden, &dm_root, STRANGER, created, json!([]), "private dm", None).await;
    seed.post(deleted, &deleted_root, OWNER, created, json!([]), "deleted channel", None).await;
    let relay = PgRelay::new(pool, &seed.community.to_string(), OWNER).unwrap();
    let facts = parse_rows(&relay.triage_rows().await.unwrap().facts);
    let roots: Vec<String> = facts.iter().filter_map(|row| row["rootId"].as_str().map(str::to_string)).collect();
    let versions = relay
        .thread_version_rows(&[
            open_root.clone(),
            mine_root.clone(),
            hidden_root.clone(),
            removed_root.clone(),
            dm_root.clone(),
            deleted_root.clone(),
        ])
        .await
        .unwrap();
    let version_roots: Vec<String> =
        parse_rows(&versions).iter().filter_map(|row| row["root"].as_str().map(str::to_string)).collect();
    let open_events = relay.thread_event_rows(&open_root).await.unwrap();
    let mine_events = relay.thread_event_rows(&mine_root).await.unwrap();
    let hidden_events = relay.thread_event_rows(&hidden_root).await.unwrap();
    let hidden_focus = relay.thread_focus_rows(&hidden_root, &hidden_root).await.unwrap();
    let removed_events = relay.thread_event_rows(&removed_root).await.unwrap();
    let dm_events = relay.thread_event_rows(&dm_root).await.unwrap();
    let deleted_events = relay.thread_event_rows(&deleted_root).await.unwrap();
    let hidden_members = relay.member_rows(&hidden.to_string()).await.unwrap();
    let open_members = relay.member_rows(&open.to_string()).await.unwrap();
    let hidden_blob = relay.thread_references_blob(&hidden_root, &hash).await.unwrap();
    let mine_blob = relay.thread_references_blob(&mine_root, &hash).await.unwrap();
    seed.cleanup().await;

    assert!(roots.contains(&open_root), "open threads stay in triage");
    assert!(roots.contains(&mine_root), "a private channel the owner belongs to stays in triage");
    assert!(!roots.contains(&hidden_root), "a private channel the owner is not in");
    assert!(!roots.contains(&removed_root), "a private channel the owner was removed from");
    assert!(!roots.contains(&dm_root), "a DM the owner is not in");
    assert!(!roots.contains(&deleted_root), "a deleted channel");
    let mut version_roots = version_roots;
    version_roots.sort();
    let mut readable_roots = vec![open_root.clone(), mine_root.clone()];
    readable_roots.sort();
    assert_eq!(version_roots, readable_roots);
    assert_eq!(open_events.len(), 1);
    assert_eq!(mine_events.len(), 1);
    assert!(hidden_events.is_empty());
    assert!(hidden_focus.is_empty());
    assert!(removed_events.is_empty());
    assert!(dm_events.is_empty());
    assert!(deleted_events.is_empty());
    assert!(hidden_members.is_empty(), "member list of an unreadable channel");
    assert_eq!(open_members.len(), 1);
    assert!(!hidden_blob, "media in an unreadable thread is not authorized");
    assert!(mine_blob, "media in a readable private thread stays authorized");
}
