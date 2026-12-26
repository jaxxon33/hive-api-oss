//! How requests reach the daemon: one length-prefixed JSON frame out, one
//! back (a 4-byte big-endian length, then that many bytes of JSON; the
//! framing `cu-exec` and `ownerctl.mjs` use).
//! [`DesktopTransport`] is the seam the service and its tests use;
//! [`SshTransport`] is the real thing (`ssh … cu-exec --watch`).

use std::ffi::OsString;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use super::settings::DesktopSettings;
use crate::error::{Error, Res};

/// The only executable ever run.
pub const SSH_PROGRAM: &str = "/usr/bin/ssh";
/// A reply frame larger than this is a protocol error (a JPEG frame in base64
/// is far below it).
pub const MAX_REPLY_BYTES: u64 = 8 * 1024 * 1024;

/// Why a call produced no reply. The distinction matters for writes:
/// [`TransportError::NotSent`] is the only variant that proves the daemon
/// never saw the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// The request could not even be started (no ssh binary, spawn failed).
    NotSent(String),
    /// No complete reply within the deadline: the outcome is unknown.
    Timeout,
    /// The connection failed or closed after the request may have been sent.
    Failed(String),
    /// A reply arrived but was not the expected JSON frame.
    Protocol(String),
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSent(why) => write!(f, "could not reach the desktop: {why}"),
            Self::Timeout => f.write_str("the desktop did not answer in time"),
            Self::Failed(why) => write!(f, "the desktop connection failed: {why}"),
            Self::Protocol(why) => write!(f, "unexpected desktop reply: {why}"),
        }
    }
}

/// A boxed future, so the trait is object safe without extra crates.
pub type CallFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, TransportError>> + Send + 'a>>;

/// One request → one reply with the same `id`. Implementations must honour
/// `timeout` themselves (and clean up whatever they started); the service
/// adds its own backstop.
pub trait DesktopTransport: Send + Sync {
    /// Send `request` (an object with an `id`) and return the reply object.
    fn call(&self, request: Value, timeout: Duration) -> CallFuture<'_>;
}

/// The fixed argv for `ssh`: nothing in it comes from an HTTP request.
pub fn ssh_args(settings: &DesktopSettings) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    args.push("-i".into());
    args.push(settings.key.clone().into_os_string());
    for option in ["BatchMode=yes", "IdentitiesOnly=yes", "StrictHostKeyChecking=yes"] {
        args.push("-o".into());
        args.push(option.into());
    }
    args.push("-o".into());
    let mut known = OsString::from("UserKnownHostsFile=");
    known.push(&settings.known_hosts);
    args.push(known);
    args.push("-T".into());
    args.push(format!("{}@{}", settings.user, settings.host).into());
    args
}

/// Runs `/usr/bin/ssh` once per call. Each call is its own process, so
/// separate [`SshTransport`] values never share a connection or a queue.
#[derive(Debug, Clone)]
pub struct SshTransport {
    settings: DesktopSettings,
}

impl SshTransport {
    /// Check that the executable, key and known-hosts file exist.
    pub fn new(settings: DesktopSettings) -> Res<Self> {
        for (what, path) in [
            ("ssh", std::path::Path::new(SSH_PROGRAM)),
            ("HIVE_DESKTOP_SSH_KEY", settings.key.as_path()),
            ("HIVE_DESKTOP_KNOWN_HOSTS", settings.known_hosts.as_path()),
        ] {
            if !path.is_file() {
                return Err(Error::new(format!("{what}: {} is not a file", path.display())));
            }
        }
        Ok(Self { settings })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(SSH_PROGRAM);
        command.args(ssh_args(&self.settings)).env_clear();
        command
    }
}

impl DesktopTransport for SshTransport {
    fn call(&self, request: Value, timeout: Duration) -> CallFuture<'_> {
        let command = self.command();
        Box::pin(async move { exchange(command, &request, timeout).await })
    }
}

