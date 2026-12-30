//! Server-side thread card parsing: progress cards, `Choices:`, `Approve:`, and
//! routine proposals. Agents keep posting plain text; hive-api parses the card
//! protocol once so the Apple and Linux/Android apps only draw the result
//! (while keeping signing and safety re-checks on device).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

use chrono_tz::Tz;
use regex::Regex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::db::load::ThreadEvent;
use crate::hex_id::is_hex64;

const MAX_QUESTIONS: usize = 10;
const MAX_OPTIONS: usize = 12;
const MAX_ROUTINE_NAME: usize = 100;
const MAX_ROUTINE_TASK: usize = 500;
const ROUTINE_MARKER: &str = "hive-routine v1";
const DAY_NAMES: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

/// State of an agent progress card in a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ProgressState {
    /// Agent has replied since the owner's mention, with no closing `Status:` yet.
    InProgress,
    /// Agent closed with `Status: question`.
    Question,
    /// Agent closed with `Status: review`.
    Review,
    /// Agent closed with `Status: done`.
    Done,
}

/// One multiple-choice question parsed from a `Choices:` line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ChoiceQuestion {
    /// Nearest non-empty non-`Choices:` line above, cleaned of Markdown markers.
    pub prompt: Option<String>,
    /// Deduplicated options in order (2..=12).
    pub options: Vec<String>,
    /// True for `Choices (all that apply):`.
    pub multiple: bool,
}

/// Parsed `Choices:` questions attached to a thread message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ParsedChoices {
    /// Questions in order (1..=10).
    pub questions: Vec<ChoiceQuestion>,
    /// True when the owner already replied to this event with an option or numbered answer.
    pub answered: bool,
}

/// Owner's recorded approval decision for a review card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalDecision {
    /// Owner replied `Approved: <action>`.
    Approved,
    /// Owner replied `Denied: <action>`.
    Denied,
}

/// Schedule cadence for a Hive routine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum RepeatKind {
    /// Every day at `hour:minute` in `time_zone`.
    Daily,
    /// Chosen weekdays at `hour:minute` in `time_zone`.
    Days,
    /// Every `every_hours` hours.
    Hours,
}

/// Parsed schedule from an `Every: hive-routine v1 ...` line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RoutineSchedule {
    /// Cadence kind.
    pub repeat: RepeatKind,
    /// Local hour (0..24).
    pub hour: u8,
    /// Local minute (0..60).
    pub minute: u8,
    /// Selected weekdays (0 = Sunday .. 6 = Saturday), sorted and unique.
    pub days: Vec<u8>,
    /// Interval in hours (1..=24) when `repeat == Hours`.
    pub every_hours: u8,
    /// IANA time zone name (e.g. `Australia/Melbourne`, `UTC`).
    pub time_zone: String,
}

/// Parsed routine creation proposal inside an approval card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ParsedRoutineProposal {
    /// Routine display name (<= 100 chars).
    pub name: String,
    /// Parsed local schedule.
    pub schedule: RoutineSchedule,
    /// Lowercase 64-hex agent pubkey from `agent=<hex>`.
    pub agent_pubkey: String,
    /// Single-line task prompt.
    pub task: String,
    /// Deterministic UUIDv8 derived from the request event id.
    pub routine_id: Option<String>,
    /// Validation error explaining why Hive refuses to create this routine, or `None` when allowed.
    pub problem: Option<String>,
    /// True when an owner `Approved:` reply to this request carries the ` — routine <id>` receipt.
    pub created: bool,
}

/// Parsed `Approve:` action and state on a progress card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ParsedApproval {
    /// Action text from the last `Approve:` line.
    pub action: String,
    /// Owner's recorded decision replying to this exact request, if any.
    pub decision: Option<ApprovalDecision>,
    /// True when the same agent has a newer approval request card in this thread.
    pub superseded: bool,
    /// Routine proposal when the reply also carries matching `Routine:`/`Every:`/`Task:` lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routine: Option<ParsedRoutineProposal>,
}

