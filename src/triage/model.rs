//! Triage types. Field names and casing are the wire format buzz-ui sends.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A thread's derived status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TriageStatus {
    /// Needs the owner.
    NeedsYou,
    /// Someone else is working on it.
    InFlight,
    /// Hidden until it wakes.
    Snoozed,
    /// Bookmarked as done.
    Settled,
}

impl TriageStatus {
    /// Sort rank: lower is more urgent.
    pub fn urgency(self) -> u8 {
        match self {
            Self::NeedsYou => 0,
            Self::InFlight => 1,
            Self::Snoozed => 2,
            Self::Settled => 3,
        }
    }
}

/// Per-channel priority override.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ChannelPriority {
    /// Sorted first.
    High,
    /// Default.
    Normal,
    /// Sorted last.
    Low,
}

impl ChannelPriority {
    /// Sort rank: lower sorts first.
    pub fn rank(self) -> u8 {
        match self {
            Self::High => 0,
            Self::Normal => 1,
            Self::Low => 2,
        }
    }
}

/// Snooze presets accepted by the API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SnoozePreset {
    /// One hour from now.
    #[serde(rename = "1h")]
    OneHour,
    /// 9am tomorrow (Melbourne).
    #[serde(rename = "tomorrow")]
    Tomorrow,
    /// 9am next Monday (Melbourne).
    #[serde(rename = "monday")]
    Monday,
    /// No expiry.
    #[serde(rename = "pool")]
    Pool,
}

/// What an agent's report asks of the owner (from its closing `Status:` line).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ReportKind {
    /// Finished.
    Done,
    /// Asks a question.
    Question,
    /// Asks for review.
    Review,
}

/// The kinds of report that remain open asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AskKind {
    /// A question.
    Question,
    /// A review request.
    Review,
}

impl From<AskKind> for ReportKind {
    fn from(value: AskKind) -> Self {
        match value {
            AskKind::Question => Self::Question,
            AskKind::Review => Self::Review,
        }
    }
}

/// Latest question/review mention after the owner's last post.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OpenAsk {
    /// Event id.
    pub id: String,
    /// Event time (ISO).
    pub at: String,
    /// Question or review.
    pub kind: AskKind,
}

/// Relay facts for one thread root (the root plus all replies, kind 9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadFacts {
    /// Root event id.
    pub root_id: String,
    /// Channel id.
    pub channel_id: String,
    /// Channel name (DMs are labelled by their peers).
    pub channel_name: String,
    /// Channel type.
    pub channel_type: String,
    /// Root event time.
    pub root_at: String,
    /// Root preview.
    pub root_snippet: String,
    /// Root author.
    pub root_pubkey: String,
    /// Latest event id.
    pub last_id: String,
    /// Latest event time.
    pub last_at: String,
    /// Latest author.
    pub last_pubkey: String,
    /// Latest preview.
    pub last_snippet: String,
    /// Latest post by the owner anywhere in the thread.
    pub owner_last_at: Option<String>,
    /// Latest event by someone else that p-tags the owner.
    pub mention_last_id: Option<String>,
    /// Time of that event.
    pub mention_last_at: Option<String>,
    /// `Status:` line of the latest mention.
    pub report_kind: Option<ReportKind>,
    /// Latest open question/review after the owner's last post.
    pub open_ask: Option<OpenAsk>,
    /// Pubkeys the owner p-tagged in the latest post here.
    pub assignees: Vec<String>,
    /// Latest `Status: done` by one of those assignees after that post.
    pub assignee_done_at: Option<String>,
    /// Kind-9 events in the thread.
    pub count: i64,
    /// Root event was posted by a Buzz workflow (`buzz:workflow = true`).
    #[serde(default)]
    pub workflow_root: bool,
}

/// "Settled up to event X".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettleMark {
    /// Event id the bookmark covers.
    pub up_to: String,
    /// Its time.
    pub up_to_at: String,
    /// When the owner settled.
    pub at: String,
}

/// A snooze; `until` is an ISO instant or `"pool"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnoozeMark {
    /// Expiry or `"pool"`.
    pub until: String,
    /// When it was set.
    pub at: String,
}

/// An explicit follow-up date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowUpMark {
    /// Due time.
    pub due: String,
    /// When it was set.
    pub at: String,
}

/// A captured idea that comes back on `resurfaceAt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeedMark {
    /// The idea.
    pub text: String,
    /// When it resurfaces.
    pub resurface_at: String,
    /// When it was captured.
    pub at: String,
}

