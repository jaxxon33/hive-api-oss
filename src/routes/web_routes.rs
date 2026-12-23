//! `/hive/`: the web app (the same interface as the Linux and Android apps,
//! built by hive-linux-oss `npm run build:web`), served from `HIVE_WEB_DIR` so
//! it shares this origin and its owner session cookie.

use std::path::{Path as FsPath, PathBuf};

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::Response;

use super::fail;
use crate::state::AppState;

/// Everything the page may load comes from this server. The only inline part
/// is Svelte's style attributes; scripts are files.
const PAGE_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
     img-src 'self' blob: data:; media-src 'self' blob:; font-src 'self'; connect-src 'self'; \
     manifest-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

fn content_type(name: &str) -> Option<&'static str> {
    Some(match name.rsplit_once('.')?.1 {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "webmanifest" => "application/manifest+json",
        "wav" => "audio/wav",
        _ => return None,
    })
}

/// The file for a request path, or `None` for anything that is not a plain
/// relative file name (no hidden files, `..`, encoded or empty parts).
fn web_file(root: &FsPath, path: &str) -> Option<PathBuf> {
    let path = if path.is_empty() { "index.html" } else { path };
    let mut file = root.to_path_buf();
    for (depth, part) in path.split('/').enumerate() {
        let plain = !part.is_empty()
            && !part.starts_with('.')
            && part.len() <= 120
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        if !plain || depth > 3 {
            return None;
        }
        file.push(part);
    }
    Some(file)
}

/// `/hive` → `/hive/`, keeping the query (a TV's QR code links `/hive?pair=…`).
pub async fn redirect(State(state): State<AppState>, uri: Uri) -> Response {
    if state.config.web_dir.is_none() {
        return fail(404, "not found");
    }
    let target = uri.query().map_or_else(|| "/hive/".to_string(), |query| format!("/hive/?{query}"));
    Response::builder()
        .status(StatusCode::TEMPORARY_REDIRECT)
        .header(header::LOCATION, target)
        .body(Body::empty())
        .unwrap_or_else(|_| fail(500, "could not build the response"))
}

/// `GET /hive/`.
pub async fn index(state: State<AppState>, headers: HeaderMap) -> Response {
    file(state, headers, Path(String::new())).await
}

/// `GET /hive/<file>`.
pub async fn file(State(state): State<AppState>, headers: HeaderMap, Path(path): Path<String>) -> Response {
    let found = state.config.web_dir.as_deref().and_then(|root| web_file(root, &path));
    let kind = content_type(if path.is_empty() { "index.html" } else { &path });
    let (Some(file), Some(kind)) = (found, kind) else {
        return fail(404, "not found");
    };
    // The build leaves a `.gz` beside each text file.
    let gzip = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|part| part.trim().split(';').next() == Some("gzip")));
    let mut zipped = file.clone().into_os_string();
    zipped.push(".gz");
    let compressed = if gzip { tokio::fs::read(&zipped).await.ok() } else { None };
    let mut response = Response::builder();
    let bytes = match compressed {
        Some(bytes) => {
            response = response.header(header::CONTENT_ENCODING, "gzip");
            bytes
        }
        None => match tokio::fs::read(&file).await {
            Ok(bytes) => bytes,
            Err(_) => return fail(404, "not found"),
        },
    };
    // Vite names everything in assets/ by its content.
    let cache = if path.starts_with("assets/") { "public, max-age=31536000, immutable" } else { "no-cache" };
    response
        .header(header::CONTENT_TYPE, kind)
        .header(header::CACHE_CONTROL, cache)
        .header(header::VARY, "Accept-Encoding")
        .header(header::CONTENT_SECURITY_POLICY, PAGE_POLICY)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::X_FRAME_OPTIONS, "DENY")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header("cross-origin-opener-policy", "same-origin")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| fail(500, "could not build the response"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_files_inside_the_folder_are_served() {
        let root = FsPath::new("/web");
        assert_eq!(web_file(root, ""), Some("/web/index.html".into()));
        assert_eq!(web_file(root, "assets/index-Ab_1.js"), Some("/web/assets/index-Ab_1.js".into()));
        for bad in
            ["../secret", "assets/../../x.js", "/etc/passwd", "a//b.js", ".env", "assets/.x.js", "a\\b.js", "a%2e.js"]
        {
            assert_eq!(web_file(root, bad), None, "{bad}");
        }
        assert_eq!(content_type("notes.txt"), None);
        assert_eq!(content_type("index.html.gz"), None);
    }
}