/// Grouped replies for one agent task in a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ParsedProgressCard {
    /// Agent display label.
    pub agent: String,
    /// Event ids from `events`, oldest first; never empty.
    pub reply_ids: Vec<String>,
    /// Derived card state from the closing `Status:` line (or `inProgress`).
    pub state: ProgressState,
    /// Parsed `Approve:` metadata when the latest reply has an `Approve:` line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ParsedApproval>,
}

/// One visual item in a thread: either a standalone message or a grouped progress card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ThreadItem {
    /// A message shown directly in the thread.
    Message {
        /// Event id from `events`.
        #[serde(rename = "eventId")]
        event_id: String,
    },
    /// A grouped agent progress card placed at its latest reply's position.
    Card {
        /// Card payload.
        card: Box<ParsedProgressCard>,
    },
}

fn choices_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^[*_]*choices[*_]*(?:\s*\((all that apply)\))?\s*[*_]*:[*_]*\s*(.+)$")
            .expect("valid choices regex")
    })
}

fn prompt_heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^#{1,6}\s+").expect("valid heading regex"))
}

fn prompt_list_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:[-*+]|\d{1,2}[.)])\s+").expect("valid list regex"))
}

fn numbered_answer_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^1\. .+ → ").expect("valid numbered answer regex"))
}

fn routine_field_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\**\s*(routine|every|task)\s*:\s*\**\s*(.*)$").expect("valid routine regex"))
}

fn is_owner(event: &ThreadEvent, owner_pubkey: &str) -> bool {
    !owner_pubkey.is_empty() && !event.pubkey.is_empty() && event.pubkey.eq_ignore_ascii_case(owner_pubkey)
}

/// The state from a reply's last non-empty line, e.g. `Status: done`.
pub fn progress_status(content: &str) -> Option<ProgressState> {
    let last = content.split(['\n', '\r']).map(str::trim).rfind(|line| !line.is_empty())?;
    let plain: String = last.chars().filter(|&c| c != '*' && c != '_').collect();
    let lower = plain.to_lowercase();
    let rest = lower.strip_prefix("status:")?.trim_start();
    let word: String = rest.chars().take_while(|c| c.is_alphabetic()).collect();
    match word.as_str() {
        "done" => Some(ProgressState::Done),
        "question" => Some(ProgressState::Question),
        "review" => Some(ProgressState::Review),
        _ => None,
    }
}

/// True when `content` mentions `@name` on whole-name boundaries (case-insensitive).
pub fn mentions(content: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let Ok(re) = Regex::new(&format!("(?i)@{}", regex::escape(name))) else {
        return false;
    };
    let matched = re.find_iter(content).any(|m| {
        let before_ok = content[..m.start()].chars().next_back().is_none_or(|c| !c.is_alphanumeric() && c != '_');
        let after_ok = content[m.end()..].chars().next().is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '-');
        before_ok && after_ok
    });
    matched
}

/// The action from the last `Approve:` line of a reply, or `None` when it has none.
pub fn approval_action(content: &str) -> Option<String> {
    for raw in content.split(['\n', '\r']).rev() {
        let plain: String = raw.trim().chars().filter(|&c| c != '*' && c != '_').collect();
        if plain.is_empty() {
            continue;
        }
        if plain.len() >= 8 && plain.is_char_boundary(8) && plain[..8].eq_ignore_ascii_case("approve:") {
            let body = plain[8..].trim();
            if !body.is_empty() {
                return Some(body.to_string());
            }
        }
    }
    None
}

