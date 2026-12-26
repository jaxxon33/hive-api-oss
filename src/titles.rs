//! Short thread titles written by the local OpenAI-compatible model (gx10).
//!
//! `GET /api/triage` attaches the saved title to each thread and queues the
//! threads that have none. A title is written once and then kept. One
//! background worker titles them one at a time, newest activity first, and
//! saves `titles.json` in the state directory. Requests never wait for the
//! model; until a title exists the apps show the root snippet as before.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::db::load::{load_thread_events, ThreadEvent};
use crate::error::{Error, Res};
use crate::jstime::{iso_ms, now_ms, parse_ms};
use crate::state::AppState;
use crate::state_file::{read_json, write_json_atomic};
use crate::triage::model::{TriagePayload, TriageStatus};

/// Longest title kept, in code points.
pub const TITLE_MAX_CHARS: usize = 60;
/// Maximum saved titles kept in `titles.json` before pruning oldest entries.
pub const MAX_SAVED_TITLES: usize = 5_000;
/// Maximum pending threads queued at once.
const MAX_PENDING_TITLES: usize = 1_000;
/// Settled threads are titled only when active this recently.
const SETTLED_WINDOW_MS: i64 = 2 * 24 * 60 * 60 * 1000;
/// After a failed attempt, wait this long before trying the thread again.
const RETRY_MS: i64 = 10 * 60 * 1000;
/// Model request limit.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Pause between model requests, so agents sharing gx10 keep priority.
const PAUSE: Duration = Duration::from_millis(250);
/// Text sent to the model, in code points.
const PROMPT_CHARS: usize = 6_000;
/// Per message, in code points.
const MESSAGE_CHARS: usize = 700;

const SYSTEM_PROMPT: &str = "You name chat threads. Write a 3 to 6 word title that says what the thread is about. \
Use plain words and sentence case. Reply with the title only: no quotes, no emoji, no full stop.";

/// One saved title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TitleEntry {
    /// The title.
    pub title: String,
    /// Kind-9 events in the thread when it was written.
    pub count: i64,
    /// When it was written (ISO).
    pub at: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TitleFile {
    #[serde(default)]
    titles: BTreeMap<String, TitleEntry>,
}

/// A thread waiting for a title.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pending {
    count: i64,
    last_at_ms: i64,
    channel_name: String,
}

#[derive(Debug, Default)]
struct Inner {
    titles: BTreeMap<String, TitleEntry>,
    pending: BTreeMap<String, Pending>,
    retry_after: BTreeMap<String, i64>,
    in_flight: Option<String>,
}

/// Saved titles plus the queue. Shared through [`AppState`].
#[derive(Debug, Default)]
pub struct TitleService {
    inner: Mutex<Inner>,
    wake: Notify,
}

/// A thread needs a title only when it has none. Once written, a title is
/// kept however the thread grows, so it does not change under the reader.
pub fn needs_title(saved: Option<&TitleEntry>) -> bool {
    saved.is_none()
}

impl TitleService {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Put saved titles on `payload` threads and queue the ones that need one.
    pub fn apply(&self, payload: &mut TriagePayload, now: i64) {
        let mut inner = self.lock();
        inner.retry_after.retain(|_, &mut at| at > now);
        let mut queued = false;
        for thread in &mut payload.threads {
            let saved = inner.titles.get(&thread.root_id);
            thread.title = saved.map(|entry| entry.title.clone());
            let last_at_ms = parse_ms(&thread.last_at).unwrap_or_default();
            if thread.status == TriageStatus::Settled && now - last_at_ms > SETTLED_WINDOW_MS {
                continue;
            }
            if !needs_title(saved) {
                continue;
            }
            if inner.retry_after.get(&thread.root_id).is_some_and(|&at| at > now)
                || inner.in_flight.as_deref() == Some(thread.root_id.as_str())
            {
                continue;
            }
            let pending = Pending { count: thread.count, last_at_ms, channel_name: thread.channel_name.clone() };
            if inner.pending.get(&thread.root_id) != Some(&pending) {
                if inner.pending.len() >= MAX_PENDING_TITLES && !inner.pending.contains_key(&thread.root_id) {
                    if let Some(oldest_key) = inner
                        .pending
                        .iter()
                        .min_by(|a, b| a.1.last_at_ms.cmp(&b.1.last_at_ms).then(a.0.cmp(b.0)))
                        .map(|(k, _)| k.clone())
                    {
                        if inner.pending[&oldest_key].last_at_ms < pending.last_at_ms {
                            inner.pending.remove(&oldest_key);
                        } else {
                            continue;
                        }
                    }
                }
                inner.pending.insert(thread.root_id.clone(), pending);
                queued = true;
            }
        }
        drop(inner);
        if queued {
            self.wake.notify_one();
        }
    }

