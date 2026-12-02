//! `/api/push/register`, `/api/push/unregister`, `/api/push/test`.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;

use super::guard::{authorize_media_read, Req};
use super::{fail, json_no_store};
use crate::auth::gate::WriteAuth;
use crate::jstime::{iso_ms, now_ms};
use crate::push::{push_path, send_all, update_file, valid_device_token, PushDevice, PushEnvironment};
use crate::state::AppState;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegisterBody {
    token: String,
    #[serde(default = "sandbox")]
    environment: PushEnvironment,
    #[serde(default)]
    device_name: String,
}

fn sandbox() -> PushEnvironment {
    PushEnvironment::Sandbox
}

#[derive(Deserialize)]
struct TokenBody {
    token: String,
}

/// Any paired device, the owner's session, or a NIP-98 owner signature.
async fn allowed(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    body: &Bytes,
) -> Result<Option<String>, Box<Response>> {
    let req = Req { headers, method, uri, body };
    match authorize_media_read(state, &req).await {
        WriteAuth::Ok { device, .. } => Ok(device.map(|d| d.id)),
        WriteAuth::Err { status, error } => Err(Box::new(fail(status, error))),
    }
}

/// Register (or refresh) this device's APNs token.
pub async fn post_register(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let device_id = match allowed(&state, &headers, &method, &uri, &body).await {
        Ok(id) => id,
        Err(response) => return *response,
    };
    let Ok(input) = serde_json::from_slice::<RegisterBody>(&body) else {
        return fail(400, "expected {\"token\", \"environment\", \"deviceName\"}");
    };
    let token = input.token.trim().to_lowercase();
    if !valid_device_token(&token) {
        return fail(400, "invalid device token");
    }
    let name: String = input.device_name.trim().chars().take(80).collect();
    let device = PushDevice {
        environment: input.environment,
        device_name: if name.is_empty() { "device".into() } else { name },
        hive_device_id: device_id,
        registered_at: iso_ms(now_ms()),
    };
    match update_file(&push_path(&state), |file| file.devices.insert(token, device)).await {
        Ok(_) => json_no_store(StatusCode::OK, &json!({ "ok": true, "enabled": state.push.apns().is_some() })),
        Err(error) => fail(500, error),
    }
}

/// Forget a token (notifications turned off on the device).
pub async fn post_unregister(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = allowed(&state, &headers, &method, &uri, &body).await {
        return *response;
    }
    let Ok(input) = serde_json::from_slice::<TokenBody>(&body) else {
        return fail(400, "expected {\"token\"}");
    };
    let token = input.token.trim().to_lowercase();
    match update_file(&push_path(&state), |file| file.devices.remove(&token).is_some()).await {
        Ok(removed) => json_no_store(StatusCode::OK, &json!({ "ok": true, "removed": removed })),
        Err(error) => fail(500, error),
    }
}

/// Send a test alert to every registered device.
pub async fn post_test(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = allowed(&state, &headers, &method, &uri, &body).await {
        return *response;
    }
    let Some(apns) = state.push.apns() else {
        return fail(503, "push notifications are not configured on the server");
    };
    let alert = json!({ "aps": { "alert": { "title": "Hive", "body": "Test notification" }, "sound": "default" } });
    let sent = send_all(&state, &apns, &alert, None).await;
    json_no_store(StatusCode::OK, &json!({ "ok": true, "sent": sent }))
}
