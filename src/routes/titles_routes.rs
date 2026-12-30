//! `GET /api/titles`: stored thread titles for a NIP-98 caller who can read
//! the thread's channel, with each thread's triage status. Reads `titles.json`
//! and `triage.json`. Does not call the model and does not publish to the relay.

use std::collections::BTreeMap;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use schemars::JsonSchema;
use serde::Serialize;

use super::guard::{authorize_nip98_caller, Req};
use super::{fail, json_no_store};
use crate::db::load::{load_root_statuses, load_title_access, RootStatus};
use crate::hex_id::assert_hex64;
use crate::jstime::now_ms;
use crate::state::AppState;
use crate::title_access::{visible_titles, VisibleTitle, MAX_ROOTS};
use crate::titles::{read_saved_titles, titles_path};
use crate::triage::model::TriageStatus;

/// One title in the response.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(super) struct TitleBody {
    /// Stored title.
    title: String,
    /// Channel the thread belongs to.
    channel_id: String,
    /// Status as `GET /api/triage` derives it, however long ago the thread was
    /// settled. Null when triage does not track the thread (archived channel,
    /// or one the owner cannot read).
    status: Option<TriageStatus>,
    /// When the owner last settled the thread. Stays set after newer activity
    /// reopens it, so read `status` to know whether it is settled now.
    settled_at: Option<String>,
}

/// `{"titles": {root: {title, channelId, status, settledAt}}}`.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct TitlesBody {
    /// Roots the caller may see and that have a stored title.
    titles: BTreeMap<String, TitleBody>,
}

fn roots_of(params: &[(String, String)]) -> Result<Vec<String>, &'static str> {
    let raw: Vec<&str> = params.iter().filter(|(key, _)| key == "root").map(|(_, value)| value.as_str()).collect();
    if raw.len() > MAX_ROOTS {
        return Err("at most 100 thread roots");
    }
    let mut roots = Vec::new();
    for value in raw {
        let root = assert_hex64(value, "root").map_err(|_| "root must be 64 hex characters")?;
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    Ok(roots)
}

fn body_of(titles: BTreeMap<String, VisibleTitle>, mut statuses: BTreeMap<String, RootStatus>) -> TitlesBody {
    TitlesBody {
        titles: titles
            .into_iter()
            .map(|(root, title)| {
                let (status, settled_at) = match statuses.remove(&root) {
                    Some(found) => (Some(found.status), found.settled_at),
                    None => (None, None),
                };
                (root, TitleBody { title: title.title, channel_id: title.channel_id, status, settled_at })
            })
            .collect(),
    }
}

/// `GET /api/titles?root=<hex>` with the parameter repeated, at most
/// [`MAX_ROOTS`] times.
///
/// NIP-98 only (any signer, not a shared token). A root is returned only when
/// `titles.json` has a title for it and the signer can read its channel: an
/// active member of a private channel, a participant in a DM, or a relay
/// member of an open channel. A root that fails that check is omitted, exactly
/// as a root with no title or no thread is omitted. More than 100 `root`
/// parameters is a 400.
///
/// Status is looked up only for roots that passed that check.
pub async fn get_titles(
    State(state): State<AppState>,
    Query(params): Query<Vec<(String, String)>>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &[] };
    let caller = match authorize_nip98_caller(&state, &req).await {
        Ok(caller) => caller,
        Err((status, error)) => return fail(status, error),
    };
    let roots = match roots_of(&params) {
        Ok(roots) => roots,
        Err(error) => return fail(400, error),
    };
    if roots.is_empty() {
        return json_no_store(StatusCode::OK, &TitlesBody { titles: BTreeMap::new() });
    }
    let saved = match read_saved_titles(&titles_path(&state)).await {
        Ok(saved) => {
            let mut titles = BTreeMap::new();
            for (root, entry) in saved {
                titles.insert(root.trim().to_lowercase(), entry.title);
            }
            titles
        }
        Err(error) => return fail(500, error),
    };
    let facts = match load_title_access(state.relay.as_ref(), &caller, &roots).await {
        Ok(facts) => facts,
        Err(error) => return fail(500, error),
    };
    let visible = visible_titles(&roots, &saved, &facts);
    let wanted = visible.iter().map(|(root, title)| (root.clone(), title.channel_id.clone())).collect();
    let since = state.changes.data_since();
    let relay = state.relay.as_ref();
    match load_root_statuses(relay, &state.config, now_ms(), &state.triage_facts, since, &wanted).await {
        Ok(statuses) => json_no_store(StatusCode::OK, &body_of(visible, statuses)),
        Err(error) => fail(500, error),
    }
}