    fn next(&self) -> Option<(String, Pending)> {
        let mut inner = self.lock();
        let root = inner
            .pending
            .iter()
            .max_by(|a, b| a.1.last_at_ms.cmp(&b.1.last_at_ms).then(b.0.cmp(a.0)))
            .map(|(root, _)| root.clone())?;
        inner.in_flight = Some(root.clone());
        inner.pending.remove_entry(&root)
    }

    fn save(&self, root: &str, entry: TitleEntry) {
        let mut inner = self.lock();
        inner.retry_after.remove(root);
        inner.in_flight = None;
        inner.titles.insert(root.to_string(), entry);
        prune_titles_map(&mut inner.titles, MAX_SAVED_TITLES);
    }

    fn failed(&self, root: &str, now: i64) {
        let mut inner = self.lock();
        inner.in_flight = None;
        inner.retry_after.insert(root.to_string(), now + RETRY_MS);
    }

    fn snapshot(&self) -> TitleFile {
        TitleFile { titles: self.lock().titles.clone() }
    }

    fn load(&self, mut file: TitleFile) {
        prune_titles_map(&mut file.titles, MAX_SAVED_TITLES);
        self.lock().titles = file.titles;
    }

    /// Start the worker. Does nothing when no model address is configured.
    pub fn spawn(state: AppState) {
        let Some(llm) = TitleModel::from_state(&state) else {
            tracing::info!("thread titles off: no model address configured");
            return;
        };
        tokio::spawn(async move { run(state, llm).await });
    }
}

/// `titles.json` beside `triage.json`.
pub fn titles_path(state: &AppState) -> PathBuf {
    state.config.state_dir().join("titles.json")
}

/// Read `titles.json`. A missing file is an empty map. A file that is not the
/// saved shape is an error. This does not call the model.
pub async fn read_saved_titles(path: &std::path::Path) -> Res<BTreeMap<String, TitleEntry>> {
    match read_json(path).await? {
        Some(raw) => Ok(serde_json::from_value::<TitleFile>(raw)?.titles),
        None => Ok(BTreeMap::new()),
    }
}

async fn run(state: AppState, llm: TitleModel) {
    let path = titles_path(&state);
    match read_json(&path).await {
        Ok(Some(raw)) => match serde_json::from_value::<TitleFile>(raw) {
            Ok(file) => state.titles.load(file),
            Err(error) => tracing::warn!(%error, "titles.json unreadable; starting empty"),
        },
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "titles.json unreadable; starting empty"),
    }
    let mut unsaved = 0;
    loop {
        let Some((root, pending)) = state.titles.next() else {
            if unsaved > 0 {
                persist(&state, &path).await;
                unsaved = 0;
            }
            state.titles.wake.notified().await;
            continue;
        };
        match title_thread(&state, &llm, &root, &pending).await {
            Ok(title) => {
                tracing::debug!(%root, %title, "thread titled");
                let entry = TitleEntry { title, count: pending.count, at: iso_ms(now_ms()) };
                state.titles.save(&root, entry);
                unsaved += 1;
                if unsaved >= 20 {
                    persist(&state, &path).await;
                    unsaved = 0;
                }
            }
            Err(error) => {
                tracing::warn!(%root, %error, "could not title thread");
                state.titles.failed(&root, now_ms());
            }
        }
        tokio::time::sleep(PAUSE).await;
    }
}

async fn persist(state: &AppState, path: &std::path::Path) {
    if let Err(error) = write_json_atomic(path, &state.titles.snapshot()).await {
        tracing::warn!(%error, "could not save titles.json");
    }
}

