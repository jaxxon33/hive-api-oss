//! Client for the optional display bridge (contract in `docs/DISPLAYS.md`).

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::{Error, Res};

/// A TV the bridge can reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeScreen {
    /// Bridge's id for it.
    pub id: String,
    /// Name to show.
    pub name: String,
    /// Where the TV reaches Hive's ticketed pages, e.g. `http://192.0.2.10:8790`.
    pub content_base: String,
}

/// The bridge's view of one TV.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct BridgeStatus {
    /// Command it was last given.
    #[serde(default)]
    pub cmd: Option<String>,
    /// The receiver on the TV called in within the last seconds.
    #[serde(default)]
    pub tv_alive: bool,
    /// It has switched to `cmd`.
    #[serde(default)]
    pub receiver_on_cmd: bool,
    /// The page for `cmd` reports itself visible.
    #[serde(default)]
    pub confirmed: bool,
    /// `on`, `standby`, or none when the TV does not answer.
    #[serde(default)]
    pub power: Option<String>,
}

#[derive(Deserialize)]
struct RawScreen {
    #[serde(default)]
    name: Option<String>,
    content_base: String,
}

/// Talks to the bridge.
pub struct Bridge {
    base: String,
    http: reqwest::Client,
}

fn id_ok(id: &str) -> bool {
    (1..=40).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl Bridge {
    /// A bridge at `base` (an http(s) origin).
    pub fn new(base: &str) -> Res<Self> {
        let url = reqwest::Url::parse(base).map_err(|_| Error::new("invalid HIVE_DISPLAY_BRIDGE_URL"))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() || url.path() != "/" {
            return Err(Error::new("HIVE_DISPLAY_BRIDGE_URL must be an http(s) origin"));
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|e| Error::new(e.to_string()))?;
        Ok(Self { base: url.origin().ascii_serialization(), http })
    }

    async fn call(&self, request: reqwest::RequestBuilder) -> Res<Value> {
        let response = request
            .send()
            .await
            .map_err(|e| Error::new(format!("the TV bridge isn't answering: {}", e.without_url())))?;
        let ok = response.status().is_success();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if ok {
            return Ok(body);
        }
        let said = body.get("message").or_else(|| body.get("error")).and_then(Value::as_str);
        Err(Error::new(said.unwrap_or("the TV bridge refused").to_string()))
    }

    /// The TVs it knows. Entries this client cannot use are left out.
    pub async fn screens(&self) -> Res<Vec<BridgeScreen>> {
        let body = self.call(self.http.get(format!("{}/api/screens", self.base))).await?;
        let raw: BTreeMap<String, Value> = serde_json::from_value(body)?;
        Ok(raw
            .into_iter()
            .filter(|(id, _)| id_ok(id))
            .filter_map(|(id, value)| {
                let screen: RawScreen = serde_json::from_value(value).ok()?;
                let name = screen.name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| id.clone());
                Some(BridgeScreen { id, name, content_base: screen.content_base.trim_end_matches('/').to_string() })
            })
            .collect())
    }

    /// One TV's status.
    pub async fn status(&self, id: &str) -> Res<BridgeStatus> {
        let body = self.call(self.http.get(format!("{}/api/status/{id}", self.base))).await?;
        Ok(serde_json::from_value(body)?)
    }

    /// Point a TV at `url`; returns the command id.
    pub async fn show(&self, id: &str, url: &str) -> Res<String> {
        let body = self.call(self.http.post(format!("{}/api/s/{id}", self.base)).json(&json!({ "url": url }))).await?;
        let cmd = body.get("cmd").and_then(Value::as_str).filter(|c| !c.is_empty());
        cmd.map(str::to_string).ok_or_else(|| Error::new("the TV bridge sent an unreadable answer"))
    }

    /// Turn a TV on and open the receiver. Waits until the bridge is done.
    pub async fn wake(&self, id: &str) -> Res<()> {
        let request = self.http.post(format!("{}/api/wake/{id}", self.base)).timeout(Duration::from_secs(120));
        self.call(request).await.map(|_| ())
    }

    /// Turn a TV off. Waits until the bridge has seen it stay off.
    pub async fn off(&self, id: &str) -> Res<()> {
        let request = self.http.post(format!("{}/api/off/{id}", self.base)).timeout(Duration::from_secs(90));
        self.call(request).await.map(|_| ())
    }
}