/// Spawn `command`, write the request as one frame, read one frame back, and
/// make sure the child is gone either way. The deadline covers the whole
/// exchange.
pub(crate) async fn exchange(
    mut command: Command,
    request: &Value,
    timeout: Duration,
) -> Result<Value, TransportError> {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let body = serde_json::to_vec(request).map_err(|e| TransportError::NotSent(e.to_string()))?;
    let length = u32::try_from(body.len()).map_err(|_| TransportError::NotSent("request too large".into()))?;
    let mut frame = length.to_be_bytes().to_vec();
    frame.extend_from_slice(&body);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    let mut child = command.spawn().map_err(|e| TransportError::NotSent(e.to_string()))?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.start_kill();
        return Err(TransportError::NotSent("no pipes".into()));
    };
    let io = async {
        stdin.write_all(&frame).await.map_err(|e| TransportError::Failed(e.to_string()))?;
        stdin.flush().await.map_err(|e| TransportError::Failed(e.to_string()))?;
        let mut stdout = stdout;
        let closed = |e: std::io::Error| TransportError::Failed(format!("connection closed before a reply: {e}"));
        let mut header = [0u8; 4];
        stdout.read_exact(&mut header).await.map_err(closed)?;
        let length = u64::from(u32::from_be_bytes(header));
        if length > MAX_REPLY_BYTES {
            return Err(TransportError::Protocol("reply too large".into()));
        }
        let mut reply = vec![0u8; usize::try_from(length).unwrap_or(0)];
        stdout.read_exact(&mut reply).await.map_err(closed)?;
        Ok(reply)
    };
    let outcome = tokio::time::timeout(timeout, io).await;
    // Whatever happened, the process must not outlive the call.
    drop(stdin);
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
    let reply = outcome.map_err(|_| TransportError::Timeout)??;
    let value: Value =
        serde_json::from_slice(&reply).map_err(|_| TransportError::Protocol("reply is not JSON".into()))?;
    if !value.is_object() || value.get("id") != Some(&id) {
        return Err(TransportError::Protocol("reply does not echo the request id".into()));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use serde_json::json;

    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    /// A shell `printf` that writes `json` as one frame (octal length prefix).
    fn reply(json: &str) -> String {
        let n = u32::try_from(json.len()).expect("len").to_be_bytes();
        format!("printf '\\{:03o}\\{:03o}\\{:03o}\\{:03o}%s' '{json}'", n[0], n[1], n[2], n[3])
    }

    /// Read (and discard) one request frame of `len` bytes of JSON.
    fn skip(len: usize) -> String {
        format!("head -c {} >/dev/null", len + 4)
    }

    #[test]
    fn the_argv_is_fixed_and_built_only_from_validated_settings() {
        let settings = DesktopSettings::new("desktop.example", "hive-desktop", "/k/key".into(), "/k/known".into())
            .expect("settings");
        let args: Vec<String> = ssh_args(&settings).iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(
            args,
            [
                "-i",
                "/k/key",
                "-o",
                "BatchMode=yes",
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "UserKnownHostsFile=/k/known",
                "-T",
                "hive-desktop@desktop.example"
            ]
        );
        assert_eq!(SSH_PROGRAM, "/usr/bin/ssh");
    }

    #[tokio::test]
    async fn one_frame_out_one_frame_back_with_the_id_echoed() {
        let request = json!({"id": "s", "op": "status"});
        let len = serde_json::to_vec(&request).expect("json").len();
        let echo = sh(&format!("{}; {}", skip(len), reply(r#"{"id":"s","ok":true,"state":"free"}"#)));
        assert_eq!(
            exchange(echo, &request, Duration::from_secs(5)).await,
            Ok(json!({"id": "s", "ok": true, "state": "free"}))
        );
        // The request really is written as a 4-byte big-endian length plus the JSON: echo it back unchanged.
        let request = json!({"id": "o", "op": "stop"});
        let len = serde_json::to_vec(&request).expect("json").len();
        let cat = sh(&format!("head -c {}", len + 4));
        assert_eq!(exchange(cat, &request, Duration::from_secs(5)).await, Ok(request));
    }

    #[tokio::test]
    async fn a_silent_child_times_out_and_is_killed() {
        let started = Instant::now();
        let hang = sh("head -c 4 >/dev/null; sleep 30");
        let result = exchange(hang, &json!({"id": "s"}), Duration::from_millis(200)).await;
        assert_eq!(result, Err(TransportError::Timeout));
        assert!(started.elapsed() < Duration::from_secs(5), "must not wait for the child");
    }

    #[tokio::test]
    async fn bad_replies_are_protocol_errors_and_a_closed_pipe_is_a_failure() {
        let wrong_id = sh(&format!("head -c 4 >/dev/null; {}", reply(r#"{"id":"zzz","ok":true}"#)));
        assert!(matches!(
            exchange(wrong_id, &json!({"id": "s"}), Duration::from_secs(5)).await,
            Err(TransportError::Protocol(_))
        ));
        let junk = sh(&format!("head -c 4 >/dev/null; {}", reply("not json")));
        assert!(matches!(
            exchange(junk, &json!({"id": "s"}), Duration::from_secs(5)).await,
            Err(TransportError::Protocol(_))
        ));
        // A newline-terminated line is not a frame: its first bytes read as a huge length.
        let line = sh(r#"head -c 4 >/dev/null; printf '{"id":"s","ok":true}\n'"#);
        assert!(matches!(
            exchange(line, &json!({"id": "s"}), Duration::from_secs(5)).await,
            Err(TransportError::Protocol(_))
        ));
        let short = sh(r"head -c 4 >/dev/null; printf '\000\000\000\050{}'");
        assert!(matches!(
            exchange(short, &json!({"id": "s"}), Duration::from_secs(5)).await,
            Err(TransportError::Failed(_))
        ));
        let closed = sh("head -c 4 >/dev/null; exit 255");
        assert!(matches!(
            exchange(closed, &json!({"id": "s"}), Duration::from_secs(5)).await,
            Err(TransportError::Failed(_))
        ));
        let missing = Command::new("/nonexistent/ssh");
        assert!(matches!(
            exchange(missing, &json!({"id": "s"}), Duration::from_secs(5)).await,
            Err(TransportError::NotSent(_))
        ));
    }
}