async fn title_thread(state: &AppState, llm: &TitleModel, root: &str, pending: &Pending) -> Res<String> {
    let thread = load_thread_events(state.relay.as_ref(), &state.config, root, None).await?;
    let prompt = thread_prompt(&pending.channel_name, &thread.events);
    if prompt.is_empty() {
        return Err(Error::new("thread has no text"));
    }
    let raw = llm.complete(&prompt).await?;
    clean_title(&raw).ok_or_else(|| Error::new(format!("unusable title: {raw:?}")))
}

/// The model's input: the channel name, then the first four and last four
/// messages (author and text), each clipped, within [`PROMPT_CHARS`].
pub fn thread_prompt(channel_name: &str, events: &[ThreadEvent]) -> String {
    let picked: Vec<&ThreadEvent> = if events.len() <= 8 {
        events.iter().collect()
    } else {
        events[..4].iter().chain(events[events.len() - 4..].iter()).collect()
    };
    let mut body = String::new();
    for event in picked {
        let text = event.content.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            continue;
        }
        let text: String = text.chars().take(MESSAGE_CHARS).collect();
        body.push_str(&format!("{}: {}\n\n", event.label, text));
    }
    if body.is_empty() {
        return body;
    }
    let body: String = body.chars().take(PROMPT_CHARS).collect();
    format!("Channel: {channel_name}\n\n{}", body.trim_end())
}

/// First non-empty line, without reasoning blocks, labels, quotes, markdown
/// or a trailing full stop; clipped at a word boundary to
/// [`TITLE_MAX_CHARS`]. `None` when nothing usable is left.
pub fn clean_title(raw: &str) -> Option<String> {
    let mut text = raw.to_string();
    while let (Some(start), Some(end)) = (text.find("<think>"), text.find("</think>")) {
        if end < start {
            break;
        }
        text.replace_range(start..end + "</think>".len(), "");
    }
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let line = line.strip_prefix("Title:").or_else(|| line.strip_prefix("title:")).unwrap_or(line);
    let trimmed = line.trim_matches(|c: char| c.is_whitespace() || "\"'`*#_“”‘’".contains(c));
    let trimmed = trimmed.trim_end_matches(['.', '!', ',', ';', ':']).trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= TITLE_MAX_CHARS {
        return Some(trimmed.to_string());
    }
    let mut out = String::new();
    for word in trimmed.split_whitespace() {
        let next = if out.is_empty() { word.to_string() } else { format!("{out} {word}") };
        if next.chars().count() > TITLE_MAX_CHARS {
            break;
        }
        out = next;
    }
    if out.is_empty() {
        out = trimmed.chars().take(TITLE_MAX_CHARS).collect();
    }
    Some(out)
}

/// The OpenAI-compatible chat endpoint.
struct TitleModel {
    base_url: String,
    model: Option<String>,
    client: reqwest::Client,
}

impl TitleModel {
    fn from_state(state: &AppState) -> Option<Self> {
        if !state.config.titles_enabled {
            return None;
        }
        let base_url = state.config.openai_compat_base_url.trim_end_matches('/').to_string();
        if base_url.is_empty() {
            return None;
        }
        let client = reqwest::Client::builder().timeout(REQUEST_TIMEOUT).build().ok()?;
        let model = Some(state.config.title_model.clone()).filter(|m| !m.is_empty());
        Some(Self { base_url, model, client })
    }

    /// The configured model, else the first one the server lists.
    async fn model(&self) -> Res<String> {
        if let Some(model) = &self.model {
            return Ok(model.clone());
        }
        let raw: Value = self
            .client
            .get(format!("{}/models", self.base_url))
            .send()
            .await
            .map_err(|e| Error::new(e.to_string()))?
            .error_for_status()
            .map_err(|e| Error::new(e.to_string()))?
            .json()
            .await
            .map_err(|e| Error::new(e.to_string()))?;
        raw.pointer("/data/0/id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| Error::new("the model server lists no models"))
    }

    async fn complete(&self, prompt: &str) -> Res<String> {
        let body = json!({
            "model": self.model().await?,
            "max_tokens": 32,
            "temperature": 0.2,
            "chat_template_kwargs": { "enable_thinking": false },
            "messages": [
                { "role": "system", "content": SYSTEM_PROMPT },
                { "role": "user", "content": prompt },
            ],
        });
        let raw: Value = self
            .client
            .post(format!("{}/chat/completions", self.base_url))
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::new(e.to_string()))?
            .error_for_status()
            .map_err(|e| Error::new(e.to_string()))?
            .json()
            .await
            .map_err(|e| Error::new(e.to_string()))?;
        raw.pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| Error::new("the model returned no text"))
    }
}

