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

/// Locate the first case-insensitive match of `query` in `chars`, mapping byte
/// offsets in the lowercased text back to original code-point indices so
/// case-expanding characters (such as `İ`) cannot skew the window.
fn find_match_char_span(chars: &[char], query: &str) -> Option<(usize, usize)> {
    let mut lowered = String::with_capacity(chars.len());
    let mut byte_to_char: Vec<(usize, usize)> = Vec::with_capacity(chars.len() + 1);
    for (idx, &ch) in chars.iter().enumerate() {
        byte_to_char.push((lowered.len(), idx));
        for lc in ch.to_lowercase() {
            lowered.push(lc);
        }
    }
    byte_to_char.push((lowered.len(), chars.len()));

    let locate = |needle: &str| -> Option<(usize, usize)> {
        if needle.is_empty() {
            return None;
        }
        let start_byte = lowered.find(needle)?;
        let end_byte = start_byte + needle.len();
        let start_idx = match byte_to_char.binary_search_by_key(&start_byte, |&(b, _)| b) {
            Ok(i) => byte_to_char[i].1,
            Err(i) => byte_to_char[i.saturating_sub(1)].1,
        };
        let end_idx = match byte_to_char.binary_search_by_key(&end_byte, |&(b, _)| b) {
            Ok(i) => byte_to_char[i].1,
            Err(i) => byte_to_char[i.min(byte_to_char.len() - 1)].1,
        };
        Some((start_idx, end_idx))
    };

    let collapsed = query.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    if let Some(span) = locate(&collapsed) {
        return Some(span);
    }
    for raw in query.split_whitespace() {
        if raw.starts_with('-') || raw.eq_ignore_ascii_case("or") {
            continue;
        }
        let term = raw.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
        if let Some(span) = locate(&term) {
            return Some(span);
        }
    }
    None
}

/// A search-result preview that keeps the matched query visible. Whitespace is
/// collapsed, and when the whole message does not fit the window is centred on
/// the first case-insensitive occurrence of `query` (or its first matching term
/// for multi-word queries), with a leading and/or trailing ellipsis for text
/// cut from the front/back.
pub fn search_snippet(content: Option<&str>, query: &str, max: usize) -> String {
    let flat = content.unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return "(attachment)".to_string();
    }
    if max == 0 {
        return String::new();
    }
    let chars: Vec<char> = flat.chars().collect();
    if chars.len() <= max {
        return flat;
    }
    let start = match find_match_char_span(&chars, query) {
        Some((match_start, match_end)) => {
            let mid = match_start + (match_end.saturating_sub(match_start)) / 2;
            mid.saturating_sub(max / 2).min(match_start).min(chars.len() - max)
        }
        None => 0,
    };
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
        // A match at character 800 of a long message must survive the cut.
        let text = format!("{}needle {}", "a ".repeat(400), "b ".repeat(200));
        assert_eq!(text.chars().position(|c| c == 'n'), Some(800));
        let out = search_snippet(Some(&text), "needle", 200);
        assert!(out.contains("needle"), "char-800 match should be visible: {out}");
        assert!(out.starts_with('\u{2026}'), "front should be elided: {out}");
        assert!(out.ends_with('\u{2026}'), "back should be elided: {out}");
        // Case-expanding Unicode before the match must not shift the window off it.
        let unicode = format!("{} needle {}", "İ".repeat(800), "z".repeat(300));
        let u_out = search_snippet(Some(&unicode), "NEEDLE", 200);
        assert!(u_out.contains("needle"), "unicode-prefixed match should be visible: {u_out}");
        // Multi-word non-adjacent query centres on a matching term.
        let multi = format!("{}alpha {}beta {}", "x ".repeat(400), "y ".repeat(150), "z ".repeat(100));
        let m_out = search_snippet(Some(&multi), "alpha   beta", 200);
        assert!(m_out.contains("alpha"), "multi-word match should be visible: {m_out}");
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