fn norm_text(text: &str) -> String {
    let stripped: String = text.chars().filter(|&c| c != '*' && c != '_').collect();
    stripped.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn decision_in(content: &str, action: &str) -> Option<ApprovalDecision> {
    let mut body = norm_text(content);
    if body.starts_with('@') {
        let pos = [body.find(" approved:"), body.find(" denied:")].into_iter().flatten().min();
        if let Some(pos) = pos.filter(|&p| p > 1) {
            body = body[pos + 1..].to_string();
        }
    }
    let target = norm_text(action);
    for (prefix, decision) in [("approved:", ApprovalDecision::Approved), ("denied:", ApprovalDecision::Denied)] {
        let Some(rest) = body.strip_prefix(prefix) else { continue };
        let rest = rest.trim();
        if rest == target || rest.starts_with(&format!("{target} — ")) {
            return Some(decision);
        }
    }
    None
}

/// Owner's recorded approval decision for `request_idx` in `events`.
pub fn approval_decision(
    events: &[ThreadEvent],
    request_idx: usize,
    action: &str,
    owner_pubkey: &str,
) -> Option<ApprovalDecision> {
    let request = events.get(request_idx)?;
    if owner_pubkey.is_empty() || is_owner(request, owner_pubkey) {
        return None;
    }
    for event in &events[request_idx + 1..] {
        if !is_owner(event, owner_pubkey) || event.reply_to.as_deref() != Some(request.id.as_str()) {
            continue;
        }
        if let Some(decision) = decision_in(&event.content, action) {
            return Some(decision);
        }
    }
    None
}

fn clean_prompt(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let without_heading = prompt_heading_re().replace(trimmed, "");
    let without_list = prompt_list_re().replace(&without_heading, "");
    let cleaned = without_list.replace("**", "").replace("__", "");
    let text = cleaned.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.chars().take(200).collect())
    }
}

/// The choice questions an explicit ask offers, in order; empty when none.
pub fn choice_questions(content: &str) -> Vec<ChoiceQuestion> {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let normalized = normalized.trim_end_matches('\n');
    let lines: Vec<&str> = normalized.split('\n').map(|line| line.trim_end_matches([' ', '\t'])).collect();
    if lines.len() < 2 {
        return Vec::new();
    }
    let Some(&last) = lines.last() else {
        return Vec::new();
    };
    if last != "Status: question" && last != "Status: review" {
        return Vec::new();
    }
    if approval_action(content).is_some() {
        return Vec::new();
    }
    let re = choices_line_re();
    let mut questions = Vec::new();
    for i in 0..(lines.len() - 1) {
        let Some(caps) = re.captures(lines[i].trim()) else { continue };
        let Some(body) = caps.get(2).map(|m| m.as_str()) else { continue };
        let mut options: Vec<String> = Vec::new();
        for raw in body.split(" / ") {
            let option = raw.trim();
            if !option.is_empty() && !options.iter().any(|o| o.to_lowercase() == option.to_lowercase()) {
                options.push(option.to_string());
            }
        }
        if !(2..=MAX_OPTIONS).contains(&options.len()) {
            return Vec::new();
        }
        let mut prompt = None;
        for &above in lines[..i].iter().rev() {
            let trimmed = above.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !re.is_match(trimmed) {
                prompt = clean_prompt(above);
            }
            break;
        }
        questions.push(ChoiceQuestion { prompt, options, multiple: caps.get(1).is_some() });
    }
    if questions.len() <= MAX_QUESTIONS {
        questions
    } else {
        Vec::new()
    }
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix_chars = prefix.chars().count();
    let mut end = 0;
    let mut count = 0;
    for (idx, ch) in text.char_indices() {
        if count == prefix_chars {
            break;
        }
        end = idx + ch.len_utf8();
        count += 1;
    }
    if count < prefix_chars {
        return None;
    }
    let head = &text[..end];
    if head.to_lowercase() == prefix.to_lowercase() {
        Some(&text[end..])
    } else {
        None
    }
}