fn prune_titles_map(titles: &mut BTreeMap<String, TitleEntry>, max_entries: usize) {
    if titles.len() <= max_entries {
        return;
    }
    let overflow = titles.len() - max_entries;
    let mut ordered: Vec<(i64, String)> =
        titles.iter().map(|(root, entry)| (parse_ms(&entry.at).unwrap_or(i64::MIN), root.clone())).collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    for (_, root) in ordered.into_iter().take(overflow) {
        titles.remove(&root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(label: &str, content: &str) -> ThreadEvent {
        ThreadEvent {
            id: "a".repeat(64),
            pubkey: "b".repeat(64),
            reply_to: None,
            label: label.into(),
            created_at: "2026-10-11T00:00:00.000Z".into(),
            content: content.into(),
            mentions_owner: false,
            clipped: false,
            images: Vec::new(),
            choices: None,
        }
    }

    #[test]
    fn titles_are_cleaned() {
        assert_eq!(
            clean_title("Summarised Hexagon Thread Titles").as_deref(),
            Some("Summarised Hexagon Thread Titles")
        );
        assert_eq!(clean_title("\"Fix the relay backup.\"\n").as_deref(), Some("Fix the relay backup"));
        assert_eq!(
            clean_title("<think>hmm</think>\n\nTitle: **Van solar wiring**").as_deref(),
            Some("Van solar wiring")
        );
        assert_eq!(clean_title("  \n \"\" "), None);
        let long = "word ".repeat(30);
        let cut = clean_title(&long).expect("title");
        assert!(cut.chars().count() <= TITLE_MAX_CHARS);
        assert!(!cut.ends_with(' '));
    }

    #[test]
    fn title_is_written_once_and_kept() {
        let entry = TitleEntry { title: "t".into(), count: 2, at: String::new() };
        assert!(needs_title(None));
        assert!(!needs_title(Some(&entry)));
    }

    #[test]
    fn prompt_keeps_first_and_last_four() {
        let events: Vec<ThreadEvent> = (0..12).map(|i| event("Owner", &format!("message {i}"))).collect();
        let prompt = thread_prompt("hive", &events);
        assert!(prompt.starts_with("Channel: hive\n\nOwner: message 0"));
        assert!(prompt.contains("message 3") && !prompt.contains("message 4\n"));
        assert!(prompt.contains("message 8") && prompt.ends_with("Owner: message 11"));
        assert!(thread_prompt("hive", &[event("Owner", "  \n ")]).is_empty());
    }

    #[test]
    fn newest_pending_goes_first() {
        let service = TitleService::default();
        for (root, at) in [("r1", 5), ("r2", 9), ("r3", 7)] {
            service
                .lock()
                .pending
                .insert(root.into(), Pending { count: 1, last_at_ms: at, channel_name: String::new() });
        }
        let order: Vec<String> = std::iter::from_fn(|| service.next().map(|(root, _)| root)).collect();
        assert_eq!(order, ["r2", "r3", "r1"]);
    }

    #[test]
    fn prune_titles_map_evicts_oldest_entries_above_cap() {
        let mut map = BTreeMap::new();
        map.insert("a".into(), TitleEntry { title: "Oldest".into(), count: 1, at: iso_ms(1_000) });
        map.insert("b".into(), TitleEntry { title: "Middle".into(), count: 1, at: iso_ms(2_000) });
        map.insert("c".into(), TitleEntry { title: "Newest".into(), count: 1, at: iso_ms(3_000) });
        prune_titles_map(&mut map, 2);
        assert_eq!(map.len(), 2);
        assert!(!map.contains_key("a"));
        assert!(map.contains_key("b"));
        assert!(map.contains_key("c"));
    }
}
