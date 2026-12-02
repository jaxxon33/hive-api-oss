//! Typed views of the daemon's JSON-line replies. Anything that does not
//! match the contract is an error, never a guessed state.

use base64::Engine;
use serde::Serialize;
use serde_json::{Map, Value};

use super::DesktopError;
use crate::jstime::parse_ms;

/// Largest JPEG hive-api will cache or serve.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Status fields passed through to clients as-is, when the daemon sends them.
const PASSTHROUGH: [&str; 6] =
    ["persist_ok", "uncontained", "egress_ok", "viewer_input", "viewer_view", "frame_capture"];

/// Who holds the desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DeskState {
    /// Nobody.
    Free,
    /// An agent holds the lease.
    Agent,
    /// Being torn down.
    Draining,
    /// The owner took over.
    Human,
    /// Stopped.
    Stopped,
}

impl DeskState {
    /// Parse the daemon's spelling.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "free" => Some(Self::Free),
            "agent" => Some(Self::Agent),
            "draining" => Some(Self::Draining),
            "human" => Some(Self::Human),
            "stopped" => Some(Self::Stopped),
            _ => None,
        }
    }

    /// The daemon's spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Agent => "agent",
            Self::Draining => "draining",
            Self::Human => "human",
            Self::Stopped => "stopped",
        }
    }
}

/// The display a frame was captured from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Display {
    /// Daemon-assigned instance id.
    pub instance_id: String,
    /// Display name.
    pub name: String,
}

/// `op: status`.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    /// Who holds it.
    pub state: DeskState,
    /// Daemon epoch: an opaque id, new on every daemon start.
    pub epoch: String,
    /// Generation within the epoch.
    pub gen: u64,
    /// Holder label.
    pub holder: Option<String>,
    /// Whitelisted extra fields.
    pub extra: Map<String, Value>,
}

/// One decoded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// JPEG bytes.
    pub jpeg: Vec<u8>,
    /// Scaled size.
    pub width: u32,
    /// Scaled size.
    pub height: u32,
}

/// `op: view_frame` success.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameReply {
    /// The image, or `None` when there is no X server.
    pub frame: Option<Frame>,
    /// State at capture.
    pub state: DeskState,
    /// Holder label.
    pub holder: Option<String>,
    /// Epoch at capture.
    pub epoch: String,
    /// Generation at capture.
    pub gen: u64,
    /// Display identity.
    pub display: Option<Display>,
    /// Daemon-clock capture time, ms since the epoch.
    pub captured_at_ms: Option<i64>,
    /// The capture's age when the daemon replied, on the daemon's monotonic
    /// clock (a shared or cached capture may predate the request).
    pub age_ms: Option<u64>,
}

fn bad(what: &str) -> DesktopError {
    DesktopError::Unavailable(format!("unexpected desktop reply: {what}"))
}

/// A daemon refusal (`ok: false`) as an error; `Ok(())` when `ok` is true.
pub fn check_ok(reply: &Value) -> Result<(), DesktopError> {
    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    let code = reply.get("code").and_then(Value::as_str).unwrap_or("refused").chars().take(64).collect();
    Err(DesktopError::Refused { code, retry_after_ms: reply.get("retry_after_ms").and_then(Value::as_u64) })
}

fn state_of(reply: &Value) -> Result<DeskState, DesktopError> {
    reply.get("state").and_then(Value::as_str).and_then(DeskState::parse).ok_or_else(|| bad("state"))
}

/// The daemon's epoch: an opaque id (hex today). Kept short and header-safe.
pub fn valid_epoch(epoch: &str) -> bool {
    (1..=64).contains(&epoch.len()) && epoch.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn epoch_of(reply: &Value) -> Result<String, DesktopError> {
    reply
        .get("epoch")
        .and_then(Value::as_str)
        .filter(|e| valid_epoch(e))
        .map(str::to_string)
        .ok_or_else(|| bad("epoch"))
}

fn holder_of(reply: &Value) -> Option<String> {
    reply.get("holder_label").and_then(Value::as_str).map(|label| label.chars().take(120).collect())
}

/// Parse a status reply.
pub fn parse_status(reply: &Value) -> Result<Status, DesktopError> {
    check_ok(reply)?;
    let extra =
        PASSTHROUGH.iter().filter_map(|key| reply.get(*key).map(|value| ((*key).to_string(), value.clone()))).collect();
    Ok(Status {
        state: state_of(reply)?,
        epoch: epoch_of(reply)?,
        gen: reply.get("gen").and_then(Value::as_u64).ok_or_else(|| bad("gen"))?,
        holder: holder_of(reply),
        extra,
    })
}

fn captured_at(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => {
            let raw = n.as_f64()?;
            // Seconds or milliseconds since the epoch.
            Some(if raw.abs() < 1e11 { (raw * 1000.0) as i64 } else { raw as i64 })
        }
        Value::String(text) => parse_ms(text),
        _ => None,
    }
}

fn parse_display(reply: &Value) -> Result<Option<Display>, DesktopError> {
    match reply.get("display") {
        None | Some(Value::Null) => Ok(None),
        Some(display) => {
            let text = |key: &str| display.get(key).and_then(Value::as_str).map(|v| v.chars().take(120).collect());
            Ok(Some(Display {
                instance_id: text("instance_id").ok_or_else(|| bad("display.instance_id"))?,
                name: text("name").unwrap_or_default(),
            }))
        }
    }
}

