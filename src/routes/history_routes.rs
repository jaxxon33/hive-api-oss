//! `GET /api/history`, `/api/history/summary` and `/api/history/recommend`:
//! the saved quota readings, what is usual, and which agent has quota to
//! spare. Read-only, with the same access rule as `/api/usage`.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use chrono_tz::Tz;

use super::{fail, json_no_store};
use crate::jstime::{now_ms, parse_ms};
use crate::state::AppState;
use crate::usage::recommend::recommend;

type Params = Query<Vec<(String, String)>>;

const DAY_MS: i64 = 86_400_000;

fn param<'a>(params: &'a Params, name: &str) -> Option<&'a str> {
    params.iter().find(|(k, _)| k == name).map(|(_, v)| v.trim()).filter(|v| !v.is_empty())
}

/// `GET /api/history?provider=<id>&since=<ISO 8601>`: snapshots after `since`
/// (default: the last 24 hours), oldest first.
pub async fn get_history(State(state): State<AppState>, params: Params) -> Response {
    let since = match param(&params, "since") {
        Some(text) => match parse_ms(text) {
            Some(at) => at,
            None => return fail(400, "since must be an ISO 8601 time, such as 2026-01-31T00:00:00Z"),
        },
        None => now_ms() - DAY_MS,
    };
    match state.history.page(since, param(&params, "provider").map(ToString::to_string)).await {
        Ok(page) => json_no_store(StatusCode::OK, &page),
        Err(error) => fail(500, error),
    }
}

/// `GET /api/history/summary?tz=<IANA name>`: per provider window, the usual
/// burn and what will be left at the reset.
pub async fn get_summary(State(state): State<AppState>, params: Params) -> Response {
    let tz = match param(&params, "tz").map(str::parse::<Tz>) {
        Some(Ok(tz)) => tz,
        Some(Err(_)) => return fail(400, "tz must be a time zone name, such as Europe/Paris"),
        None => Tz::UTC,
    };
    let usage = state.usage.get(&state.config, false).await;
    match state.history.patterns(tz).await {
        Ok(patterns) => json_no_store(StatusCode::OK, &patterns.summary(&usage, now_ms())),
        Err(error) => fail(500, error),
    }
}

/// `GET /api/history/recommend`: roster agents, best pick first.
pub async fn get_recommend(State(state): State<AppState>) -> Response {
    let roster = match &state.config.agent_pools_file {
        Some(path) => tokio::fs::read_to_string(path).await.unwrap_or_default(),
        None => return fail(404, "no agent roster is configured (HIVE_AGENT_POOLS_FILE)"),
    };
    let usage = state.usage.get(&state.config, false).await;
    match state.history.patterns(Tz::UTC).await {
        Ok(patterns) => {
            let now = now_ms();
            json_no_store(StatusCode::OK, &recommend(&roster, &usage, &patterns.summary(&usage, now), now))
        }
        Err(error) => fail(500, error),
    }
}
