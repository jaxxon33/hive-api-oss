//! Read thread titles from hive-api.
//!
//! Agents run this static binary inside their containers. It signs with
//! `BUZZ_PRIVATE_KEY` and speaks plain HTTP, so the container needs neither
//! cargo nor curl.
//!
//! Environment:
//! - `HIVE_TITLES_URL` (default `http://172.17.0.1:3192`, the Docker bridge)
//!   is where the request is sent.
//! - `HIVE_TITLES_ORIGIN` is the origin written into the NIP-98 `u` tag. It
//!   must be one of hive-api's `HIVE_PUBLIC_ORIGINS`. The dialed URL and the
//!   signed origin may differ. A build can bake in a default by setting
//!   `HIVE_TITLES_DEFAULT_ORIGIN` at compile time; otherwise it is required.

use std::env;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use anyhow::{bail, Context};
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

const DEFAULT_URL: &str = "http://172.17.0.1:3192";
/// Optional default origin baked in at build time.
const DEFAULT_ORIGIN: Option<&str> = option_env!("HIVE_TITLES_DEFAULT_ORIGIN");

/// Request URL and the NIP-98 `u` value for one query string (`root=…&root=…`).
fn targets(base: &str, origin: &str, query: &str) -> anyhow::Result<(String, String)> {
    let base = base.trim().trim_end_matches('/');
    let origin = origin.trim().trim_end_matches('/');
    if !base.starts_with("http://") {
        bail!("HIVE_TITLES_URL must be http:// (the titles bridge). Got {base}");
    }
    if base.trim_start_matches("http://").contains('/') {
        bail!("HIVE_TITLES_URL must be an origin with no path");
    }
    if !(origin.starts_with("http://") || origin.starts_with("https://")) {
        bail!("HIVE_TITLES_ORIGIN must be an http(s) origin");
    }
    let path = format!("/api/titles?{query}");
    Ok((format!("{base}{path}"), format!("{origin}{path}")))
}

fn env_or(name: &str, default: &str) -> String {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn host_port(base: &str) -> anyhow::Result<(String, u16)> {
    let rest = base.trim_start_matches("http://");
    match rest.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && !port.is_empty() && !host.contains(':') => {
            Ok((host.to_string(), port.parse().context("HIVE_TITLES_URL port")?))
        }
        _ => Ok((rest.to_string(), 80)),
    }
}

fn sign(keys: &Keys, signed_url: &str) -> anyhow::Result<String> {
    let created_at =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let event = EventBuilder::new(Kind::Custom(27235), "")
        .tags(vec![
            Tag::parse(["u", signed_url]).map_err(|error| anyhow::anyhow!("{error}"))?,
            Tag::parse(["method", "GET"]).map_err(|error| anyhow::anyhow!("{error}"))?,
        ])
        .custom_created_at(Timestamp::from_secs(created_at))
        .sign_with_keys(keys)
        .map_err(|_| anyhow::anyhow!("could not sign the title request"))?;
    Ok(format!(
        "Nostr {}",
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, serde_json::to_vec(&event)?)
    ))
}

fn http_get(host: &str, port: u16, path_and_query: &str, authorization: &str) -> anyhow::Result<String> {
    let mut stream = TcpStream::connect((host, port)).with_context(|| format!("could not reach {host}:{port}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(15)))?;
    let host_header = if port == 80 { host.to_string() } else { format!("{host}:{port}") };
    let request = format!(
        "GET {path_and_query} HTTP/1.1\r\nHost: {host_header}\r\nAuthorization: {authorization}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes())?;
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let (head, body) = text.split_once("\r\n\r\n").context("hive-api returned no HTTP headers")?;
    let status = head.lines().next().context("empty HTTP status")?;
    let code = status.split_whitespace().nth(1).context("HTTP status has no code")?;
    let payload = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        decode_chunked(body).context("chunked body")?
    } else {
        body.to_string()
    };
    if !code.starts_with('2') {
        bail!("hive-api answered {code}: {}", payload.trim());
    }
    Ok(payload)
}

fn decode_chunked(body: &str) -> anyhow::Result<String> {
    let mut rest = body.as_bytes();
    let mut out = Vec::new();
    loop {
        let end = rest.windows(2).position(|pair| pair == b"\r\n").context("chunk size")?;
        let line = std::str::from_utf8(&rest[..end])?;
        let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).context("chunk size")?;
        rest = &rest[end + 2..];
        if size == 0 {
            break;
        }
        if rest.len() < size + 2 {
            bail!("truncated chunk");
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
    String::from_utf8(out).context("title response is not utf-8")
}

fn main() -> anyhow::Result<()> {
    let roots: Vec<String> =
        env::args().skip(1).map(|root| root.trim().to_lowercase()).filter(|root| !root.is_empty()).collect();
    if roots.is_empty() || roots.len() > 100 {
        bail!("usage: hive-titles <root-id> [root-id...]  (1 to 100 roots)");
    }
    for root in &roots {
        if root.len() != 64 || !root.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("root must be 64 hex characters");
        }
    }
    let secret = env::var("BUZZ_PRIVATE_KEY").context("set BUZZ_PRIVATE_KEY to this agent's hex secret key")?;
    let keys = Keys::parse(secret.trim()).map_err(|_| anyhow::anyhow!("BUZZ_PRIVATE_KEY is not a nostr secret key"))?;
    let base = env_or("HIVE_TITLES_URL", DEFAULT_URL);
    let origin = env_or("HIVE_TITLES_ORIGIN", DEFAULT_ORIGIN.unwrap_or(""));
    if origin.is_empty() {
        bail!("set HIVE_TITLES_ORIGIN to a hive-api public origin (one of HIVE_PUBLIC_ORIGINS)");
    }
    let query = roots.iter().map(|root| format!("root={root}")).collect::<Vec<_>>().join("&");
    let (request_url, signed_url) = targets(&base, &origin, &query)?;
    let (host, port) = host_port(&base)?;
    let path = request_url
        .trim_start_matches("http://")
        .split_once('/')
        .map(|(_, path)| format!("/{path}"))
        .unwrap_or_else(|| "/".into());
    let body = http_get(&host, port, &path, &sign(&keys, &signed_url)?)?;
    print!("{body}");
    if !body.ends_with('\n') {
        println!();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_url_dials_the_bridge_and_signs_the_given_origin() {
        let (request, signed) = targets(DEFAULT_URL, "https://hive.example.test:3193", "root=ab").unwrap();
        assert_eq!(request, "http://172.17.0.1:3192/api/titles?root=ab");
        assert_eq!(signed, "https://hive.example.test:3193/api/titles?root=ab");
        assert_eq!(host_port(DEFAULT_URL).unwrap(), ("172.17.0.1".into(), 3192));
    }

    #[test]
    fn origin_override_keeps_the_same_query() {
        let query = "root=aa&root=bb";
        let (request, signed) = targets("http://10.0.0.2:3192/", "https://hive.example/", query).unwrap();
        assert_eq!(request, format!("http://10.0.0.2:3192/api/titles?{query}"));
        assert_eq!(signed, format!("https://hive.example/api/titles?{query}"));
    }

    #[test]
    fn chunked_body_decodes() {
        assert_eq!(decode_chunked("5\r\nhello\r\n0\r\n\r\n").unwrap(), "hello");
    }
}
