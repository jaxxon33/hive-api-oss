//! Status derivation and payload building (`triage.ts`).
//!
//! Settling is a bookmark ("settled up to event X"), never a flag, so nothing
//! has to flip it back: each newer event is judged by the same rules. When
//! timestamps tie at one-second resolution, events are ordered the way the
//! relay query picks a thread's latest event (`created_at DESC, id DESC`): an
//! event with a larger id than the bookmark counts as new, one with a smaller
//! or equal id was already covered when the owner settled through the latest.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use super::model::*;
use super::text::clip;
use crate::jstime::{iso_ms, ms};

/// Hours after the owner's post before the heuristic says "waiting too long".
pub const WAIT_HOURS: i64 = 8;
/// Older assignments are not tracked by the heuristic.
pub const WAIT_TRACK_DAYS: i64 = 14;
/// Agents began closing reports with a `Status:` line at this rollout; earlier
/// assignments can never be stopped by the rule.
pub const WAIT_TRACKING_SINCE: &str = "2026-09-30T08:50:00Z";
/// Settled threads older than this drop out of the payload.
pub const SETTLED_RETURN_DAYS: i64 = 7;
const DAY_MS: i64 = 86_400_000;
const COMPACT_SNIPPET: usize = 160;

/// True when the event is not covered by the settle bookmark.
fn after_mark(at: &str, id: &str, mark: Option<&SettleMark>) -> bool {
    let Some(mark) = mark else { return true };
    let event_ms = ms(Some(at));
    let mark_ms = ms(Some(&mark.up_to_at));
    event_ms > mark_ms || (event_ms == mark_ms && id.to_ascii_lowercase() > mark.up_to.to_ascii_lowercase())
}

/// A snooze is active until it expires (`pool` never does).
pub fn snooze_active(mark: Option<&SnoozeMark>, now: i64) -> bool {
    match mark {
        None => false,
        Some(mark) => mark.until == "pool" || ms(Some(&mark.until)) > now,
    }
}

/// What the thread asks of the owner: an unanswered question/review wins over
/// a later done report unless the settle bookmark already covers it.
pub fn effective_report_kind(facts: &ThreadFacts, settle: Option<&SettleMark>) -> Option<ReportKind> {
    if let Some(ask) = &facts.open_ask {
        if ms(Some(&ask.at)) > ms(facts.owner_last_at.as_deref()) && after_mark(&ask.at, &ask.id, settle) {
            return Some(ask.kind.into());
        }
    }
    facts.report_kind
}

/// Derive one thread's status.
pub fn derive_status(
    facts: &ThreadFacts,
    settle: Option<&SettleMark>,
    snooze: Option<&SnoozeMark>,
    now: i64,
    follow_up: Option<&FollowUpMark>,
) -> ThreadStatus {
    let snoozed = snooze_active(snooze, now);
    let mention_open = match (&facts.mention_last_id, &facts.mention_last_at) {
        (Some(id), Some(at)) => ms(Some(at)) > ms(facts.owner_last_at.as_deref()) && after_mark(at, id, settle),
        _ => false,
    };
    let status = |status| ThreadStatus { status, warm: false };
    if mention_open {
        // A mention newer than the snooze breaks through it.
        if let (true, Some(at), Some(snooze)) = (snoozed, &facts.mention_last_at, snooze) {
            if ms(Some(at)) <= ms(Some(&snooze.at)) {
                return status(TriageStatus::Snoozed);
            }
        }
        return status(TriageStatus::NeedsYou);
    }
    if snoozed {
        return status(TriageStatus::Snoozed);
    }
    // A follow-up date that has arrived keeps the thread needing the owner.
    if let Some(follow_up) = follow_up {
        if ms(Some(&follow_up.due)) <= now {
            return status(TriageStatus::NeedsYou);
        }
    }
    if let Some(settle) = settle {
        if ms(facts.owner_last_at.as_deref()) > ms(Some(&settle.up_to_at)) {
            return status(TriageStatus::InFlight);
        }
        return ThreadStatus {
            status: TriageStatus::Settled,
            warm: after_mark(&facts.last_at, &facts.last_id, Some(settle)),
        };
    }
    status(TriageStatus::InFlight)
}

