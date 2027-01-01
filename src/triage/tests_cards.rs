use crate::db::load::ThreadEvent;
use crate::triage::cards::{
    annotate_thread, approval_action, approval_decision, choice_questions, choices_answered, mentions,
    parse_routine_proposal, parse_routine_schedule, progress_status, proposal_routine_id, ApprovalDecision,
    ChoiceQuestion, ProgressState, RepeatKind, ThreadItem,
};

const OWNER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const AGENT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

fn post(id: &str, label: &str, content: &str) -> ThreadEvent {
    ThreadEvent {
        id: id.to_string(),
        pubkey: if label == "Owner" { OWNER.to_string() } else { label.to_string() },
        reply_to: None,
        label: label.to_string(),
        created_at: "2026-11-17T03:00:00Z".to_string(),
        content: content.to_string(),
        mentions_owner: false,
        clipped: false,
        images: Vec::new(),
        choices: None,
    }
}

fn shape(items: &[ThreadItem]) -> Vec<String> {
    items
        .iter()
        .map(|item| match item {
            ThreadItem::Message { event_id } => event_id.clone(),
            ThreadItem::Card { card } => format!(
                "{}:{}:{}",
                card.agent,
                card.reply_ids.join(","),
                match card.state {
                    ProgressState::InProgress => "inProgress",
                    ProgressState::Question => "question",
                    ProgressState::Review => "review",
                    ProgressState::Done => "done",
                }
            ),
        })
        .collect()
}

#[test]
fn reads_progress_status_line() {
    assert_eq!(progress_status("Fixed it.\n\nStatus: done\n"), Some(ProgressState::Done));
    assert_eq!(progress_status("OK to merge?\n**Status:** review"), Some(ProgressState::Review));
    assert_eq!(progress_status("Which one?\nstatus: Question."), Some(ProgressState::Question));
    assert_eq!(progress_status("Status: done\nbut more text after"), None);
    assert_eq!(progress_status("Status: working"), None);
    assert_eq!(progress_status("Status: doneness"), None);
    assert_eq!(progress_status(""), None);
}

#[test]
fn mentions_requires_whole_agent_name() {
    assert!(mentions("@claude-opus you building?", "Claude-Opus"));
    assert!(!mentions("@Claude-Opus2 hi", "Claude-Opus"));
    assert!(!mentions("@Claude-Opus-2 hi", "Claude-Opus"));
    assert!(!mentions("email someone@AgentA.com", "AgentA"));
    assert!(mentions("(@AgentA) please check", "AgentA"));
}

#[test]
fn groups_agent_replies_until_status_line() {
    let mut events = vec![
        post("ask", "Owner", "@AgentA build it"),
        post("a", "AgentA", "On it"),
        post("nudge", "Owner", "@AgentA progress?"),
        post("b", "AgentA", "Built.\nStatus: review"),
        post("after", "AgentA", "One more thing"),
    ];
    let items = annotate_thread(&mut events, OWNER);
    assert_eq!(shape(&items), vec!["ask", "nudge", "AgentA:a,b:review", "after"]);
}

#[test]
fn keeps_one_card_per_agent_and_open_cards_stay_in_progress() {
    let mut events = vec![
        post("ask", "Owner", "@AgentA @Cursor thoughts?"),
        post("c", "Cursor", "Yes.\nStatus: done"),
        post("s", "AgentA", "Looking"),
    ];
    let items = annotate_thread(&mut events, OWNER);
    assert_eq!(shape(&items), vec!["ask", "Cursor:c:done", "AgentA:s:inProgress"]);
}

#[test]
fn leaves_unrequested_replies_as_messages() {
    let mut events = vec![
        post("root", "AgentB", "Heads up.\nStatus: done"),
        post("ask", "Owner", "@AgentA see above"),
        post("f", "AgentB", "Also this"),
    ];
    let items = annotate_thread(&mut events, OWNER);
    assert_eq!(shape(&items), vec!["root", "ask", "f"]);
}

