//! Read-only streaming of Google Drive videos linked in threads.
//!
//! The videos stay private in Drive, shared as Viewer with a service account.
//! Bytes pass through hive-api and are never stored here. Off unless
//! `HIVE_DRIVE_SERVICE_ACCOUNT_FILE` is set.
//!
//! Video players issue their own ranged requests and cannot sign them, so a
//! checked device gets a *ticket*: a random, expiring name for one file.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

use crate::error::{Error, Res};
use crate::google::GoogleToken;
use crate::jstime::now_ms;

const SCOPE: &str = "https://www.googleapis.com/auth/drive.readonly";
const API: &str = "https://www.googleapis.com";
/// How long a ticket plays for. Long enough to pause and come back.
const TICKET_MS: i64 = 4 * 60 * 60 * 1000;
/// Most live tickets; the oldest goes first.
const MAX_TICKETS: usize = 500;
/// Largest preview picture passed on.
const MAX_POSTER_BYTES: usize = 5 * 1024 * 1024;

/// Drive settings from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveSettings {
    /// Service-account JSON; the video folders are shared with its address.
    pub service_account_file: PathBuf,
}

/// What a player needs to know about a video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveVideo {
    /// Drive file id.
    pub id: String,
    /// File name.
    pub name: String,
    /// `video/*`, as the player is told.
    pub mime_type: String,
    /// Size in bytes, when Drive reports it.
    pub size: Option<u64>,
    /// Google-hosted preview picture.
    poster: Option<String>,
}

#[derive(Clone)]
struct Ticket {
    id: String,
    mime_type: String,
    expires: i64,
}

/// Reads Drive as the service account.
pub struct Drive {
    token: GoogleToken,
    api: String,
    http: reqwest::Client,
    tickets: Mutex<HashMap<String, Ticket>>,
}

/// The file id in a Drive file link (`/file/d/<id>/…`, `/open?id=` or
/// `/uc?id=`), or `None` for anything else.
pub fn file_id(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("drive.google.com") {
        return None;
    }
    let parts: Vec<&str> = url.path_segments()?.collect();
    let id = match parts.as_slice() {
        ["file", "d", id, ..] | ["file", "u", _, "d", id, ..] => (*id).to_string(),
        ["open" | "uc"] => url.query_pairs().find(|(k, _)| k == "id")?.1.into_owned(),
        _ => return None,
    };
    let valid =
        (20..=100).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    valid.then_some(id)
}

/// The type a player is given for a Drive file, or `None` when it is not a
/// video. Drive labels some MP4 uploads `application/mp4`.
pub fn player_type(mime_type: &str) -> Option<String> {
    match mime_type {
        "application/mp4" => Some("video/mp4".to_string()),
        other if other.starts_with("video/") => Some(other.to_string()),
        _ => None,
    }
}

/// A single `bytes=a-b` range, the only form players send. Others are dropped
/// (the whole file is a valid answer to a range request).
pub fn single_range(value: &str) -> Option<&str> {
    let (from, to) = value.strip_prefix("bytes=")?.split_once('-')?;
    let digits = |s: &str| s.len() <= 19 && s.bytes().all(|b| b.is_ascii_digit());
    (digits(from) && digits(to) && !(from.is_empty() && to.is_empty())).then_some(value)
}

impl Drive {
    /// Load the service account.
    pub fn new(settings: &DriveSettings) -> Res<Self> {
        Self::with_api(settings, API)
    }

