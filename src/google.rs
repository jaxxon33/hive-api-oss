//! Google OAuth access tokens for a service account, shared by Android push
//! ([`crate::push`]) and Drive video ([`crate::drive`]).

use std::path::Path;
use std::time::Duration;

use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::{Error, Res};
use crate::jstime::now_ms;

/// The parts of a Google service-account file we use.
#[derive(Deserialize)]
struct ServiceAccount {
    project_id: String,
    client_email: String,
    private_key: String,
    #[serde(default = "google_token_uri")]
    token_uri: String,
}

fn google_token_uri() -> String {
    "https://oauth2.googleapis.com/token".into()
}

/// A service account's access token for one scope, cached until shortly
/// before it expires and minted from an RS256-signed assertion.
pub struct GoogleToken {
    /// The account's Google Cloud project.
    pub project_id: String,
    client_email: String,
    pub(crate) token_uri: String,
    scope: &'static str,
    pub(crate) key: ring::signature::RsaKeyPair,
    client: reqwest::Client,
    token: tokio::sync::Mutex<Option<(i64, String)>>,
}

impl GoogleToken {
    /// Load the service account. Errors when the file is missing or its key
    /// is not a PKCS#8 RSA key.
    pub fn new(path: &Path, scope: &'static str) -> Res<Self> {
        let raw = std::fs::read(path).map_err(|e| Error::new(format!("cannot read {}: {e}", path.display())))?;
        let account: ServiceAccount =
            serde_json::from_slice(&raw).map_err(|e| Error::new(format!("invalid Google service account: {e}")))?;
        let key = rsa_key_from_pem(&account.private_key)?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| Error::new(e.to_string()))?;
        Ok(Self {
            project_id: account.project_id,
            client_email: account.client_email,
            token_uri: account.token_uri,
            scope,
            key,
            client,
            token: tokio::sync::Mutex::new(None),
        })
    }

    /// The signed JWT that is exchanged for an access token.
    pub(crate) fn assertion(&self, now: i64) -> Res<String> {
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header = b64.encode(json!({ "alg": "RS256", "typ": "JWT" }).to_string());
        let claims = b64.encode(
            json!({
                "iss": self.client_email,
                "scope": self.scope,
                "aud": self.token_uri,
                "iat": now,
                "exp": now + 3600,
            })
            .to_string(),
        );
        let input = format!("{header}.{claims}");
        let mut signature = vec![0; self.key.public().modulus_len()];
        self.key
            .sign(
                &ring::signature::RSA_PKCS1_SHA256,
                &ring::rand::SystemRandom::new(),
                input.as_bytes(),
                &mut signature,
            )
            .map_err(|_| Error::new("could not sign the Google assertion"))?;
        Ok(format!("{input}.{}", b64.encode(signature)))
    }

    /// The current access token, minting one when needed.
    pub async fn get(&self) -> Res<String> {
        let now = now_ms() / 1000;
        let mut cached = self.token.lock().await;
        if let Some((until, token)) = cached.as_ref() {
            if now < *until {
                return Ok(token.clone());
            }
        }
        let assertion = self.assertion(now)?;
        // The assertion is URL-safe base64 and dots, so it needs no escaping.
        let form = format!("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion={assertion}");
        let response = self
            .client
            .post(&self.token_uri)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form)
            .send()
            .await
            .map_err(|e| Error::new(format!("Google token: {e}")))?;
        let status = response.status().as_u16();
        let body: Value = response.json().await.unwrap_or_default();
        let Some(token) = body.get("access_token").and_then(Value::as_str) else {
            let reason = body.get("error").and_then(Value::as_str).unwrap_or_default();
            return Err(Error::new(format!("Google token: {status} {reason}")));
        };
        let life = body.get("expires_in").and_then(Value::as_i64).unwrap_or(3600);
        *cached = Some((now + (life - 300).max(60), token.to_string()));
        Ok(token.to_string())
    }

    /// Forget the cached token (Google answered 401).
    pub async fn forget(&self) {
        *self.token.lock().await = None;
    }
}

/// Parse a PKCS#8 PEM RSA private key (the service account's `private_key`).
fn rsa_key_from_pem(pem: &str) -> Res<ring::signature::RsaKeyPair> {
    let body: String =
        pem.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("-----")).collect::<Vec<_>>().concat();
    let der = base64::engine::general_purpose::STANDARD
        .decode(body)
        .map_err(|_| Error::new("invalid Google service account key: not base64"))?;
    ring::signature::RsaKeyPair::from_pkcs8(&der)
        .map_err(|e| Error::new(format!("invalid Google service account key: {e}")))
}
