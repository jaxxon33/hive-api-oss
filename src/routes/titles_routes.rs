//! `GET /api/titles`: stored thread titles for a NIP-98 caller who can read
//! the thread's channel. Reads `titles.json`. Does not call the model and
//! does not publish to the relay.

use std::collections::BTreeMap;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use schemars::JsonSchema;
use serde::Serialize;

use super::guard::{authorize_nip98_caller, Req};
use super::{fail, json_no_store};
use crate::db::load::load_title_access;
use crate::hex_id::assert_hex64;
use crate::state::AppState;
use crate::title_access::{visible_titles, VisibleTitle, MAX_ROOTS};
use crate::titles::{read_saved_titles, titles_path};

/// One title in the response.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(super) struct TitleBody {
    /// Stored title.
    title: String,
    /// Channel the thread belongs to.
    channel_id: String,
}

/// `{"titles": {root: {title, channelId}}}`.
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

fn body_of(titles: BTreeMap<String, VisibleTitle>) -> TitlesBody {
    TitlesBody {
        titles: titles
            .into_iter()
            .map(|(root, title)| (root, TitleBody { title: title.title, channel_id: title.channel_id }))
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
    json_no_store(StatusCode::OK, &body_of(visible_titles(&roots, &saved, &facts)))
}