/// The follow-up clock. It starts at the owner's last post and only stops when
/// an assignee reports `Status: done`, or when anyone hands a question/review
/// back. An explicit follow-up date replaces the estimate.
pub fn waiting_of(
    facts: &ThreadFacts,
    settle: Option<&SettleMark>,
    follow_up: Option<&FollowUpMark>,
    now: i64,
) -> Option<Waiting> {
    if let Some(follow_up) = follow_up {
        return Some(Waiting {
            since: facts.owner_last_at.clone().unwrap_or_else(|| follow_up.at.clone()),
            due: follow_up.due.clone(),
            overdue: ms(Some(&follow_up.due)) <= now,
            source: WaitingSource::FollowUp,
        });
    }
    let since = facts.owner_last_at.as_deref()?;
    let since_ms = ms(Some(since));
    if since_ms < now - WAIT_TRACK_DAYS * DAY_MS || since_ms < ms(Some(WAIT_TRACKING_SINCE)) {
        return None;
    }
    if let Some(settle) = settle {
        if ms(Some(&settle.up_to_at)) >= since_ms {
            return None;
        }
    }
    if ms(facts.assignee_done_at.as_deref()) > since_ms {
        return None;
    }
    if let Some(ask) = &facts.open_ask {
        if ms(Some(&ask.at)) > since_ms {
            return None;
        }
    }
    let due = since_ms + WAIT_HOURS * 3_600_000;
    Some(Waiting { since: since.to_string(), due: iso_ms(due), overdue: due <= now, source: WaitingSource::Heuristic })
}

fn compare_threads(a: &TriageThread, b: &TriageThread) -> Ordering {
    a.status
        .urgency()
        .cmp(&b.status.urgency())
        .then(a.priority.rank().cmp(&b.priority.rank()))
        .then(ms(Some(&b.last_at)).cmp(&ms(Some(&a.last_at))))
        .then(a.root_id.cmp(&b.root_id))
}

fn short_label(labels: &BTreeMap<String, String>, pubkey: &str) -> String {
    labels.get(pubkey).cloned().unwrap_or_else(|| pubkey.chars().take(12).collect())
}