#[test]
fn shows_every_event_exactly_once() {
    use std::collections::HashSet;

    let mut events: Vec<ThreadEvent> = (0..20)
        .map(|i| {
            if i % 3 == 0 {
                post(&format!("p{i}"), "Owner", "@AgentA go")
            } else {
                post(&format!("s{i}"), "AgentA", if i % 4 == 0 { "x\nStatus: done" } else { "x" })
            }
        })
        .collect();
    let expected: HashSet<String> = events.iter().map(|e| e.id.clone()).collect();
    let items = annotate_thread(&mut events, OWNER);
    let ids: Vec<String> = items
        .into_iter()
        .flat_map(|item| match item {
            ThreadItem::Message { event_id } => vec![event_id],
            ThreadItem::Card { card } => card.reply_ids,
        })
        .collect();
    assert_eq!(ids.len(), events.len());
    assert_eq!(ids.into_iter().collect::<HashSet<_>>(), expected);
}

#[test]
fn recognises_owner_by_key_only() {
    let mut imposter = post("imposter", "Owner", "@AgentA build it");
    imposter.pubkey = OTHER.to_string();
    let mut events = vec![imposter, post("b", "AgentA", "Built.\nStatus: done")];
    assert_eq!(shape(&annotate_thread(&mut events, OWNER)), vec!["imposter", "b"]);

    let mut no_owner = vec![post("ask", "Owner", "@AgentA go"), post("c", "AgentA", "x\nStatus: done")];
    assert_eq!(shape(&annotate_thread(&mut no_owner, "")), vec!["ask", "c"]);
}

#[test]
fn parses_choices_and_reads_owner_answer() {
    let ask = [
        "Three quick ones:",
        "",
        "1. **Serving customers?**",
        "Choices: Ice cream & drinks / Tickets & pool floats / Both",
        "",
        "Which headsets?",
        "**Choices (all that apply):** Quest 3 / Quest 3S / Quest 2",
        "",
        "Status: question",
    ]
    .join("\n");
    let qs = choice_questions(&ask);
    assert_eq!(
        qs,
        vec![
            ChoiceQuestion {
                prompt: Some("Serving customers?".to_string()),
                options: vec!["Ice cream & drinks".into(), "Tickets & pool floats".into(), "Both".into()],
                multiple: false,
            },
            ChoiceQuestion {
                prompt: Some("Which headsets?".to_string()),
                options: vec!["Quest 3".into(), "Quest 3S".into(), "Quest 2".into()],
                multiple: true,
            },
        ]
    );

    // Adjacent choices line leaves second prompt as None; deduplicates options case-insensitively.
    let adj = choice_questions("Pick:\nChoices (all that apply): A / B\nChoices: C / D\nStatus: review");
    assert_eq!(adj[0].prompt.as_deref(), Some("Pick:"));
    assert_eq!(adj[1].prompt, None);
    assert_eq!(choice_questions("Which?\nChoices: A/B / C / c\nStatus: question")[0].options, vec!["A/B", "C"]);

    // Rejects non-explicit asks, approvals, done status, and <2 options.
    assert!(choice_questions("Which build?\nStatus: question").is_empty());
    assert!(choice_questions("Approve: Deploy\nChoices: Yes / No\nStatus: review").is_empty());
    assert!(choice_questions("Choices: Yes / No\nStatus: done").is_empty());
    assert!(choice_questions("Choices: Yes\nStatus: question").is_empty());
    assert!(!choice_questions("Choices: Yes / No\r\nStatus: review\r\n").is_empty());

    // Answered detection.
    let q_event = post("ask", "Neon", &ask);
    let mut reply_numbered = post("r1", "Owner", "@Neon\n1. Serving customers? → Both\n2. Which headsets? → Quest 3");
    reply_numbered.reply_to = Some("ask".to_string());
    assert!(choices_answered(&q_event, &qs, &[q_event.clone(), reply_numbered], OWNER));

    let mut reply_word = post("r2", "Owner", "@Neon both please");
    reply_word.reply_to = Some("ask".to_string());
    assert!(choices_answered(&q_event, &qs, &[q_event.clone(), reply_word], OWNER));

    let mut reply_free = post("r3", "Owner", "@Neon what is a Quest 3S?");
    reply_free.reply_to = Some("ask".to_string());
    assert!(!choices_answered(&q_event, &qs, &[q_event.clone(), reply_free], OWNER));

    let mut wrong_author = post("r4", "Other", "@Neon Both");
    wrong_author.pubkey = OTHER.to_string();
    wrong_author.reply_to = Some("ask".to_string());
    assert!(!choices_answered(&q_event, &qs, &[q_event.clone(), wrong_author], OWNER));
}

