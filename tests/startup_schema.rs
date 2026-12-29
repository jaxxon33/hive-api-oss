//! Run on the disposable migrated database from scripts/test-schema.sh.
use hive_api::db::pg::PgRelay;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

#[tokio::test]
async fn startup_accepts_migrated_schema_and_rejects_missing_reply_column() {
    let Some(url) = std::env::var("DATABASE_URL").ok().filter(|s| !s.trim().is_empty()) else {
        eprintln!("startup_schema: DATABASE_URL unset, skipping");
        return;
    };
    // One connection keeps the temporary view local to this test. It shadows
    // the migrated table without changing any of its data or permissions.
    let pool = PgPoolOptions::new().max_connections(1).connect(&url).await.unwrap();
    let relay = PgRelay::new(pool.clone(), &Uuid::new_v4().to_string(), &"a".repeat(64)).unwrap();
    relay.verify_schema().await.expect("compatible relay");

    sqlx::query(
        "CREATE TEMP VIEW thread_metadata AS
         SELECT community_id, event_id, event_created_at, channel_id, root_event_id
         FROM public.thread_metadata",
    )
    .execute(&pool)
    .await
    .unwrap();
    let error = relay.verify_schema().await.expect_err("older relay should fail before serving traffic");
    assert!(error.to_string().contains("parent_event_id"), "{error}");
}