/// True when the owner already replied to `question` with an option or numbered answer.
pub fn choices_answered(
    question: &ThreadEvent,
    questions: &[ChoiceQuestion],
    events: &[ThreadEvent],
    owner_pubkey: &str,
) -> bool {
    if owner_pubkey.is_empty() || questions.is_empty() {
        return false;
    }
    let mut options: Vec<String> = questions.iter().flat_map(|q| q.options.iter().cloned()).collect();
    options.push("None".to_string());
    let pattern =
        format!("(?i)^(?:{})(?:[\\s.,!?]|$)", options.iter().map(|o| regex::escape(o)).collect::<Vec<_>>().join("|"));
    let Ok(starts_re) = Regex::new(&pattern) else {
        return false;
    };
    let mention = format!("@{}", question.label);
    let numbered_re = numbered_answer_re();
    events.iter().any(|event| {
        if !is_owner(event, owner_pubkey) || event.reply_to.as_deref() != Some(question.id.as_str()) {
            return false;
        }
        let mut content = event.content.trim();
        if let Some(rest) = strip_prefix_ci(content, &mention) {
            content = rest.trim();
        }
        starts_re.is_match(content) || numbered_re.is_match(content)
    })
}

/// Parse a `hive-routine v1 ...` schedule description.
pub fn parse_routine_schedule(description: &str) -> Option<RoutineSchedule> {
    let rest = description.strip_prefix(ROUTINE_MARKER)?.strip_prefix(' ')?;
    let mut fields: HashMap<&str, &str> = HashMap::new();
    for part in rest.split(' ') {
        if let Some((key, value)) = part.split_once('=') {
            if !key.is_empty() {
                fields.insert(key, value);
            }
        }
    }
    let repeat = match *fields.get("repeat")? {
        "daily" => RepeatKind::Daily,
        "days" => RepeatKind::Days,
        "hours" => RepeatKind::Hours,
        _ => return None,
    };
    let mut schedule = RoutineSchedule {
        repeat,
        hour: 7,
        minute: 0,
        days: vec![1, 2, 3, 4, 5],
        every_hours: 6,
        time_zone: "UTC".to_string(),
    };
    if repeat == RepeatKind::Hours {
        let raw = *fields.get("every")?;
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let every: u8 = raw.parse().ok()?;
        if !(1..=24).contains(&every) {
            return None;
        }
        schedule.every_hours = every;
        return Some(schedule);
    }
    let tz_str = *fields.get("tz")?;
    if tz_str.parse::<Tz>().is_err() {
        return None;
    }
    let at = *fields.get("at")?;
    let (h_str, m_str) = at.split_once(':')?;
    if !(1..=2).contains(&h_str.len())
        || m_str.len() != 2
        || !h_str.bytes().all(|b| b.is_ascii_digit())
        || !m_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hour: u8 = h_str.parse().ok()?;
    let minute: u8 = m_str.parse().ok()?;
    if hour >= 24 || minute >= 60 {
        return None;
    }
    schedule.time_zone = tz_str.to_string();
    schedule.hour = hour;
    schedule.minute = minute;
    if repeat == RepeatKind::Days {
        let mut picked: Vec<u8> = fields
            .get("days")
            .copied()
            .unwrap_or("")
            .split(',')
            .filter_map(|d| DAY_NAMES.iter().position(|&name| name == d).map(|idx| idx as u8))
            .collect();
        picked.sort_unstable();
        picked.dedup();
        if picked.is_empty() {
            return None;
        }
        schedule.days = picked;
    }
    Some(schedule)
}

/// Deterministic UUIDv8 derived from a 64-hex Nostr request event id.
pub fn proposal_routine_id(request_id: &str) -> Option<String> {
    let lower = request_id.to_ascii_lowercase();
    if !is_hex64(&lower) {
        return None;
    }
    let variant_nibble = u8::from_str_radix(&lower[16..17], 16).ok()?;
    let variant = (variant_nibble & 0x3) | 0x8;
    Some(format!(
        "{}-{}-8{}-{:x}{}-{}",
        &lower[0..8],
        &lower[8..12],
        &lower[13..16],
        variant,
        &lower[17..20],
        &lower[20..32]
    ))
}

