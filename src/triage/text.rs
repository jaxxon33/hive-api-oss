//! Text helpers: report kind, snippets and clipping.

use std::sync::OnceLock;

use regex::Regex;

use super::model::ReportKind;

fn status_line() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^[*_`\s]*status\s*:\s*[*_`\s]*(done|question|review)(?-u:\b)[^\n]*$").ok())
        .as_ref()
}

/// Agents close each report with `Status: done|question|review` as the last
/// non-empty line. Markdown emphasis around it is tolerated; a status line
/// anywhere else does not count.
pub fn report_kind_of(content: Option<&str>) -> Option<ReportKind> {
    let content = content?;
    let last = content.split('\n').map(str::trim).rfind(|line| !line.is_empty())?;
    let caps = status_line()?.captures(last)?;
    match caps.get(1)?.as_str().to_lowercase().as_str() {
        "done" => Some(ReportKind::Done),
        "question" => Some(ReportKind::Question),
        "review" => Some(ReportKind::Review),
        _ => None,
    }
}

/// Cut on code points and append an ellipsis when longer than `max`.
pub fn clip(text: &str, max: usize) -> String {
    if text.chars().count() > max {
        let head: String = text.chars().take(max).collect();
        format!("{head}…")
    } else {
        text.to_string()
    }
}

/// One-line preview: whitespace collapsed, clipped at 280 code points, and
/// `(attachment)` for empty content.
pub fn triage_snippet(content: Option<&str>, max: usize) -> String {
    let flat = content.unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return "(attachment)".to_string();
    }
    clip(&flat, max)
}

/// A search-result preview that keeps the matched query visible. Whitespace is
/// collapsed, and when the whole message does not fit the window is centred on
/// the first case-insensitive occurrence of `query`, with a leading and/or
/// trailing ellipsis for text cut from the front/back. A plain leading-`max`
/// preview can drop a match that sits past the cut (e.g. at code point 800).
pub fn search_snippet(content: Option<&str>, query: &str, max: usize) -> String {
    let flat = content.unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return "(attachment)".to_string();
    }
    if flat.chars().count() <= max {
        return flat;
    }
    let chars: Vec<char> = flat.chars().collect();
    let lowered = flat.to_lowercase();
    let needle = query.trim().to_lowercase();
    let center = match lowered.find(&needle) {
        Some(byte) => lowered[..byte].chars().count(),
        None => 0,
    };
    let half = max / 2;
    let start = center.saturating_sub(half).min(chars.len() - max);
    let end = start + max;
    let body: String = chars[start..end].iter().collect();
    let prefix = if start > 0 { "\u{2026}" } else { "" };
    let suffix = if end < chars.len() { "\u{2026}" } else { "" };
    format!("{prefix}{body}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_snippet_keeps_the_query_visible() {
        // A match buried in the middle of a long message must survive the cut.
        let text = format!("{}needle{}", "a ".repeat(300), "b ".repeat(300));
        let out = search_snippet(Some(&text), "needle", 200);
        assert!(out.contains("needle"), "match should be visible: {out}");
        assert!(out.starts_with('\u{2026}'), "front should be elided: {out}");
        assert!(out.ends_with('\u{2026}'), "back should be elided: {out}");
        // Short text is returned whole; blank content keeps the placeholder.
        assert_eq!(search_snippet(Some("short one"), "short", 200), "short one");
        assert_eq!(search_snippet(Some("   "), "x", 200), "(attachment)");
        // No match degrades to a plain leading clip.
        assert!(search_snippet(Some(&text), "zzz", 200).starts_with("a"));
    }

    #[test]
    fn snippet_never_splits_an_emoji() {
        let text = format!("{}😀tail", "a".repeat(279));
        let out = triage_snippet(Some(&text), 280);
        assert_eq!(out, format!("{}😀…", "a".repeat(279)));
        assert_eq!(triage_snippet(Some("  two\n\nlines  "), 280), "two lines");
        assert_eq!(triage_snippet(Some(""), 280), "(attachment)");
        assert_eq!(triage_snippet(None, 280), "(attachment)");
    }

    #[test]
    fn report_kind_reads_only_the_closing_status_line() {
        use ReportKind::*;
        assert_eq!(report_kind_of(Some("Merged and deployed.\n\nStatus: done")), Some(Done));
        assert_eq!(report_kind_of(Some("Which one?\n**Status: question**\n")), Some(Question));
        assert_eq!(report_kind_of(Some("PR up.\n`Status:` review (merge + deploy)")), Some(Review));
        assert_eq!(report_kind_of(Some("status: DONE")), Some(Done));
        assert_eq!(report_kind_of(Some("Status: done\nbut one more thing")), None);
        assert_eq!(report_kind_of(Some("Status: blocked")), None);
        assert_eq!(report_kind_of(Some("No status here")), None);
        assert_eq!(report_kind_of(None), None);
    }
}
