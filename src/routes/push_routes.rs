//! `/api/push/register`, `/api/push/unregister`, `/api/push/test`.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;

use super::guard::{authorize_media_write, Req};
use super::{fail, json_no_store};
use crate::auth::gate::WriteAuth;
use crate::jstime::{iso_ms, now_ms};
use crate::push::{
    push_path, send_all, update_file, valid_device_token, valid_fcm_token, Outgoing, PushDevice, PushEnvironment,
};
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
    match authorize_media_write(state, &req).await {
        WriteAuth::Ok { device, .. } => Ok(device.map(|d| d.id)),
        WriteAuth::Err { status, error } => Err(Box::new(fail(status, error))),
    }
}

/// Register (or refresh) this device's APNs or FCM token.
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
    // FCM tokens are case sensitive; APNs tokens are hex, kept lowercase.
    let token = match input.environment {
        PushEnvironment::Fcm => input.token.trim().to_string(),
        _ => input.token.trim().to_lowercase(),
    };
    let valid = match input.environment {
        PushEnvironment::Fcm => valid_fcm_token(&token),
        _ => valid_device_token(&token),
    };
    if !valid {
        return fail(400, "invalid device token");
    }
    let enabled = state.push.enabled(input.environment);
    let name: String = input.device_name.trim().chars().take(80).collect();
    let device = PushDevice {
        environment: input.environment,
        device_name: if name.is_empty() { "device".into() } else { name },
        hive_device_id: device_id,
        registered_at: iso_ms(now_ms()),
    };
    match update_file(&push_path(&state), |file| file.devices.insert(token, device)).await {
        Ok(_) => json_no_store(StatusCode::OK, &json!({ "ok": true, "enabled": enabled })),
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
    let token = input.token.trim();
    let remove = |file: &mut crate::push::PushFile| {
        file.devices.remove(token).is_some() || file.devices.remove(&token.to_lowercase()).is_some()
    };
    match update_file(&push_path(&state), remove).await {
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
    if state.push.apns().is_none() && state.push.fcm().is_none() {
        return fail(503, "push notifications are not configured on the server");
    }
    let alert = json!({ "aps": { "alert": { "title": "Hive", "body": "Test notification" }, "sound": "default" } });
    let data = std::collections::BTreeMap::from([
        ("kind".to_string(), "test".to_string()),
        ("title".into(), "Hive".into()),
        ("body".into(), "Test notification".into()),
    ]);
    let sent = send_all(&state, Outgoing { apns: &alert, fcm: Some(&data), collapse_id: None }).await;
    json_no_store(StatusCode::OK, &json!({ "ok": true, "sent": sent }))
}
