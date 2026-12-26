//! `/api/triage`, `/api/triage/thread`, `/api/triage/proposals`.

use std::io::Write;

use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::Serialize;
use serde_json::{json, Value};

use super::guard::{authorize_write, Req};
use super::{fail, json_no_store};
use crate::auth::gate::{WriteAuth, WriteNeed};
use crate::auth::proposal::verify_proposal_token;
use crate::db::load::{load_thread_events, load_thread_versions, load_triage, load_triage_cached, search_messages};
use crate::jstime::now_ms;
use crate::state::AppState;
use crate::triage::derive::compact_payload;
use crate::triage::store::{
    bind_proposal, parse_proposal_batch, parse_triage_action, CurrentEvent, ProposalInput, TriageAction,
};
use crate::triage::store_io::{read_triage_store, update_triage_store};

fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|item| {
            let mut parts = item.split(';').map(str::trim);
            parts.next().is_some_and(|name| name.eq_ignore_ascii_case("gzip"))
                && parts.all(|part| {
                    part.split_once('=').is_some_and(|(key, value)| {
                        key.trim().eq_ignore_ascii_case("q")
                            && value.trim().parse::<f32>().is_ok_and(|q| q > 0.0 && q <= 1.0)
                    })
                })
        })
}

/// A full backlog can exceed 1.5 MB. Limit concurrent encoders, and keep
/// their permits until the CPU work ends even if a client disconnects.
async fn triage_json<T: Serialize + Send + 'static>(headers: &HeaderMap, body: T) -> Response {
    static ENCODERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let gzip = accepts_gzip(headers);
    let Ok(permit) = ENCODERS.acquire().await else {
        return fail(503, "triage encoder unavailable");
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        encode_triage(gzip, &body)
    })
    .await
    .unwrap_or_else(|_| fail(500, "could not encode the triage response"))
}

fn encode_triage<T: Serialize>(gzip: bool, body: &T) -> Response {
    let json = match serde_json::to_vec(body) {
        Ok(json) => json,
        Err(error) => return fail(500, error),
    };
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::VARY, "Accept-Encoding");
    let mut payload = json;
    if gzip {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        if encoder.write_all(&payload).is_ok() {
            if let Ok(zipped) = encoder.finish() {
                builder = builder.header(header::CONTENT_ENCODING, "gzip");
                payload = zipped;
            }
        }
    }
    builder.body(Body::from(payload)).unwrap_or_else(|_| fail(500, "could not build the response"))
}

fn first_param(params: &[(String, String)], name: &str) -> Option<String> {
    params.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
}

/// `?summary=1` returns only the Needs-you count, for badges that poll.
/// `?view=compact` drops settled threads and long text (Apple TV hive).
pub async fn get_triage(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let now = now_ms();
    let since = state.changes.data_since();
    let mut payload =
        match load_triage_cached(state.relay.as_ref(), &state.config, now, state.triage_facts.as_ref(), since).await {
            Ok(payload) => payload,
            Err(error) => return fail(500, error),
        };
    if first_param(&params, "summary").is_some_and(|v| !v.is_empty()) {
        return encode_triage(
            accepts_gzip(&headers),
            &json!({
                "revision": payload.revision,
                "generatedAt": payload.generated_at,
                "needsYou": payload.needs_you,
            }),
        );
    }
    state.titles.apply(&mut payload, now);
    if first_param(&params, "view").as_deref() == Some("compact") {
        return triage_json(&headers, compact_payload(&payload)).await;
    }
    triage_json(&headers, payload).await
}

