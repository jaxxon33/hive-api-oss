//! Read-only access to the relay's media blobs, for screenshots in threads.
//!
//! The relay serves `/media/<sha256>.<ext>` only to Blossom-signed requests,
//! and hive-api holds no signing key. It reads the same objects straight from
//! the relay's S3 bucket (MinIO), keyed `<sha256>.<ext>`, with thumbnails at
//! `<sha256>.thumb.jpg`. Callers are checked by the route; this module only
//! parses media URLs and fetches bytes.

use std::time::Duration;

use futures_util::future::BoxFuture;
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};

use crate::error::{Error, Res};
use crate::hex_id::is_hex64;

/// Largest blob the media route will return.
pub const MAX_MEDIA_BYTES: usize = 32 * 1024 * 1024;

/// A fetched blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    /// Raw bytes.
    pub bytes: Vec<u8>,
    /// `Content-Type` as stored (may be empty).
    pub content_type: String,
}

/// Where blobs come from. The S3 implementation is [`S3Media`]; tests
/// substitute a fake.
pub trait MediaStore: Send + Sync {
    /// The object at `key`, or `None` when it does not exist.
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Res<Option<Blob>>>;
}

/// A media reference parsed from a relay media URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaRef {
    /// Lowercase hex sha256 of the blob.
    pub sha256: String,
    /// Lowercase file extension, without the dot.
    pub ext: String,
}

impl MediaRef {
    /// The bucket key of the full blob, or of its thumbnail.
    pub fn key(&self, thumb: bool) -> String {
        if thumb {
            format!("{}.thumb.jpg", self.sha256)
        } else {
            format!("{}.{}", self.sha256, self.ext)
        }
    }
}

/// Parse `https://<relay host>/media/<sha256>.<ext>`. Anything else (another
/// host, a query string, a path that is not a content-addressed file) is
/// refused, so the route can never be used to fetch arbitrary objects.
pub fn parse_media_url(url: &str, relay_host: &str) -> Res<MediaRef> {
    let invalid = || Error::new("url must be a media URL on the relay");
    if relay_host.is_empty() {
        return Err(Error::new("relay host is not configured"));
    }
    let prefix = format!("https://{relay_host}/media/");
    let file = url.strip_prefix(&prefix).ok_or_else(invalid)?;
    let (sha256, ext) = file.split_once('.').ok_or_else(invalid)?;
    let ext = ext.to_ascii_lowercase();
    let ext_ok = !ext.is_empty() && ext.len() <= 5 && ext.bytes().all(|b| b.is_ascii_alphanumeric());
    if !is_hex64(sha256) || !ext_ok {
        return Err(invalid());
    }
    Ok(MediaRef { sha256: sha256.to_ascii_lowercase(), ext })
}

/// The image type for a file extension, used when the stored type is missing.
pub fn content_type_for_ext(ext: &str) -> Option<&'static str> {
    match ext {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "heic" => Some("image/heic"),
        "avif" => Some("image/avif"),
        _ => None,
    }
}

/// A stored type that is safe to serve as an image. SVG is not: opened on its
/// own it is a document that can run scripts on this origin.
pub fn raster_type(content_type: &str) -> Option<&'static str> {
    match content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        "image/heic" => Some("image/heic"),
        "image/heif" => Some("image/heif"),
        "image/avif" => Some("image/avif"),
        "image/bmp" => Some("image/bmp"),
        "image/tiff" => Some("image/tiff"),
        _ => None,
    }
}

/// S3 (MinIO) settings for the relay's media bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Settings {
    /// Endpoint, e.g. `http://127.0.0.1:9000`.
    pub endpoint: String,
    /// Bucket name.
    pub bucket: String,
    /// Region (MinIO accepts any; `us-east-1` by default).
    pub region: String,
    /// Access key id.
    pub access_key: String,
    /// Secret key.
    pub secret_key: String,
}

/// Reads blobs with short-lived presigned GETs (path-style, as the relay does).
pub struct S3Media {
    bucket: Bucket,
    credentials: Credentials,
    http: reqwest::Client,
}

impl S3Media {
    /// Build a reader for the configured bucket.
    pub fn new(settings: &S3Settings) -> Res<Self> {
        let endpoint = settings
            .endpoint
            .parse()
            .map_err(|_| Error::new(format!("invalid media S3 endpoint: {}", settings.endpoint)))?;
        let bucket = Bucket::new(endpoint, UrlStyle::Path, settings.bucket.clone(), settings.region.clone())
            .map_err(|e| Error::new(format!("invalid media S3 bucket: {e}")))?;
        let credentials = Credentials::new(settings.access_key.clone(), settings.secret_key.clone());
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| Error::new(format!("could not build the media client: {e}")))?;
        Ok(Self { bucket, credentials, http })
    }
}

impl MediaStore for S3Media {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Res<Option<Blob>>> {
        Box::pin(async move {
            let url = self.bucket.get_object(Some(&self.credentials), key).sign(Duration::from_secs(60));
            let response = self
                .http
                .get(url)
                .send()
                .await
                .map_err(|e| Error::new(format!("media storage unreachable: {}", e.without_url())))?;
            let status = response.status();
            if status == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !status.is_success() {
                return Err(Error::new(format!("media storage answered {status}")));
            }
            if response.content_length().is_some_and(|n| n > MAX_MEDIA_BYTES as u64) {
                return Err(Error::new("media is too large"));
            }
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let bytes =
                response.bytes().await.map_err(|e| Error::new(format!("media read failed: {}", e.without_url())))?;
            if bytes.len() > MAX_MEDIA_BYTES {
                return Err(Error::new("media is too large"));
            }
            Ok(Some(Blob { bytes: bytes.to_vec(), content_type }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "relay.example.test";
    fn sha() -> String {
        "ab".repeat(32)
    }

    #[test]
    fn parses_a_relay_media_url() {
        let parsed = parse_media_url(&format!("https://{HOST}/media/{}.PNG", sha()), HOST).unwrap();
        assert_eq!(parsed, MediaRef { sha256: sha(), ext: "png".into() });
        assert_eq!(parsed.key(false), format!("{}.png", sha()));
        assert_eq!(parsed.key(true), format!("{}.thumb.jpg", sha()));
    }

    #[test]
    fn refuses_anything_that_is_not_a_relay_media_file() {
        for url in [
            format!("http://{HOST}/media/{}.png", sha()),
            format!("https://evil.example/media/{}.png", sha()),
            format!("https://{HOST}/media/{}.png?x=1", sha()),
            format!("https://{HOST}/media/{}", sha()),
            format!("https://{HOST}/media/../{}.png", sha()),
            format!("https://{HOST}/media/{}.png/x", sha()),
            format!("https://{HOST}/media/zz{}.png", &sha()[2..]),
            format!("https://{HOST}/other/{}.png", sha()),
        ] {
            assert!(parse_media_url(&url, HOST).is_err(), "accepted {url}");
        }
        assert!(parse_media_url(&format!("https://{HOST}/media/{}.png", sha()), "").is_err());
    }

    #[test]
    fn only_raster_images_are_served() {
        assert_eq!(raster_type("image/PNG; charset=x"), Some("image/png"));
        for refused in ["image/svg+xml", "image/svg+xml; charset=utf-8", "text/html", "image/", ""] {
            assert_eq!(raster_type(refused), None, "{refused}");
        }
    }

    #[test]
    fn maps_image_extensions() {
        assert_eq!(content_type_for_ext("jpeg"), Some("image/jpeg"));
        assert_eq!(content_type_for_ext("txt"), None);
    }
}