/// A suggestion verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ProposalVerdict {
    /// Suggest settling.
    Settle,
    /// Suggest keeping open.
    Keep,
    /// Cannot tell.
    Uncertain,
}

/// A beekeeper suggestion for one thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProposalMark {
    /// New for every suggestion.
    pub id: String,
    /// Verdict.
    pub verdict: ProposalVerdict,
    /// Why.
    pub reason: String,
    /// Quotes or links backing the reason.
    pub evidence: Vec<String>,
    /// An open question, if any.
    pub open_question: Option<String>,
    /// Latest event the suggestion covers.
    pub up_to: String,
    /// Its time.
    pub up_to_at: String,
    /// The whole thread could not be read.
    pub truncated: bool,
    /// Who suggested it.
    pub by: String,
    /// When.
    pub at: String,
}

/// All persisted triage marks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TriageMarks {
    /// Settle bookmarks by root id.
    pub settled: BTreeMap<String, SettleMark>,
    /// Snoozes by root id.
    pub snoozed: BTreeMap<String, SnoozeMark>,
    /// Priority overrides by channel id.
    pub priority: BTreeMap<String, ChannelPriority>,
    /// Follow-ups by root id.
    pub follow_ups: BTreeMap<String, FollowUpMark>,
    /// Seeds by id.
    pub seeds: BTreeMap<String, SeedMark>,
    /// Suggestions by root id.
    pub proposals: BTreeMap<String, ProposalMark>,
    /// Recent settles and snoozes that can still be undone, by root id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub undo: BTreeMap<String, UndoMark>,
}

/// One thread's marks, as an undo snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RootMarks {
    /// Settle bookmark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled: Option<SettleMark>,
    /// Snooze.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snoozed: Option<SnoozeMark>,
    /// Follow-up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_up: Option<FollowUpMark>,
    /// Suggestion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<ProposalMark>,
}

/// How to reverse the latest settle or snooze of one thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoMark {
    /// The thread's marks before the change.
    pub before: RootMarks,
    /// Right after it; undo is refused once anything else changed them.
    pub after: RootMarks,
    /// Undo is refused after this instant.
    pub expires: String,
}

impl TriageMarks {
    /// The marks that settle, snooze and undo touch for one thread.
    pub fn root(&self, id: &str) -> RootMarks {
        RootMarks {
            settled: self.settled.get(id).cloned(),
            snoozed: self.snoozed.get(id).cloned(),
            follow_up: self.follow_ups.get(id).cloned(),
            proposal: self.proposals.get(id).cloned(),
        }
    }

    /// Replace one thread's marks with a snapshot.
    pub fn set_root(&mut self, id: &str, marks: RootMarks) {
        fn put<T>(map: &mut BTreeMap<String, T>, id: &str, value: Option<T>) {
            match value {
                Some(value) => {
                    map.insert(id.to_string(), value);
                }
                None => {
                    map.remove(id);
                }
            }
        }
        put(&mut self.settled, id, marks.settled);
        put(&mut self.snoozed, id, marks.snoozed);
        put(&mut self.follow_ups, id, marks.follow_up);
        put(&mut self.proposals, id, marks.proposal);
    }
}

/// The persisted store (`triage.json`): marks plus a revision counter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TriageStore {
    /// Bumped on every change.
    pub revision: i64,
    /// The marks (flattened to the top level, as buzz-ui writes them).
    #[serde(flatten)]
    pub marks: TriageMarks,
}

/// Status plus the "warm" flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadStatus {
    /// Derived status.
    pub status: TriageStatus,
    /// Settled, but with newer activity that did not need the owner.
    pub warm: bool,
}

/// The follow-up clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Waiting {
    /// The owner's last post.
    pub since: String,
    /// When the clock fires.
    pub due: String,
    /// Past due.
    pub overdue: bool,
    /// `heuristic` or `follow_up`.
    pub source: WaitingSource,
}

/// Where a waiting clock came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WaitingSource {
    /// An estimate.
    Heuristic,
    /// A date the owner set.
    FollowUp,
}

/// A suggestion as sent to clients: the mark plus `stale`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ThreadProposal {
    /// The mark's fields.
    #[serde(flatten)]
    pub mark: ProposalMark,
    /// The thread moved past the version the suggestion covers.
    pub stale: bool,
    /// An agent's question or review is still waiting on the owner, so the
    /// suggestion must not be offered or accepted.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
}