/// The owner's triage changes. Proposal (bearer) credentials are always
/// refused. Accepting suggestions always needs the owner; everything else does
/// once "require sign-in" is on.
pub async fn post_triage(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut action = match serde_json::from_slice::<Value>(&body)
        .map_err(|_| "request body must be JSON".to_string())
        .and_then(|raw| parse_triage_action(&raw, now_ms()).map_err(|e| e.0))
    {
        Ok(action) => action,
        Err(message) => return fail(400, message),
    };
    let need = match &action {
        TriageAction::Accept { .. } => WriteNeed::Owner,
        other => WriteNeed::Action(other.name()),
    };
    let req = Req { headers: &headers, method: &method, uri: &uri, body: &body };
    if let WriteAuth::Err { status, error } = authorize_write(&state, &req, need).await {
        return fail(status, error);
    }
    let store_path = state.config.triage_store_path();
    let mut refused: Vec<String> = Vec::new();
    if let TriageAction::Accept { items, .. } = &action {
        // The relay's current latest event per thread; a suggestion covering an
        // older version is refused rather than settled past what was read.
        let roots: Vec<String> = items.iter().map(|item| item.root_id.clone()).collect();
        // Never settle while an agent still waits on the owner's answer or
        // review; an unknown thread is refused too.
        let open = match load_triage(state.relay.as_ref(), &state.config, now_ms()).await {
            Ok(payload) => payload
                .threads
                .iter()
                .filter(|thread| thread.open_ask.is_none())
                .map(|thread| thread.root_id.clone())
                .collect::<std::collections::BTreeSet<_>>(),
            Err(error) => return fail(500, error),
        };
        let versions = match load_thread_versions(state.relay.as_ref(), &roots).await {
            Ok(versions) => versions,
            Err(error) => return fail(500, error),
        };
        let current = versions
            .iter()
            .map(|(root, v)| (root.clone(), CurrentEvent { id: v.last_id.clone(), at: v.last_at.clone() }))
            .collect::<std::collections::BTreeMap<_, _>>();
        if let TriageAction::Accept { items, current: slot } = &mut action {
            items.retain(|item| open.contains(&item.root_id));
            *slot = Some(current.clone());
        }
        let after = match update_triage_store(&store_path, &action, now_ms()).await {
            Ok(after) => after,
            Err(error) => return fail(500, error),
        };
        // Anything not settled through its reviewed suggestion was refused.
        refused = roots
            .iter()
            .filter(|root| {
                after.marks.proposals.contains_key(*root)
                    || after.marks.settled.get(*root).map(|s| &s.up_to) != current.get(*root).map(|c| &c.id)
            })
            .cloned()
            .collect();
    } else if let TriageAction::Undo(roots) = &action {
        let before = match read_triage_store(&store_path).await {
            Ok(before) => before,
            Err(error) => return fail(500, error),
        };
        let after = match update_triage_store(&store_path, &action, now_ms()).await {
            Ok(after) => after,
            Err(error) => return fail(500, error),
        };
        // Undone means the thread is back to its marks from before the change.
        refused = roots
            .iter()
            .filter(|root| before.marks.undo.get(*root).is_none_or(|mark| after.marks.root(root) != mark.before))
            .cloned()
            .collect();
    } else if let Err(error) = update_triage_store(&store_path, &action, now_ms()).await {
        return fail(500, error);
    }
    let payload = match load_triage(state.relay.as_ref(), &state.config, now_ms()).await {
        Ok(payload) => payload,
        Err(error) => return fail(500, error),
    };
    if refused.is_empty() {
        return triage_json(&headers, payload).await;
    }
    match serde_json::to_value(&payload) {
        Ok(Value::Object(mut map)) => {
            map.insert("refused".into(), json!(refused));
            triage_json(&headers, Value::Object(map)).await
        }
        _ => fail(500, "could not encode the triage payload"),
    }
}

/// `GET /api/triage/thread?root=<hex>&focus=<hex>`.
/// `focus` includes that event when it is older than the newest page.
pub async fn get_thread(State(state): State<AppState>, Query(params): Query<Vec<(String, String)>>) -> Response {
    let root = first_param(&params, "root").unwrap_or_default();
    let focus = first_param(&params, "focus").filter(|value| !value.is_empty());
    match load_thread_events(state.relay.as_ref(), &state.config, &root, focus.as_deref()).await {
        Ok(read) => json_no_store(StatusCode::OK, &read),
        Err(error) => {
            let status = if error.0.contains("must be 64 hex") { 400 } else { 500 };
            fail(status, error)
        }
    }
}

