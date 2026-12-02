//! Read-only sampler cost check; uses the normal hive-api environment.
use hive_api::{
    config::Config,
    db::{pg::PgRelay, RelayData},
};
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cfg = Config::from_env()?;
    let relay = PgRelay::connect(&cfg.database_url, &cfg.community_id, &cfg.owner_pubkey).await?;
    for _ in 0..5 {
        let started = std::time::Instant::now();
        let rows = relay.change_rows().await?;
        let work = relay.working_rows().await?;
        println!("sampler_ms={} projects={} working_entries={}", started.elapsed().as_millis(), rows.len(), work.len());
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    Ok(())
}