#[test]
fn parses_approvals_decisions_and_superseding() {
    assert_eq!(approval_action("Ready.\nApprove: Merge PR #84\nStatus: review").as_deref(), Some("Merge PR #84"));
    assert_eq!(approval_action("OK.\n**Approve:** Deploy v2\nStatus: review").as_deref(), Some("Deploy v2"));
    assert_eq!(approval_action("Approve: first\nApprove: second\nStatus: review").as_deref(), Some("second"));
    assert_eq!(approval_action("I can approve: if you want.\nStatus: review"), None);

    let req = post("r", "AgentA", "Approve: Deploy v2\nStatus: review");
    let mut approved = post("a", "Owner", "@AgentA Agent Approved: Deploy v2");
    approved.reply_to = Some("r".to_string());
    let mut denied = post("d", "Owner", "@AgentA Denied: Deploy v2 — hold until Monday");
    denied.reply_to = Some("r".to_string());

    assert_eq!(
        approval_decision(&[req.clone(), approved.clone()], 0, "Deploy v2", OWNER),
        Some(ApprovalDecision::Approved)
    );
    assert_eq!(approval_decision(&[req.clone(), denied], 0, "Deploy v2", OWNER), Some(ApprovalDecision::Denied));
    assert_eq!(approval_decision(&[approved, req], 1, "Deploy v2", OWNER), None);

    // Superseding: older request from same agent is marked superseded.
    let mut events = vec![
        post("ask", "Owner", "@AgentA ship it"),
        post("r1", "AgentA", "Approve: Deploy v2\nStatus: review"),
        post("p", "Owner", "@AgentA wrong one, ship v3"),
        post("r2", "AgentA", "Approve: Deploy v3\nStatus: review"),
    ];
    let items = annotate_thread(&mut events, OWNER);
    let approvals: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            ThreadItem::Card { card } => {
                card.approval.as_ref().map(|a| (card.reply_ids.last().unwrap().as_str(), a.superseded))
            }
            ThreadItem::Message { .. } => None,
        })
        .collect();
    assert_eq!(approvals, vec![("r1", true), ("r2", false)]);
}

