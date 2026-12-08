//! Window titles with their volatile parts taken out.
//!
//! A window keeps its identity across an app relaunch or a reboot while its
//! title drifts: a PDF viewer shows the page it is on ("notes.pdf – Page 31 of
//! 49"), an editor marks unsaved changes ("• draft.md", "Report — Edited"), a
//! mail or chat app counts unread items ("(3) Inbox"). Session restore and the
//! float toggle's per-window memory compare titles through
//! [`normalize_title`], so those drifts do not make the same window look new.
//!
//! The result is only ever compared with another normalized title of the same
//! app. An empty result means the title says nothing about which window it is
//! (no title, or a placeholder an app shows while loading); callers must not
//! match on it.

use std::sync::LazyLock;

use regex::Regex;

/// Page counters: "– Page 3 of 9", "- Page 3", "(page 3 of 9)", "— p. 3".
/// The page the window is on changes; the page count ("of 9") belongs to the
/// document, so it is kept: two windows on the same file name in different
/// folders usually differ in length.
static PAGE_COUNTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\s*(?:[-–—:|]\s*)?\(?\s*(?:page|p\.)\s*\d+(?:\s*(?:of|/)\s*(?P<total>\d+))?\s*\)?\s*$",
    )
    .expect("page counter pattern")
});

/// Unsaved-changes markers at the end: "— Edited", "- Edited", "(Edited)",
/// "[Modified]", " *", " •", " ●".
static UNSAVED_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s*(?:(?:[-–—]\s*)?\(?\[?(?:edited|modified|unsaved)\]?\)?|[*•●])\s*$")
        .expect("unsaved suffix pattern")
});

/// Unsaved-changes markers at the start: "* ", "• ", "● ".
static UNSAVED_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*[*•●]\s+").expect("unsaved prefix pattern"));

/// Unread counters at the start: "(3) Inbox", "[12] Chat".
static COUNT_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*[(\[]\d+[)\]]\s+").expect("count prefix pattern"));

/// A trailing duplicate counter: "Untitled (2)".
static COUNT_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+\(\d+\)\s*$").expect("count suffix pattern"));

static WHITESPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+").expect("whitespace pattern"));

/// Placeholders apps show before a window has its real title.
const LOADING_TITLES: &[&str] = &["loading", "loading…", "loading...", "untitled window"];

/// `title` without the parts that change while the window stays the same.
///
/// `bundle_id` is accepted so a rule can be specific to one app if one is ever
/// needed; every rule today is generic, so two apps with the same title get the
/// same result (callers always compare within one app).
pub(crate) fn normalize_title(bundle_id: &str, title: &str) -> String {
    let _ = bundle_id;
    let mut text = WHITESPACE.replace_all(title.trim(), " ").into_owned();
    // Each rule can expose another ("notes.pdf – Page 2 of 9 — Edited"), so
    // repeat until nothing changes. Titles are short; this runs a few times.
    let mut pages = None;
    loop {
        let before = text.len();
        if let Some(found) = PAGE_COUNTER.captures(&text) {
            pages = pages.or_else(|| found.name("total").map(|total| total.as_str().to_owned()));
            let start = found.get(0).map_or(text.len(), |all| all.start());
            text.truncate(start);
            let trimmed = text.trim().len();
            text.truncate(trimmed);
        }
        for pattern in [
            &*UNSAVED_SUFFIX,
            &*UNSAVED_PREFIX,
            &*COUNT_PREFIX,
            &*COUNT_SUFFIX,
        ] {
            let replaced = pattern.replace(&text, "").trim().to_owned();
            text = replaced;
        }
        if text.len() == before {
            break;
        }
    }
    if text.is_empty() || LOADING_TITLES.contains(&text.to_lowercase().as_str()) {
        return String::new();
    }
    match pages {
        Some(pages) => format!("{text} [{pages} pages]"),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(title: &str) -> String {
        normalize_title("example.app", title)
    }

    #[test]
    fn page_counters_are_dropped() {
        assert_eq!(
            n("notes.pdf – Page 31 of 49"),
            n("notes.pdf – Page 1 of 49")
        );
        assert_eq!(n("Report.pdf (page 3 of 9)"), n("Report.pdf - Page 8 of 9"));
        assert_eq!(n("Report.pdf — Page 3"), "Report.pdf");
    }

    #[test]
    fn page_totals_tell_documents_apart() {
        assert_ne!(
            n("notes.pdf – Page 31 of 49"),
            n("notes.pdf - Page 1 of 259")
        );
    }

    #[test]
    fn unsaved_markers_are_dropped() {
        assert_eq!(n("Draft — Edited"), "Draft");
        assert_eq!(n("Draft - Edited"), "Draft");
        assert_eq!(n("• draft.md"), "draft.md");
        assert_eq!(n("draft.md ●"), "draft.md");
        assert_eq!(n("* scratch.txt"), "scratch.txt");
        assert_eq!(n("scratch.txt [Modified]"), "scratch.txt");
    }

    #[test]
    fn counters_are_dropped() {
        assert_eq!(n("(3) Inbox"), "Inbox");
        assert_eq!(n("[12] Team chat"), "Team chat");
        assert_eq!(n("Untitled (2)"), "Untitled");
    }

    #[test]
    fn combined_drifts_reduce_to_the_same_title() {
        assert_eq!(
            n("notes.pdf – Page 2 of 9 — Edited"),
            n("notes.pdf – Page 7 of 9")
        );
    }

    #[test]
    fn meaningful_numbers_stay() {
        assert_eq!(n("Chapter 3"), "Chapter 3");
        assert_eq!(n("week 08 / hw05"), "week 08 / hw05");
        assert_ne!(n("Final Fall 2022.pdf"), n("Final Fall 2024.pdf"));
    }

    #[test]
    fn placeholders_normalize_to_nothing() {
        assert_eq!(n(""), "");
        assert_eq!(n("   "), "");
        assert_eq!(n("Loading…"), "");
    }

    #[test]
    fn whitespace_is_collapsed() {
        assert_eq!(n("  two   spaces  "), "two spaces");
    }
}