/// One thread in the payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TriageThread {
    /// Root event id.
    pub root_id: String,
    /// Channel id.
    pub channel_id: String,
    /// Channel name.
    pub channel_name: String,
    /// Channel type.
    pub channel_type: String,
    /// Root time.
    pub root_at: String,
    /// Root preview.
    pub root_snippet: String,
    /// Short title written by the local model; absent until it exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Root author.
    pub root_pubkey: String,
    /// Latest event id.
    pub last_id: String,
    /// Latest event time.
    pub last_at: String,
    /// Latest author.
    pub last_pubkey: String,
    /// Latest preview.
    pub last_snippet: String,
    /// Owner's latest post.
    pub owner_last_at: Option<String>,
    /// Latest mention id.
    pub mention_last_id: Option<String>,
    /// Latest mention time.
    pub mention_last_at: Option<String>,
    /// Effective report kind.
    pub report_kind: Option<ReportKind>,
    /// Open question/review.
    pub open_ask: Option<OpenAsk>,
    /// Assignee pubkeys.
    pub assignees: Vec<String>,
    /// Assignee done time.
    pub assignee_done_at: Option<String>,
    /// Kind-9 events.
    pub count: i64,
    /// Derived status.
    pub status: TriageStatus,
    /// Settled with newer non-mention activity.
    pub warm: bool,
    /// Label for the latest author.
    pub last_label: String,
    /// Label for the root author.
    pub root_label: String,
    /// Labels for the assignees.
    pub assignee_labels: Vec<String>,
    /// Channel priority.
    pub priority: ChannelPriority,
    /// When settled.
    pub settled_at: Option<String>,
    /// Active snooze expiry.
    pub snooze_until: Option<String>,
    /// Compatibility for older native clients; always false.
    pub pinned: bool,
    /// Follow-up due time.
    pub follow_up: Option<String>,
    /// The follow-up clock.
    pub waiting: Option<Waiting>,
    /// The beekeeper's suggestion.
    pub proposal: Option<ThreadProposal>,
}

/// Thread counts per status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default, JsonSchema)]
pub struct StatusCounts {
    /// Needs the owner.
    pub needs_you: i64,
    /// In flight.
    pub in_flight: i64,
    /// Snoozed.
    pub snoozed: i64,
    /// Settled.
    pub settled: i64,
}

impl StatusCounts {
    /// Bump the counter for `status`.
    pub fn add(&mut self, status: TriageStatus) {
        match status {
            TriageStatus::NeedsYou => self.needs_you += 1,
            TriageStatus::InFlight => self.in_flight += 1,
            TriageStatus::Snoozed => self.snoozed += 1,
            TriageStatus::Settled => self.settled += 1,
        }
    }
}

/// One channel (project) in the payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TriageChannel {
    /// Channel id.
    pub channel_id: String,
    /// Channel name.
    pub channel_name: String,
    /// Channel type.
    pub channel_type: String,
    /// Most urgent thread status (`settled` when empty).
    pub status: TriageStatus,
    /// Priority.
    pub priority: ChannelPriority,
    /// Thread counts per status.
    pub counts: StatusCounts,
    /// Latest thread activity, or the channel's creation time when empty.
    pub last_at: String,
}

/// A channel with no threads (`created_at` is the relay's own text form).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmptyChannel {
    /// Channel id.
    pub channel_id: String,
    /// Channel name.
    pub channel_name: String,
    /// Channel type.
    pub channel_type: String,
    /// Creation time.
    pub created_at: String,
}

/// A seed in the payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TriageSeed {
    /// The idea.
    pub text: String,
    /// Resurface time.
    pub resurface_at: String,
    /// Capture time.
    pub at: String,
    /// Seed id.
    pub id: String,
    /// Resurface time has passed.
    pub due: bool,
}

/// Needs-you threads split by what they ask, plus the hive's other signals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TriageCounts {
    /// Questions and reviews.
    pub decisions: i64,
    /// Done reports.
    pub done: i64,
    /// No status line.
    pub unclassified: i64,
    /// Compatibility for older native clients; always zero.
    pub pinned: i64,
    /// Overdue in-flight threads.
    pub waiting: i64,
    /// Seeds past their resurface time.
    pub seeds_due: i64,
    /// Current settle suggestions on threads still needing the owner.
    pub suggested_settles: i64,
}

/// The full `/api/triage` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TriagePayload {
    /// Store revision.
    pub revision: i64,
    /// Generation time (ISO, milliseconds).
    pub generated_at: String,
    /// Threads needing the owner.
    pub needs_you: i64,
    /// Breakdown.
    pub counts: TriageCounts,
    /// Threads.
    pub threads: Vec<TriageThread>,
    /// Channels.
    pub channels: Vec<TriageChannel>,
    /// Seeds.
    pub seeds: Vec<TriageSeed>,
}