/// Build the payload from relay facts, marks and labels. `empty_channels` are
/// accessible, unarchived projects with no threads; they appear in `channels`
/// as settled with zero counts and `lastAt` = their creation time.
pub fn build_triage(
    facts: &[ThreadFacts],
    empty_channels: &[EmptyChannel],
    marks: &TriageMarks,
    labels: &BTreeMap<String, String>,
    now: i64,
    revision: i64,
) -> TriagePayload {
    let settled_cutoff = now - SETTLED_RETURN_DAYS * DAY_MS;
    let mut channels: Vec<TriageChannel> = Vec::new();
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    let mut threads: Vec<TriageThread> = Vec::new();
    let mut needs_you = 0;
    let mut counts = TriageCounts::default();
    for fact in facts {
        let settle = marks.settled.get(&fact.root_id);
        let snooze = marks.snoozed.get(&fact.root_id);
        let follow_up = marks.follow_ups.get(&fact.root_id);
        let derived = derive_status(fact, settle, snooze, now, follow_up);
        // Scheduled workflow triggers stay out of Hive until an agent mentions
        // the owner or the owner interacts with the thread (reply, settle,
        // snooze, or follow-up).
        if fact.workflow_root
            && derived.status == TriageStatus::InFlight
            && fact.owner_last_at.is_none()
            && settle.is_none()
            && !snooze_active(snooze, now)
            && follow_up.is_none()
        {
            continue;
        }
        let priority = marks.priority.get(&fact.channel_id).copied().unwrap_or(ChannelPriority::Normal);
        let slot = *index.entry(fact.channel_id.clone()).or_insert_with(|| {
            channels.push(TriageChannel {
                channel_id: fact.channel_id.clone(),
                channel_name: fact.channel_name.clone(),
                channel_type: fact.channel_type.clone(),
                status: derived.status,
                priority,
                counts: StatusCounts::default(),
                last_at: fact.last_at.clone(),
            });
            channels.len() - 1
        });
        let channel = &mut channels[slot];
        channel.counts.add(derived.status);
        if derived.status.urgency() < channel.status.urgency() {
            channel.status = derived.status;
        }
        if ms(Some(&fact.last_at)) > ms(Some(&channel.last_at)) {
            channel.last_at = fact.last_at.clone();
        }
        let report_kind = effective_report_kind(fact, settle);
        let waiting = if derived.status == TriageStatus::InFlight || follow_up.is_some() {
            waiting_of(fact, settle, follow_up, now)
        } else {
            None
        };
        if derived.status == TriageStatus::NeedsYou {
            needs_you += 1;
            match report_kind {
                Some(ReportKind::Question | ReportKind::Review) => counts.decisions += 1,
                Some(ReportKind::Done) => counts.done += 1,
                None => counts.unclassified += 1,
            }
        }
        if derived.status == TriageStatus::InFlight && waiting.as_ref().is_some_and(|w| w.overdue) {
            counts.waiting += 1;
        }
        let proposal = marks.proposals.get(&fact.root_id).map(|mark| ThreadProposal {
            stale: mark.up_to != fact.last_id,
            blocked: fact.open_ask.is_some(),
            mark: mark.clone(),
        });
        if let Some(p) = &proposal {
            if !p.stale
                && !p.blocked
                && p.mark.verdict == ProposalVerdict::Settle
                && derived.status != TriageStatus::Settled
            {
                counts.suggested_settles += 1;
            }
        }
        if derived.status == TriageStatus::Settled && ms(Some(&fact.last_at)) < settled_cutoff {
            continue;
        }
        threads.push(TriageThread {
            root_id: fact.root_id.clone(),
            channel_id: fact.channel_id.clone(),
            channel_name: fact.channel_name.clone(),
            channel_type: fact.channel_type.clone(),
            root_at: fact.root_at.clone(),
            root_snippet: fact.root_snippet.clone(),
            title: None,
            root_pubkey: fact.root_pubkey.clone(),
            last_id: fact.last_id.clone(),
            last_at: fact.last_at.clone(),
            last_pubkey: fact.last_pubkey.clone(),
            last_snippet: fact.last_snippet.clone(),
            owner_last_at: fact.owner_last_at.clone(),
            mention_last_id: fact.mention_last_id.clone(),
            mention_last_at: fact.mention_last_at.clone(),
            report_kind,
            open_ask: fact.open_ask.clone(),
            assignees: fact.assignees.clone(),
            assignee_done_at: fact.assignee_done_at.clone(),
            count: fact.count,
            status: derived.status,
            warm: derived.warm,
            last_label: short_label(labels, &fact.last_pubkey),
            root_label: short_label(labels, &fact.root_pubkey),
            assignee_labels: fact.assignees.iter().map(|k| short_label(labels, k)).collect(),
            priority,
            settled_at: settle.map(|s| s.at.clone()),
            snooze_until: if snooze_active(snooze, now) { snooze.map(|s| s.until.clone()) } else { None },
            pinned: false,
            follow_up: follow_up.map(|f| f.due.clone()),
            waiting,
            proposal,
        });
    }
    for empty in empty_channels {
        if index.contains_key(&empty.channel_id) {
            continue;
        }
        index.insert(empty.channel_id.clone(), channels.len());
        channels.push(TriageChannel {
            channel_id: empty.channel_id.clone(),
            channel_name: empty.channel_name.clone(),
            channel_type: empty.channel_type.clone(),
            status: TriageStatus::Settled,
            priority: marks.priority.get(&empty.channel_id).copied().unwrap_or(ChannelPriority::Normal),
            counts: StatusCounts::default(),
            last_at: empty.created_at.clone(),
        });
    }
    let mut seeds: Vec<TriageSeed> = marks
        .seeds
        .iter()
        .map(|(id, seed)| TriageSeed {
            text: seed.text.clone(),
            resurface_at: seed.resurface_at.clone(),
            at: seed.at.clone(),
            id: id.clone(),
            due: ms(Some(&seed.resurface_at)) <= now,
        })
        .collect();
    seeds.sort_by(|a, b| ms(Some(&a.resurface_at)).cmp(&ms(Some(&b.resurface_at))).then(a.id.cmp(&b.id)));
    counts.seeds_due = seeds.iter().filter(|seed| seed.due).count() as i64;
    threads.sort_by(compare_threads);
    channels.sort_by(|a, b| {
        a.status
            .urgency()
            .cmp(&b.status.urgency())
            .then(a.priority.rank().cmp(&b.priority.rank()))
            .then(ms(Some(&b.last_at)).cmp(&ms(Some(&a.last_at))))
            .then(a.channel_name.cmp(&b.channel_name))
            .then(a.channel_id.cmp(&b.channel_id))
    });
    TriagePayload { revision, generated_at: iso_ms(now), needs_you, counts, threads, channels, seeds }
}

/// The payload for small clients: settled threads dropped, snippets and
/// suggestion evidence shortened. Counts and channels unchanged.
pub fn compact_payload(payload: &TriagePayload) -> TriagePayload {
    let threads = payload
        .threads
        .iter()
        .filter(|thread| thread.status != TriageStatus::Settled)
        .map(|thread| {
            let mut thread = thread.clone();
            thread.root_snippet = clip(&thread.root_snippet, COMPACT_SNIPPET);
            thread.last_snippet = clip(&thread.last_snippet, COMPACT_SNIPPET);
            if let Some(proposal) = &mut thread.proposal {
                proposal.mark.evidence =
                    proposal.mark.evidence.iter().map(|line| clip(line, COMPACT_SNIPPET)).collect();
            }
            thread
        })
        .collect();
    TriagePayload { threads, ..payload.clone() }
}
