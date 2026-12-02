//! The beekeeper's bearer token, checked against its stored hash.

use std::path::Path;

use axum::http::HeaderMap;

use super::gate::read_bearer_token;
use super::store::{safe_equal_hex, sha256_hex};

/// Check `Authorization: Bearer <64 hex>` against the hash in `file`
/// (written by the deploy tooling as `proposal-token.sha256`).
pub async fn verify_proposal_token(headers: &HeaderMap, file: &Path) -> bool {
    let Some(token) = read_bearer_token(headers) else {
        return false;
    };
    let Ok(stored) = tokio::fs::read_to_string(file).await else {
        return false;
    };
    safe_equal_hex(&sha256_hex(&token), stored.trim().to_lowercase().as_str())
}