/// Parse a `view_frame` success reply, decoding and sanity-checking the JPEG.
pub fn parse_frame_reply(reply: &Value) -> Result<FrameReply, DesktopError> {
    check_ok(reply)?;
    let frame = match reply.get("frame") {
        None | Some(Value::Null) => None,
        Some(frame) => {
            if frame.get("mime").and_then(Value::as_str) != Some("image/jpeg") {
                return Err(bad("frame.mime"));
            }
            let data = frame.get("data_b64").and_then(Value::as_str).ok_or_else(|| bad("frame.data_b64"))?;
            if data.len() > MAX_FRAME_BYTES * 4 / 3 + 8 {
                return Err(bad("frame too large"));
            }
            let jpeg = base64::engine::general_purpose::STANDARD.decode(data).map_err(|_| bad("frame.data_b64"))?;
            let declared = frame.get("bytes").and_then(Value::as_u64);
            if jpeg.len() > MAX_FRAME_BYTES
                || !jpeg.starts_with(&[0xFF, 0xD8])
                || declared.is_some_and(|n| n != jpeg.len() as u64)
            {
                return Err(bad("frame bytes"));
            }
            let dim = |key: &str| frame.get(key).and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok());
            Some(Frame {
                jpeg,
                width: dim("width").ok_or_else(|| bad("frame.width"))?,
                height: dim("height").ok_or_else(|| bad("frame.height"))?,
            })
        }
    };
    let captured_at_ms = reply.get("captured_at").and_then(captured_at);
    if frame.is_some() && captured_at_ms.is_none() {
        return Err(bad("captured_at"));
    }
    let age_ms = reply.get("age_ms").and_then(Value::as_u64);
    if frame.is_some() && age_ms.is_none() {
        return Err(bad("age_ms"));
    }
    Ok(FrameReply {
        frame,
        state: state_of(reply)?,
        holder: holder_of(reply),
        epoch: epoch_of(reply)?,
        gen: reply.get("gen").and_then(Value::as_u64).ok_or_else(|| bad("gen"))?,
        display: parse_display(reply)?,
        captured_at_ms,
        age_ms,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn frame_reply(frame: Value) -> Value {
        json!({"ok": true, "frame": frame, "state": "agent", "holder_label": "a", "epoch": "e1", "gen": 2,
            "display": {"instance_id": "d", "name": ":99"}, "captured_at": "2027-01-15T08:00:00Z", "age_ms": 40})
    }

    fn good_frame() -> Value {
        // FF D8 FF D9 -> "/9j/2Q=="
        json!({"mime": "image/jpeg", "width": 4, "height": 3, "bytes": 4, "data_b64": "/9j/2Q=="})
    }

    #[test]
    fn a_good_frame_parses_and_anything_off_contract_is_an_error() {
        let ok = parse_frame_reply(&frame_reply(good_frame())).expect("parse");
        assert_eq!((ok.epoch.as_str(), ok.gen, ok.state), ("e1", 2, DeskState::Agent));
        assert_eq!((ok.captured_at_ms, ok.age_ms), (Some(1_800_000_000_000), Some(40)));
        assert_eq!(ok.frame.map(|f| f.jpeg), Some(vec![0xFF, 0xD8, 0xFF, 0xD9]));
        let mut cases = Vec::new();
        for (key, value) in [
            ("mime", json!("image/png")),
            ("data_b64", json!("not base64!!")),
            ("data_b64", json!("AAAA")),
            ("bytes", json!(99)),
            ("width", json!(-1)),
        ] {
            let mut frame = good_frame();
            frame[key] = value;
            cases.push(frame_reply(frame));
        }
        let mut no_time = frame_reply(good_frame());
        no_time["captured_at"] = Value::Null;
        cases.push(no_time);
        let mut no_age = frame_reply(good_frame());
        no_age.as_object_mut().expect("object").remove("age_ms");
        cases.push(no_age);
        let mut odd_state = frame_reply(good_frame());
        odd_state["state"] = json!("sleeping");
        cases.push(odd_state);
        for case in cases {
            assert!(parse_frame_reply(&case).is_err(), "{case}");
        }
        // No X server: a null frame is a normal answer.
        let none = parse_frame_reply(&frame_reply(Value::Null)).expect("null frame");
        assert!(none.frame.is_none());
    }

    #[test]
    fn refusals_keep_their_code_and_retry_hint() {
        let refused = json!({"ok": false, "code": "rate_limited", "retry_after_ms": 250});
        assert_eq!(
            parse_frame_reply(&refused),
            Err(DesktopError::Refused { code: "rate_limited".into(), retry_after_ms: Some(250) })
        );
        assert!(matches!(parse_status(&json!({"ok": false})), Err(DesktopError::Refused { .. })));
    }

    #[test]
    fn status_needs_a_known_state_and_both_fence_numbers() {
        let status = parse_status(&json!({"ok": true, "state": "human", "epoch": "8a2e603bfe35c39fda101dffbca28de3", "gen": 9, "lease_id": "x",
            "persist_ok": true, "frame_capture": "idle"}))
        .expect("status");
        assert_eq!(
            (status.state, status.epoch.as_str(), status.gen),
            (DeskState::Human, "8a2e603bfe35c39fda101dffbca28de3", 9)
        );
        assert!(status.extra.contains_key("persist_ok") && !status.extra.contains_key("lease_id"));
        for bad in [
            json!({"ok": true, "state": "weird", "epoch": "e", "gen": 1}),
            json!({"ok": true, "state": "free", "gen": 1}),
            json!({"ok": true, "state": "free", "epoch": "e"}),
            // The epoch is an opaque id: numbers, empty, or header-unsafe text are off contract.
            json!({"ok": true, "state": "free", "epoch": 1, "gen": 1}),
            json!({"ok": true, "state": "free", "epoch": "", "gen": 1}),
            json!({"ok": true, "state": "free", "epoch": "a\r\nx", "gen": 1}),
        ] {
            assert!(parse_status(&bad).is_err());
        }
    }
}
