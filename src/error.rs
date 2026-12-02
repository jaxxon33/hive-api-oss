//! One error type for the whole API: a message that is safe to show, plus the
//! redaction buzz-ui applied to error text.

use std::fmt;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use regex::Regex;
use serde_json::json;

/// A failure carrying the user-visible message (buzz-ui threw plain `Error`s).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

/// Result alias used across the crate.
pub type Res<T> = Result<T, Error>;

impl Error {
    /// Build an error from anything displayable.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<String> for Error {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for Error {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Self(value.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(value: serde_json::Error) -> Self {
        Self(value.to_string())
    }
}

impl From<sqlx::Error> for Error {
    fn from(value: sqlx::Error) -> Self {
        Self(format!("database error: {value}"))
    }
}

/// Strip OpenRouter-style keys and env assignments from error text
/// (`redactSecretValues` in buzz-ui).
pub fn redact_secret_values(message: &str) -> String {
    use std::sync::OnceLock;
    static KEY: OnceLock<Option<Regex>> = OnceLock::new();
    static ASSIGN: OnceLock<Option<Regex>> = OnceLock::new();
    let key = KEY.get_or_init(|| Regex::new(r"sk-or-v1-[A-Za-z0-9_-]+").ok());
    let assign = ASSIGN.get_or_init(|| {
        Regex::new(r"\b(OPENROUTER_API_KEY|OPENAI_COMPAT_API_KEY|BUZZ_PRIVATE_KEY|BUZZ_AUTH_TAG)=\S+").ok()
    });
    let mut out = message.to_string();
    if let Some(re) = key {
        out = re.replace_all(&out, "sk-or-v1-…").into_owned();
    }
    if let Some(re) = assign {
        out = re.replace_all(&out, "$1=…").into_owned();
    }
    out
}

/// An error response: `{ "error": message }` with a status code.
#[derive(Debug, Clone)]
pub struct ApiError {
    /// HTTP status.
    pub status: u16,
    /// Message (redacted on the way out).
    pub message: String,
}

impl ApiError {
    /// Build from a status and message.
    pub fn new(status: u16, message: impl fmt::Display) -> Self {
        Self { status, message: message.to_string() }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = json!({ "error": redact_secret_values(&self.message) });
        (status, axum::Json(body)).into_response()
    }
}