/// `GET /api/search?q=&root=`. `root` limits results to one thread.
pub async fn get_search(State(state): State<AppState>, Query(params): Query<Vec<(String, String)>>) -> Response {
    let query = first_param(&params, "q").unwrap_or_default();
    let root = first_param(&params, "root").filter(|value| !value.is_empty());
    match search_messages(state.relay.as_ref(), &state.config, &query, root.as_deref()).await {
        Ok(items) => json_no_store(StatusCode::OK, &json!({ "items": items })),
        Err(error) => {
            let status = if error.0.contains("must be 64 hex") { 400 } else { 500 };
            fail(status, error)
        }
    }
}

/// The beekeeper's only write: record settle / keep / uncertain suggestions.
/// Bearer token (proposal credential) required. Each suggestion is bound to
/// the relay's current thread version: `upTo` must be the latest event, the
/// timestamp comes from the relay, and a thread the reader cannot return whole
/// is marked truncated (never a settle), whatever the beekeeper claimed.
pub async fn post_proposals(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if !verify_proposal_token(&headers, &state.config.proposal_token_hash_path()).await {
        return fail(401, "proposal credential required");
    }
    let items = match serde_json::from_slice::<Value>(&body)
        .map_err(|_| "request body must be JSON".to_string())
        .and_then(|raw| parse_proposal_batch(&raw, "fizz", now_ms()).map_err(|e| e.0))
    {
        Ok(items) => items,
        Err(message) => return fail(400, message),
    };
    let roots: Vec<String> = items.iter().map(|item| item.root_id.clone()).collect();
    let versions = match load_thread_versions(state.relay.as_ref(), &roots).await {
        Ok(versions) => versions,
        Err(error) => return fail(500, error),
    };
    let mut fresh: Vec<ProposalInput> = Vec::new();
    let mut stale: Vec<String> = Vec::new();
    for item in &items {
        match bind_proposal(item, versions.get(&item.root_id)) {
            Some(bound) => fresh.push(bound),
            None => stale.push(item.root_id.clone()),
        }
    }
    if !fresh.is_empty() {
        let action = TriageAction::Propose(fresh.clone());
        if let Err(error) = update_triage_store(&state.config.triage_store_path(), &action, now_ms()).await {
            return fail(500, error);
        }
    }
    let recorded: Vec<Value> = fresh
        .iter()
        .map(|item| {
            json!({
                "rootId": item.root_id,
                "id": item.mark.id,
                "verdict": item.mark.verdict,
                "truncated": item.mark.truncated,
            })
        })
        .collect();
    json_no_store(StatusCode::OK, &json!({ "recorded": recorded, "stale": stale }))
}

#[cfg(test)]
mod encoding_tests {
    use super::*;
    use axum::http::HeaderValue;
    use http_body_util::BodyExt;
    use std::io::Read;

    #[test]
    fn gzip_requires_an_accepted_coding() {
        for (value, expected) in [
            ("gzip;q=0", false),
            ("br, gzip; q=0.000", false),
            ("x-gzip-other", false),
            ("br;extension=gzip", false),
            ("gzip;q=invalid", false),
            ("br, GZip; q=0.5", true),
            ("gzip", true),
        ] {
            let mut headers = HeaderMap::new();
            headers.append(header::ACCEPT_ENCODING, HeaderValue::from_static("deflate"));
            headers.append(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
            assert_eq!(accepts_gzip(&headers), expected, "{value}");
        }
    }

    #[tokio::test]
    async fn large_responses_encode_off_the_request_thread_and_round_trip() {
        struct Backlog(std::thread::ThreadId, String);
        impl Serialize for Backlog {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                assert_ne!(std::thread::current().id(), self.0);
                serializer.serialize_str(&self.1)
            }
        }
        let data = "thread".repeat(250_000);
        for coding in ["gzip", "gzip;q=0"] {
            let mut headers = HeaderMap::new();
            headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(coding));
            let response = triage_json(&headers, Backlog(std::thread::current().id(), data.clone())).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::VARY], "Accept-Encoding");
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let gzip = coding == "gzip";
            assert_eq!(response.headers().contains_key(header::CONTENT_ENCODING), gzip);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let decoded = if gzip {
                let mut raw = Vec::new();
                flate2::read::GzDecoder::new(&bytes[..]).read_to_end(&mut raw).unwrap();
                raw
            } else {
                bytes.to_vec()
            };
            assert_eq!(serde_json::from_slice::<String>(&decoded).unwrap(), data);
        }
    }
}