fn proposal_problem(agent_pubkey: &str, task: &str, author_pubkey: &str, owner_pubkey: &str) -> Option<String> {
    let author = author_pubkey.to_ascii_lowercase();
    if !is_hex64(&author) {
        return Some("Hive can't tell which agent sent this.".to_string());
    }
    if !owner_pubkey.is_empty() && author == owner_pubkey.to_ascii_lowercase() {
        return Some("Only an agent can propose a routine.".to_string());
    }
    if author != agent_pubkey {
        return Some("An agent can only schedule itself.".to_string());
    }
    if task.chars().count() > MAX_ROUTINE_TASK {
        return Some(format!("The task is longer than {MAX_ROUTINE_TASK} characters."));
    }
    if task.contains('@') {
        return Some("The task can't tag anyone.".to_string());
    }
    None
}

fn has_routine_receipt(events: &[ThreadEvent], request_id: &str, routine_id: Option<&str>, owner_pubkey: &str) -> bool {
    let Some(id) = routine_id else {
        return false;
    };
    if owner_pubkey.is_empty() {
        return false;
    }
    let mark = format!(" — routine {id}");
    events.iter().any(|event| {
        is_owner(event, owner_pubkey)
            && event.reply_to.as_deref() == Some(request_id)
            && event.content.to_ascii_lowercase().contains("approved:")
            && event.content.trim().ends_with(&mark)
    })
}

/// Parse a routine proposal from a card's latest reply, or `None` if incomplete/mismatched.
pub fn parse_routine_proposal(
    content: &str,
    request_id: &str,
    author_pubkey: &str,
    events: &[ThreadEvent],
    owner_pubkey: &str,
) -> Option<ParsedRoutineProposal> {
    let re = routine_field_re();
    let mut fields: HashMap<String, String> = HashMap::new();
    for raw in content.split(['\n', '\r']) {
        if let Some(caps) = re.captures(raw.trim()) {
            let key = caps[1].to_ascii_lowercase();
            fields.insert(key, caps[2].trim().to_string());
        }
    }
    let name = fields.remove("routine").filter(|s| !s.is_empty() && s.chars().count() <= MAX_ROUTINE_NAME)?;
    let every = fields.remove("every").filter(|s| !s.is_empty())?;
    let task = fields.remove("task").filter(|s| !s.is_empty())?;
    let schedule = parse_routine_schedule(&every)?;
    let agent_pubkey = every
        .split(' ')
        .find_map(|part| part.strip_prefix("agent="))
        .map(str::to_ascii_lowercase)
        .filter(|key| is_hex64(key))?;
    let asked = approval_action(content)?;
    let expected_action = format!("create routine \"{name}\"");
    if norm_text(&asked) != norm_text(&expected_action) {
        return None;
    }
    let routine_id = proposal_routine_id(request_id);
    let problem = proposal_problem(&agent_pubkey, &task, author_pubkey, owner_pubkey);
    let created = has_routine_receipt(events, request_id, routine_id.as_deref(), owner_pubkey);
    Some(ParsedRoutineProposal { name, schedule, agent_pubkey, task, routine_id, problem, created })
}

struct RawCard {
    agent: String,
    reply_indices: Vec<usize>,
    state: ProgressState,
}