#[test]
fn parses_routine_proposals_safety_and_receipt() {
    let req_id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let expected_uuid = "01234567-89ab-8def-8123-456789abcdef";
    assert_eq!(proposal_routine_id(req_id).as_deref(), Some(expected_uuid));
    assert_eq!(proposal_routine_id(&req_id.to_uppercase()).as_deref(), Some(expected_uuid));
    assert_eq!(proposal_routine_id("short"), None);

    let body = format!(
        "Here's the routine.\n\
         **Routine:** Check backups\n\
         Every: hive-routine v1 repeat=days tz=Australia/Melbourne at=07:00 days=MON agent={}\n\
         **Task:** check the backups and tell me if any failed\n\
         Approve: create routine \"Check backups\"\n\
         Status: review",
        AGENT.to_uppercase()
    );
    let p = parse_routine_proposal(&body, req_id, AGENT, &[], OWNER).expect("parsed routine");
    assert_eq!(p.name, "Check backups");
    assert_eq!(p.agent_pubkey, AGENT);
    assert_eq!(p.task, "check the backups and tell me if any failed");
    assert_eq!(p.schedule.repeat, RepeatKind::Days);
    assert_eq!(p.schedule.days, vec![1]);
    assert_eq!(p.schedule.hour, 7);
    assert_eq!(p.schedule.minute, 0);
    assert_eq!(p.schedule.time_zone, "Australia/Melbourne");
    assert_eq!(p.routine_id.as_deref(), Some(expected_uuid));
    assert_eq!(p.problem, None);
    assert!(!p.created);

    // Safety rules.
    let wrong_agent = parse_routine_proposal(&body, req_id, OTHER, &[], OWNER).unwrap();
    assert_eq!(wrong_agent.problem.as_deref(), Some("An agent can only schedule itself."));
    let tagged = body.replace("check the backups", "ping @Owner about backups");
    let tagged_p = parse_routine_proposal(&tagged, req_id, AGENT, &[], OWNER).unwrap();
    assert_eq!(tagged_p.problem.as_deref(), Some("The task can't tag anyone."));

    // Invalid schedule rejected.
    assert!(parse_routine_schedule("hive-routine v1 repeat=hours every=0").is_none());
    assert!(parse_routine_schedule("hive-routine v1 repeat=hours every=1").is_some());
    assert!(parse_routine_schedule("hive-routine v1 repeat=daily tz=Not/AZone at=07:00").is_none());

    // Receipt check.
    let mut receipt =
        post("rcpt", "Owner", &format!("@Helper Approved: create routine \"Check backups\" — routine {expected_uuid}"));
    receipt.reply_to = Some(req_id.to_string());
    let with_receipt = parse_routine_proposal(&body, req_id, AGENT, &[receipt], OWNER).unwrap();
    assert!(with_receipt.created);

    let mut plain_approved = post("plain", "Owner", "@Helper Approved: create routine \"Check backups\"");
    plain_approved.reply_to = Some(req_id.to_string());
    let without_receipt = parse_routine_proposal(&body, req_id, AGENT, &[plain_approved], OWNER).unwrap();
    assert!(!without_receipt.created);
}

#[test]
fn shows_an_approval_card_when_another_agent_asked_for_it() {
    // The owner names Fizz without tagging it; only Sol tags Fizz.
    let mut events = vec![
        post("ask", "Owner", "@Sol get Fizz to do it"),
        post("s1", "Sol", "@Fizz please post the card\nStatus: done"),
        post("f1", "Fizz", "Ready.\nApprove: Deploy v2\nStatus: review"),
        post("o1", "Owner", "@Sol where is it?"),
    ];
    let items = annotate_thread(&mut events, OWNER);
    assert_eq!(shape(&items), vec!["ask", "Sol:s1:done", "Fizz:f1:review", "o1"]);
    let ThreadItem::Card { card } = &items[2] else { panic!("expected a card") };
    let approval = card.approval.as_ref().expect("approval");
    assert_eq!(approval.action, "Deploy v2");
    assert!(!approval.superseded);

    // A newer request, asked for by the owner this time, supersedes it.
    events.push(post("o2", "Owner", "@Fizz post it again"));
    events.push(post("f2", "Fizz", "Approve: Deploy v2\nStatus: review"));
    let superseded: Vec<_> = annotate_thread(&mut events, OWNER)
        .iter()
        .filter_map(|item| match item {
            ThreadItem::Card { card } => {
                card.approval.as_ref().map(|a| (card.reply_ids.last().unwrap().clone(), a.superseded))
            }
            ThreadItem::Message { .. } => None,
        })
        .collect();
    assert_eq!(superseded, vec![("f1".to_string(), true), ("f2".to_string(), false)]);
}

#[test]
fn keeps_untagged_agent_replies_without_a_request_as_messages() {
    let mut events = vec![
        post("s1", "Sol", "@Fizz check this\nStatus: review"),
        post("f1", "Fizz", "Looks fine.\nStatus: done"),
        post("f2", "Fizz", "Approve: Deploy v2\nStatus: done"),
        post("f3", "Fizz", "Approve: Deploy v2"),
    ];
    assert_eq!(shape(&annotate_thread(&mut events, OWNER)), vec!["s1", "f1", "f2", "f3"]);
}
