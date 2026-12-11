//! Title-access regression against Postgres, without the relay's migrations.
//!
//! `tests/schema.rs` runs the same case when `DATABASE_URL` points at a
//! database migrated with buzz-relay. This file builds the tables it needs, so
//! CI can run it on an empty Postgres. Without `DATABASE_URL` it does nothing.

use std::collections::BTreeMap;

use hive_api::db::load::load_title_access;
use hive_api::db::pg::PgRelay;
use hive_api::title_access::visible_titles;
use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

const AGENT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OWNER: &str = "7777777777777777777777777777777777777777777777777777777777777777";

fn database_url() -> Option<String> {
    std::env::var("DATABASE_URL").ok().filter(|url| !url.trim().is_empty())
}

fn hid(n: u32) -> String {
    format!("ab{n:062x}")
}

fn stamp(text: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(text).expect("timestamp").with_timezone(&chrono::Utc)
}

async fn bootstrap(pool: &PgPool, schema: &str) {
    let ddl = format!(
        r#"
        CREATE SCHEMA {schema};
        CREATE TABLE {schema}.channels (
            id uuid PRIMARY KEY,
            community_id uuid NOT NULL,
            channel_type text NOT NULL,
            visibility text NOT NULL,
            deleted_at timestamptz
        );
        CREATE TABLE {schema}.channel_members (
            community_id uuid NOT NULL,
            channel_id uuid NOT NULL,
            pubkey bytea NOT NULL,
            removed_at timestamptz
        );
        CREATE TABLE {schema}.relay_members (
            community_id uuid NOT NULL,
            pubkey text NOT NULL
        );
        CREATE TABLE {schema}.events (
            community_id uuid NOT NULL,
            id bytea NOT NULL,
            created_at timestamptz NOT NULL,
            kind int NOT NULL,
            channel_id uuid,
            deleted_at timestamptz
        );
        CREATE TABLE {schema}.thread_metadata (
            community_id uuid NOT NULL,
            event_created_at timestamptz NOT NULL,
            event_id bytea NOT NULL,
            channel_id uuid NOT NULL,
            root_event_id bytea,
            root_event_created_at timestamptz
        );
        "#
    );
    assert!(schema.starts_with("title_leak_"));
    assert!(schema.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'));
    sqlx::raw_sql(AssertSqlSafe(ddl.as_str())).execute(pool).await.expect("schema");
}

#[tokio::test]
async fn an_open_channel_reply_does_not_reveal_a_private_or_dm_title() {
    let Some(url) = database_url() else {
        eprintln!("title_access_pg: DATABASE_URL unset; not run");
        return;
    };
    let schema = format!("title_leak_{}", Uuid::new_v4().simple());
    let pool = PgPoolOptions::new().max_connections(2).connect(&url).await.expect("connect");
    bootstrap(&pool, &schema).await;
    let schema_for_conn = schema.clone();
    let query_pool = PgPoolOptions::new()
        .max_connections(2)
        .after_connect(move |conn, _| {
            let schema = schema_for_conn.clone();
            Box::pin(async move {
                let sql = format!("SET search_path TO {schema}");
                sqlx::query(AssertSqlSafe(sql.as_str())).execute(&mut *conn).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .expect("query pool");

    let community = Uuid::new_v4();
    let private_ch = Uuid::new_v4();
    let dm_ch = Uuid::new_v4();
    let open_ch = Uuid::new_v4();
    let private_root = hid(1);
    let dm_root = hid(2);
    let open_root = hid(3);
    let private_reply = hid(4);
    let dm_reply = hid(5);
    let root_at = "2026-09-01T00:00:00Z";
    let reply_at = "2026-10-02T00:00:00Z";

    let insert_channel =
        format!("INSERT INTO {schema}.channels (id, community_id, channel_type, visibility) VALUES ($1, $2, $3, $4)");
    for (id, kind, visibility) in
        [(private_ch, "stream", "private"), (dm_ch, "dm", "private"), (open_ch, "stream", "open")]
    {
        sqlx::query(AssertSqlSafe(insert_channel.as_str()))
            .bind(id)
            .bind(community)
            .bind(kind)
            .bind(visibility)
            .execute(&pool)
            .await
            .unwrap();
    }
    let insert_member = format!("INSERT INTO {schema}.relay_members (community_id, pubkey) VALUES ($1, $2)");
    sqlx::query(AssertSqlSafe(insert_member.as_str())).bind(community).bind(AGENT).execute(&pool).await.unwrap();
    let insert_event = format!(
        "INSERT INTO {schema}.events (community_id, id, created_at, kind, channel_id)
         VALUES ($1, decode($2, 'hex'), $3, 9, $4)"
    );
    for (id, at, channel) in [
        (&private_root, root_at, private_ch),
        (&dm_root, root_at, dm_ch),
        (&open_root, root_at, open_ch),
        (&private_reply, reply_at, open_ch),
        (&dm_reply, reply_at, open_ch),
    ] {
        sqlx::query(AssertSqlSafe(insert_event.as_str()))
            .bind(community)
            .bind(id)
            .bind(stamp(at))
            .bind(channel)
            .execute(&pool)
            .await
            .unwrap();
    }
    let insert_thread = format!(
        "INSERT INTO {schema}.thread_metadata
         (community_id, event_created_at, event_id, channel_id, root_event_id, root_event_created_at)
         VALUES ($1, $2, decode($3, 'hex'), $4, decode($5, 'hex'), $6)"
    );
    sqlx::query(AssertSqlSafe(insert_thread.as_str()))
        .bind(community)
        .bind(stamp(reply_at))
        .bind(&private_reply)
        .bind(open_ch)
        .bind(&private_root)
        .bind(stamp(root_at))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(AssertSqlSafe(insert_thread.as_str()))
        .bind(community)
        .bind(stamp(reply_at))
        .bind(&dm_reply)
        .bind(open_ch)
        .bind(&dm_root)
        .bind(stamp(root_at))
        .execute(&pool)
        .await
        .unwrap();

    let relay = PgRelay::new(query_pool, &community.to_string(), OWNER).unwrap();
    let rows = load_title_access(&relay, AGENT, &[private_root.clone(), dm_root.clone(), open_root.clone()])
        .await
        .expect("query");
    let drop_schema = format!("DROP SCHEMA {schema} CASCADE");
    sqlx::raw_sql(AssertSqlSafe(drop_schema.as_str())).execute(&pool).await.ok();

    let row = |id: &str| rows.iter().find(|row| row.root_id == id).unwrap_or_else(|| panic!("missing {id}"));
    assert_eq!(row(&private_root).channel_id, private_ch.to_string());
    assert_eq!(row(&private_root).visibility, "private");
    assert!(!row(&private_root).member);
    assert!(row(&private_root).relay_member);
    assert_eq!(row(&dm_root).channel_id, dm_ch.to_string());
    assert_eq!(row(&dm_root).channel_type, "dm");
    assert!(!row(&dm_root).member);
    assert_eq!(row(&open_root).visibility, "open");
    assert_ne!(row(&private_root).channel_id, open_ch.to_string());
    assert_ne!(row(&dm_root).channel_id, open_ch.to_string());

    let mut saved = BTreeMap::new();
    saved.insert(private_root.clone(), "Secret".into());
    saved.insert(dm_root.clone(), "Whisper".into());
    saved.insert(open_root.clone(), "Public".into());
    let visible = visible_titles(&[private_root.clone(), dm_root.clone(), open_root.clone()], &saved, &rows);
    assert!(!visible.contains_key(&private_root), "a relay member must not receive the private title");
    assert!(!visible.contains_key(&dm_root), "a relay member must not receive the DM title");
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[&open_root].title, "Public");
    assert_eq!(visible[&open_root].channel_id, open_ch.to_string());
    println!("title_access_pg: ran");
}
