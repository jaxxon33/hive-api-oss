//! Which stored thread titles a signed caller may see.
//!
//! A root the caller cannot read is left out of the response, the same as a
//! root that has no title and a root the relay does not know. The HTTP status
//! stays 200 either way.

use std::collections::BTreeMap;

use crate::db::load::TitleAccess;

/// How many `root` query parameters one request may carry.
pub const MAX_ROOTS: usize = 100;

/// A title the caller is allowed to see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleTitle {
    /// The stored title.
    pub title: String,
    /// Channel the thread belongs to.
    pub channel_id: String,
}

/// Whether `fact` is a channel this caller may read.
///
/// A DM requires an active membership (a participant). An open channel
/// requires a relay membership. Any other visibility requires an active
/// channel membership. A removed member has `member` false.
pub fn caller_may_read(fact: &TitleAccess) -> bool {
    if fact.channel_type == "dm" {
        return fact.member;
    }
    if fact.visibility == "open" {
        return fact.relay_member;
    }
    fact.member
}

/// Titles to return for `requested` roots.
///
/// `saved` is the `titles.json` map (root id → title). `facts` are the relay
/// rows for those roots. A root is included only when it was requested, has a
/// non-empty stored title, and [`caller_may_read`] is true. Anything else is
/// absent, with no separate error.
pub fn visible_titles(
    requested: &[String],
    saved: &BTreeMap<String, String>,
    facts: &[TitleAccess],
) -> BTreeMap<String, VisibleTitle> {
    let mut by_root: BTreeMap<&str, &TitleAccess> = BTreeMap::new();
    for fact in facts {
        by_root.entry(fact.root_id.as_str()).or_insert(fact);
    }
    let mut out = BTreeMap::new();
    for root in requested {
        let Some(title) = saved.get(root).map(|title| title.trim()).filter(|title| !title.is_empty()) else {
            continue;
        };
        let Some(fact) = by_root.get(root.as_str()) else {
            continue;
        };
        if !caller_may_read(fact) {
            continue;
        }
        out.insert(root.clone(), VisibleTitle { title: title.to_string(), channel_id: fact.channel_id.clone() });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    fn fact(root_id: &str, channel_type: &str, visibility: &str, member: bool, relay_member: bool) -> TitleAccess {
        TitleAccess {
            root_id: root_id.into(),
            channel_id: "11111111-1111-4111-8111-111111111111".into(),
            channel_type: channel_type.into(),
            visibility: visibility.into(),
            member,
            relay_member,
        }
    }

    fn saved(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(root, title)| ((*root).to_string(), (*title).to_string())).collect()
    }

    #[test]
    fn access_follows_channel_kind() {
        assert!(caller_may_read(&fact("r", "stream", "private", true, false)));
        assert!(!caller_may_read(&fact("r", "stream", "private", false, true)));
        assert!(caller_may_read(&fact("r", "stream", "open", false, true)));
        assert!(!caller_may_read(&fact("r", "stream", "open", true, false)));
        assert!(caller_may_read(&fact("r", "dm", "private", true, false)));
        assert!(!caller_may_read(&fact("r", "dm", "private", false, true)));
        assert!(!caller_may_read(&fact("r", "dm", "open", false, true)));
    }

    #[test]
    fn unknown_and_forbidden_are_both_absent() {
        let open = root(1);
        let private = root(2);
        let unknown = root(3);
        let dm = root(4);
        let titles =
            saved(&[(&open, "Open thread"), (&private, "Private thread"), (&unknown, "Missing thread"), (&dm, "  ")]);
        let facts = vec![
            fact(&open, "stream", "open", false, true),
            fact(&private, "stream", "private", false, true),
            fact(&dm, "dm", "private", false, true),
        ];
        let requested = vec![open.clone(), private.clone(), unknown.clone(), dm];
        let visible = visible_titles(&requested, &titles, &facts);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[&open].title, "Open thread");
        let hidden_only = visible_titles(&[private, unknown], &titles, &facts);
        assert!(hidden_only.is_empty());
    }
}