/// Annotate each event's `choices` and group `events` into visual thread items
/// (messages + progress cards with approval & routine metadata).
pub fn annotate_thread(events: &mut [ThreadEvent], owner_pubkey: &str) -> Vec<ThreadItem> {
    // 1. Annotate Choices on every event (before grouping so both standalone
    //    messages and replies inside cards carry their parsed choices).
    let parsed_choices: Vec<Option<ParsedChoices>> = events
        .iter()
        .map(|event| {
            let questions = choice_questions(&event.content);
            if questions.is_empty() {
                None
            } else {
                let answered = choices_answered(event, &questions, events, owner_pubkey);
                Some(ParsedChoices { questions, answered })
            }
        })
        .collect();
    for (event, choices) in events.iter_mut().zip(parsed_choices) {
        event.choices = choices;
    }

    // 2. Group owner-mentioned agent replies into progress cards. Any other agent
    //    reply stays a message unless it asks for an approval.
    let mut agents_seen: HashSet<String> = HashSet::new();
    let mut agents: Vec<String> = Vec::new();
    for event in events.iter() {
        if !is_owner(event, owner_pubkey) && agents_seen.insert(event.label.clone()) {
            agents.push(event.label.clone());
        }
    }

    let mut open: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut cards: Vec<RawCard> = Vec::new();
    for (idx, event) in events.iter().enumerate() {
        if is_owner(event, owner_pubkey) {
            for agent in &agents {
                if !open.contains_key(agent) && mentions(&event.content, agent) {
                    open.insert(agent.clone(), Vec::new());
                }
            }
        } else if let Some(replies) = open.get_mut(&event.label) {
            replies.push(idx);
            if let Some(state) = progress_status(&event.content) {
                if let Some(closed) = open.remove(&event.label) {
                    if !closed.is_empty() {
                        cards.push(RawCard { agent: event.label.clone(), reply_indices: closed, state });
                    }
                }
            }
        } else if approval_action(&event.content).is_some() {
            // An `Approve:` request needs the owner's tap even when another agent,
            // not the owner, tagged its author, so it gets a card of its own.
            if let Some(state @ (ProgressState::Review | ProgressState::Question)) = progress_status(&event.content) {
                cards.push(RawCard { agent: event.label.clone(), reply_indices: vec![idx], state });
            }
        }
    }
    for (agent, replies) in open {
        if !replies.is_empty() {
            cards.push(RawCard { agent, reply_indices: replies, state: ProgressState::InProgress });
        }
    }

    // 3. Place each card at its latest reply's position and resolve latest approval per agent.
    let mut card_at: HashMap<usize, usize> = HashMap::new();
    let mut grouped: HashSet<usize> = HashSet::new();
    for (card_idx, card) in cards.iter().enumerate() {
        if let Some(&latest_idx) = card.reply_indices.last() {
            card_at.insert(latest_idx, card_idx);
        }
        for &reply_idx in &card.reply_indices {
            grouped.insert(reply_idx);
        }
    }

    // Track the newest approval request id per agent in thread order.
    let mut latest_approval_by_agent: HashMap<String, String> = HashMap::new();
    for (idx, latest) in events.iter().enumerate() {
        if let Some(&card_idx) = card_at.get(&idx) {
            let card = &cards[card_idx];
            if approval_action(&latest.content).is_some() {
                latest_approval_by_agent.insert(card.agent.clone(), latest.id.clone());
            }
        }
    }

    let mut items = Vec::new();
    for (idx, latest) in events.iter().enumerate() {
        if let Some(&card_idx) = card_at.get(&idx) {
            let card = &cards[card_idx];
            let approval = approval_action(&latest.content).map(|action| {
                let decision = approval_decision(events, idx, &action, owner_pubkey);
                let superseded = latest_approval_by_agent.get(&card.agent).is_some_and(|head_id| head_id != &latest.id);
                let routine = parse_routine_proposal(&latest.content, &latest.id, &latest.pubkey, events, owner_pubkey);
                ParsedApproval { action, decision, superseded, routine }
            });
            items.push(ThreadItem::Card {
                card: Box::new(ParsedProgressCard {
                    agent: card.agent.clone(),
                    reply_ids: card.reply_indices.iter().map(|&i| events[i].id.clone()).collect(),
                    state: card.state,
                    approval,
                }),
            });
        } else if !grouped.contains(&idx) {
            items.push(ThreadItem::Message { event_id: latest.id.clone() });
        }
    }
    items
}
