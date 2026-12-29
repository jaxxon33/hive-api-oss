//! hive-api entry point: configuration from the environment, a read-only
//! connection to the relay database, and the HTTP server.
//!
//! `hive-api setup init|claim-code [minutes]|status` manage first-owner setup
//! (see `hive_api::setup`). When no owner is configured (`HIVE_OWNER_PUBKEY`)
//! or claimed (`owner.json`), the server runs in setup mode until claimed.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{bail, Context};
use hive_api::config::Config;
use hive_api::db::pg::PgRelay;
use hive_api::desktop::{DesktopService, SshTransport, Tuning};
use hive_api::routes::router;
use hive_api::setup::{self, SetupPaths, SetupState};
use hive_api::state::AppState;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// The state base directory, resolved the same way `Config` does.
fn state_base() -> anyhow::Result<std::path::PathBuf> {
    if let Some(dir) = env("HIVE_STATE_DIR").or_else(|| env("BUZZ_UI_STATE_DIR")) {
        return Ok(dir.into());
    }
    let home = env("HOME").context("set HIVE_STATE_DIR (HOME is not set)")?;
    Ok(std::path::Path::new(&home).join(".local/state/buzz-ui"))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("setup") {
        return setup_command(&args[1..]).await;
    }
    if !args.is_empty() {
        bail!("usage: hive-api [setup init | setup claim-code [minutes] | setup status]");
    }

    let paths = SetupPaths::new(&state_base()?);
    // A claimed (self-hosted) server always requires sign-in, reads included.
    let (owner, claimed) = match env("HIVE_OWNER_PUBKEY").or_else(|| env("BUZZ_OWNER_PUBKEY")) {
        Some(owner) => (owner, false),
        None => match setup::read_owner(&paths).await.context("could not read owner.json")? {
            Some(owner) => (owner, true),
            None => return serve_setup(paths).await,
        },
    };
    let community = match env("HIVE_COMMUNITY_ID").or_else(|| env("BUZZ_COMMUNITY_ID")) {
        Some(id) => id,
        None => community_for_host().await?,
    };
    let lookup = move |name: &str| match name {
        "HIVE_OWNER_PUBKEY" => Some(owner.clone()),
        "HIVE_COMMUNITY_ID" => Some(community.clone()),
        "HIVE_REQUIRE_AUTH" if claimed => Some("1".into()),
        _ => std::env::var(name).ok(),
    };
    let config = Config::from_lookup(&lookup).context("invalid configuration")?;
    let relay = PgRelay::connect_with_aliases(
        &config.database_url,
        &config.community_id,
        &config.owner_pubkey,
        &config.owner_aliases,
    )
    .await
    .context("could not connect to the relay database")?;
    relay
        .verify_schema()
        .await
        .context("relay schema check failed before startup: verify the relay version, migrations and reader grants")?;
    let addr: SocketAddr = format!("{}:{}", config.bind_host, config.port).parse().context("invalid bind address")?;
    let media = match &config.media_s3 {
        Some(settings) => Some(hive_api::media::S3Media::new(settings).context("invalid media storage settings")?),
        None => None,
    };
    let mut state = AppState::new(config, Arc::new(relay));
    if let Some(path) = std::env::var_os("HIVE_JOBS_FILE") {
        state.jobs =
            hive_api::jobs::JobsService::from_file(std::path::Path::new(&path)).context("invalid jobs inventory")?;
    }
    if let Some(media) = media {
        state = state.with_media(Arc::new(media));
    }
    if let Some(settings) = &state.config.drive {
        match hive_api::drive::Drive::new(settings) {
            Ok(drive) => state.drive = Some(Arc::new(drive)),
            Err(error) => tracing::warn!(%error, "Drive video off"),
        }
    }
    state.agentd = hive_api::routes::hosted_routes::AgentdClient::from_env().map_err(anyhow::Error::msg)?;
    if state.agentd.is_some() {
        tracing::info!("agent hosting enabled");
    }
    if let Some(warning) = &state.config.desktop_warning {
        tracing::warn!("{warning}");
    }
    if let Some(settings) = state.config.desktop.clone() {
        // Two transports, so a hung status/frame call can never queue a Stop.
        match (SshTransport::new(settings.clone()), SshTransport::new(settings)) {
            (Ok(observe), Ok(control)) => {
                let service = DesktopService::new(Arc::new(observe), Arc::new(control), Tuning::default());
                state = state.with_desktop(service);
                tracing::info!("desktop view enabled");
            }
            (Err(error), _) | (_, Err(error)) => tracing::error!(%error, "desktop view disabled"),
        }
    }
    hive_api::routes::auth_routes::refresh_owner_aliases(&state).await.context("could not load owner aliases")?;
    hive_api::titles::TitleService::spawn(state.clone());
    hive_api::push::PushService::spawn(state.clone());
    let app = router(state);
    let listener = tokio::net::TcpListener::bind(addr).await.with_context(|| format!("could not bind {addr}"))?;
    tracing::info!(%addr, "hive-api listening");
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown())
        .await
        .context("server error")
}