    /// As [`Self::new`], against another API origin (tests).
    pub fn with_api(settings: &DriveSettings, api: &str) -> Res<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            // Per read, not in total: a paused player holds its stream open.
            .read_timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Error::new(e.to_string()))?;
        Ok(Self {
            token: GoogleToken::new(&settings.service_account_file, SCOPE)?,
            api: api.to_string(),
            http,
            tickets: Mutex::default(),
        })
    }

    async fn send(&self, url: &str, range: Option<&str>) -> Res<reqwest::Response> {
        let mut request = self.http.get(url).bearer_auth(self.token.get().await?);
        if let Some(range) = range {
            request = request.header("range", range);
        }
        let response = request.send().await.map_err(|e| Error::new(format!("Drive: {}", e.without_url())))?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.token.forget().await;
        }
        Ok(response)
    }

    /// The video's details; `None` when it is not a video or is not shared
    /// with the service account.
    pub async fn video(&self, id: &str) -> Res<Option<DriveVideo>> {
        let url = format!(
            "{}/drive/v3/files/{id}?supportsAllDrives=true&fields=name,mimeType,size,thumbnailLink,trashed",
            self.api
        );
        let response = self.send(&url, None).await?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(Error::new(format!("Drive answered {status}")));
        }
        let body: Value = response.json().await.map_err(|_| Error::new("Drive sent an unreadable answer"))?;
        let text = |name: &str| body.get(name).and_then(Value::as_str).map(str::to_string);
        let Some(mime_type) = text("mimeType").as_deref().and_then(player_type) else { return Ok(None) };
        if body.get("trashed").and_then(Value::as_bool) == Some(true) {
            return Ok(None);
        }
        Ok(Some(DriveVideo {
            id: id.to_string(),
            name: text("name").unwrap_or_else(|| "Video".into()),
            mime_type,
            size: text("size").and_then(|s| s.parse().ok()),
            poster: text("thumbnailLink"),
        }))
    }

    /// The preview picture as `(content type, bytes)`, once Google has made one.
    pub async fn poster(&self, video: &DriveVideo) -> Res<Option<(String, Vec<u8>)>> {
        let Some(link) = video.poster.as_deref() else { return Ok(None) };
        // The access token goes with this request, so only to Google.
        let google = reqwest::Url::parse(link).is_ok_and(|u| {
            u.scheme() == "https" && u.host_str().is_some_and(|h| h.ends_with(".googleusercontent.com"))
        });
        if !google && !link.starts_with(&format!("{}/", self.api)) {
            return Ok(None);
        }
        // Drive's links end in a size, 220 px by default.
        let link = link.strip_suffix("=s220").map_or_else(|| link.to_string(), |base| format!("{base}=s960"));
        let response = self.send(&link, None).await?;
        if !response.status().is_success() {
            return Ok(None);
        }
        let raw_type = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default();
        let Some(content_type) = crate::media::raster_type(raw_type) else {
            return Ok(None);
        };
        if response.content_length().is_some_and(|n| n > MAX_POSTER_BYTES as u64) {
            return Ok(None);
        }
        let bytes = response.bytes().await.map_err(|e| Error::new(format!("Drive: {}", e.without_url())))?;
        Ok((bytes.len() <= MAX_POSTER_BYTES).then(|| (content_type.to_string(), bytes.to_vec())))
    }

    /// Open the file, or part of it.
    pub async fn open(&self, id: &str, range: Option<&str>) -> Res<reqwest::Response> {
        self.send(&format!("{}/drive/v3/files/{id}?alt=media&supportsAllDrives=true", self.api), range).await
    }

    /// Issue a ticket for a checked device.
    pub fn issue(&self, video: &DriveVideo) -> String {
        let now = now_ms();
        let mut tickets = self.tickets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        tickets.retain(|_, t| t.expires > now);
        // Opening a thread asks about each video in it: reuse a fresh ticket.
        let fresh = |t: &Ticket| t.id == video.id && t.expires - now > TICKET_MS / 2;
        if let Some((ticket, _)) = tickets.iter().find(|(_, t)| fresh(t)) {
            return ticket.clone();
        }
        if tickets.len() >= MAX_TICKETS {
            if let Some(oldest) = tickets.iter().min_by_key(|(_, t)| t.expires).map(|(k, _)| k.clone()) {
                tickets.remove(&oldest);
            }
        }
        let ticket = hex::encode(rand::random::<[u8; 32]>());
        let entry = Ticket { id: video.id.clone(), mime_type: video.mime_type.clone(), expires: now + TICKET_MS };
        tickets.insert(ticket.clone(), entry);
        ticket
    }

    /// The `(file id, type)` a live ticket plays.
    pub fn redeem(&self, ticket: &str) -> Option<(String, String)> {
        let tickets = self.tickets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        tickets.get(ticket).filter(|t| t.expires > now_ms()).map(|t| (t.id.clone(), t.mime_type.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "1AbCdEfGhIjKlMnOpQrStUvWxYz012345";

    #[test]
    fn plays_videos_and_mp4s_labelled_as_applications() {
        assert_eq!(player_type("video/mp4").as_deref(), Some("video/mp4"));
        assert_eq!(player_type("video/quicktime").as_deref(), Some("video/quicktime"));
        assert_eq!(player_type("application/mp4").as_deref(), Some("video/mp4"));
        assert_eq!(player_type("application/pdf"), None);
        assert_eq!(player_type("image/png"), None);
    }

    #[test]
    fn reads_the_id_from_drive_file_links_only() {
        for link in [
            format!("https://drive.google.com/file/d/{ID}/view?usp=drivesdk"),
            format!("https://drive.google.com/file/d/{ID}"),
            format!("https://drive.google.com/file/u/1/d/{ID}/preview"),
            format!("https://drive.google.com/open?id={ID}"),
            format!("https://drive.google.com/uc?export=download&id={ID}"),
        ] {
            assert_eq!(file_id(&link).as_deref(), Some(ID), "{link}");
        }
        for link in [
            format!("http://drive.google.com/file/d/{ID}/view"),
            format!("https://drive.google.com.evil.example/file/d/{ID}/view"),
            format!("https://drive.google.com/drive/folders/{ID}"),
            "https://drive.google.com/file/d/short/view".to_string(),
            "https://drive.google.com/file/d/1AbCdEfGhIjKlMnOpQrB'OR'1'='1/view".to_string(),
        ] {
            assert_eq!(file_id(&link), None, "{link}");
        }
    }

    #[test]
    fn passes_on_single_ranges_only() {
        for ok in ["bytes=0-1", "bytes=500-", "bytes=-500"] {
            assert_eq!(single_range(ok), Some(ok));
        }
        for bad in ["bytes=-", "bytes=0-1,5-9", "items=0-1", "bytes=a-b", "bytes=0"] {
            assert_eq!(single_range(bad), None, "{bad}");
        }
    }
}