/// The relay's community for `HIVE_RELAY_HOST` (a fresh relay has one).
async fn community_for_host() -> anyhow::Result<String> {
    let host = env("HIVE_RELAY_HOST").context("set HIVE_COMMUNITY_ID or HIVE_RELAY_HOST")?;
    let url = env("DATABASE_URL").context("DATABASE_URL is required")?;
    let pool = sqlx::postgres::PgPoolOptions::new().max_connections(1).connect(&url).await?;
    let id: Option<(sqlx::types::Uuid,)> =
        sqlx::query_as("SELECT id FROM communities WHERE host = $1 AND archived_at IS NULL")
            .bind(&host)
            .fetch_optional(&pool)
            .await?;
    pool.close().await;
    let (id,) = id.with_context(|| format!("the relay has no community for host {host}; has it started?"))?;
    Ok(id.to_string())
}

/// Serve only the setup routes until someone claims the server, then exit so
/// the supervisor restarts hive-api in normal mode.
async fn serve_setup(paths: SetupPaths) -> anyhow::Result<()> {
    let lookup = |name: &str| std::env::var(name).ok();
    let relay = setup::relay_admin_from_env(&paths, &lookup).await.context("setup mode")?;
    let public_origins: Vec<String> = env("HIVE_PUBLIC_ORIGINS")
        .unwrap_or_default()
        .split(',')
        .map(|o| o.trim().trim_end_matches('/').to_string())
        .filter(|o| !o.is_empty())
        .collect();
    if public_origins.is_empty() {
        bail!("HIVE_PUBLIC_ORIGINS is required to accept a claim");
    }
    let claimed = Arc::new(tokio::sync::Notify::new());
    let state = SetupState { paths, public_origins, relay: Arc::new(relay), claimed: claimed.clone() };
    let host = env("HIVE_BIND_HOST").unwrap_or_else(|| "127.0.0.1".into());
    let port = env("HIVE_PORT").unwrap_or_else(|| "3100".into());
    let addr: SocketAddr = format!("{host}:{port}").parse().context("invalid bind address")?;
    let listener = tokio::net::TcpListener::bind(addr).await.with_context(|| format!("could not bind {addr}"))?;
    tracing::info!(%addr, "hive-api waiting to be claimed (setup mode)");
    let done = async move {
        tokio::select! {
            () = claimed.notified() => {
                // Let the claim response reach the client before restarting.
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                tracing::info!("claimed; restarting in normal mode");
            }
            () = shutdown() => {}
        }
    };
    axum::serve(listener, setup::setup_router(state)).with_graceful_shutdown(done).await.context("server error")
}

async fn setup_command(args: &[String]) -> anyhow::Result<()> {
    let paths = SetupPaths::new(&state_base()?);
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["init"] => println!("{}", setup::init_install_key(&paths).await?),
        ["claim-code"] => println!("{}", setup::issue_claim_code(&paths, setup::CLAIM_MINUTES, now()).await?),
        ["claim-code", minutes] => {
            let minutes: i64 = minutes.parse().context("minutes must be a number")?;
            if !(1..=24 * 60).contains(&minutes) {
                bail!("minutes must be between 1 and 1440");
            }
            println!("{}", setup::issue_claim_code(&paths, minutes, now()).await?);
        }
        ["status"] => {
            let owner = setup::read_owner(&paths).await?;
            println!("{}", serde_json::json!({ "claimed": owner.is_some(), "owner": owner }));
        }
        _ => bail!("usage: hive-api setup init | claim-code [minutes] | status"),
    }
    Ok(())
}

fn now() -> i64 {
    hive_api::jstime::now_ms()
}

/// Ctrl-C, or SIGTERM (what `docker stop` and systemd send).
async fn shutdown() {
    #[cfg(unix)]
    {
        let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(term) => term,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
