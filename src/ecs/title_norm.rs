//! Window titles with their volatile parts removed, so "the same window"
//! can be recognised again after a restart or a refresh.
//!
//! A window's title drifts while the window stays the same: a document gains
//! an unsaved marker, a PDF reader appends " - Page 3 of 9", a mail client
//! prefixes an unread count, a download manager appends "(2)". Comparing raw
//! titles would call each of those a different window. [`normalize_title`]
//! strips those parts and collapses whitespace; what is left is the part of
//! the title that names the thing. An empty result means the title carries
//! no identity (the window was untitled, or its title was all volatile), and
//! callers must not treat it as one.
//!
//! Shared by the float memory ([`crate::config::sticky_float`]) and any other
//! place that matches a live window against a remembered one.

use std::sync::LazyLock;

use regex::Regex;

/// A leading unread/notification counter: "(3) Inbox".
static LEADING_COUNT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*[\(\[]\d+\+?[\)\]]\s*").expect("constant pattern"));

/// Markers an app puts in front of or behind a title while a document is dirty.
static MARKERS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[\s\u{2022}\u{25CF}\u{2217}\*]+|[\s\u{2022}\u{25CF}\u{2217}\*]+$")
        .expect("constant pattern")
});

/// Trailing state words: " - Edited", " — Modified", " (Unsaved)", " Edited".
static TRAILING_STATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\s*[-\u{2013}\u{2014}]\s*|\s+|\s*[\(\[])(?:edited|modified|unsaved|saving\u{2026}?)[\)\]]?\s*$")
        .expect("constant pattern")
});

/// Trailing position counters: " - Page 3 of 9", " – 3 of 9", " (2)", " [12]".
static TRAILING_COUNTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\s*[-\u{2013}\u{2014}]\s*(?:page\s+)?\d+\s+of\s+\d+|\s+page\s+\d+(?:\s+of\s+\d+)?|\s*[\(\[]\d+[\)\]])\s*$",
    )
    .expect("constant pattern")
});

/// `title` with volatile parts removed and whitespace collapsed.
///
/// `bundle_id` is part of the signature so a per-app rule can be added
/// without changing callers (some apps put their own name in every title);
/// no app needs one yet.
#[must_use]
pub(crate) fn normalize_title(_bundle_id: &str, title: &str) -> String {
    let mut current = title.trim().to_owned();
    // Each pass can expose another layer ("Notes - Edited (2)"), so repeat
    // until nothing more comes off. Titles are short; the bound is a guard.
    for _ in 0..8 {
        let before = current.clone();
        current = LEADING_COUNT.replace(&current, "").into_owned();
        current = MARKERS.replace_all(&current, "").into_owned();
        current = TRAILING_STATE.replace(&current, "").into_owned();
        current = TRAILING_COUNTER.replace(&current, "").into_owned();
        if current == before {
            break;
        }
    }
    current.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::normalize_title;

    fn n(title: &str) -> String {
        normalize_title("com.example.app", title)
    }

    #[test]
    fn plain_titles_are_unchanged() {
        assert_eq!(n("Quarterly plan"), "Quarterly plan");
        assert_eq!(n("  Quarterly   plan "), "Quarterly plan");
    }

    #[test]
    fn page_counters_are_stripped() {
        assert_eq!(n("Report.pdf - Page 3 of 9"), "Report.pdf");
        assert_eq!(n("Report.pdf \u{2013} Page 12 of 90"), "Report.pdf");
        assert_eq!(n("Report.pdf \u{2014} 3 of 9"), "Report.pdf");
        assert_eq!(n("Report.pdf Page 3"), "Report.pdf");
    }

    #[test]
    fn unsaved_markers_are_stripped() {
        assert_eq!(n("Draft - Edited"), "Draft");
        assert_eq!(n("Draft \u{2014} Edited"), "Draft");
        assert_eq!(n("Draft (Unsaved)"), "Draft");
        assert_eq!(n("\u{2022} Draft"), "Draft");
        assert_eq!(n("Draft *"), "Draft");
        assert_eq!(n("*Draft"), "Draft");
    }

    #[test]
    fn counters_are_stripped() {
        assert_eq!(n("(3) Inbox"), "Inbox");
        assert_eq!(n("Downloads (2)"), "Downloads");
        assert_eq!(n("Downloads [12]"), "Downloads");
    }

    #[test]
    fn layers_come_off_together() {
        assert_eq!(n("(2) Notes - Edited (4)"), "Notes");
        assert_eq!(
            n("\u{2022} Report.pdf - Page 3 of 9 - Edited"),
            "Report.pdf"
        );
    }

    #[test]
    fn volatile_only_titles_are_empty() {
        assert_eq!(n(""), "");
        assert_eq!(n("   "), "");
        assert_eq!(n("(3)"), "");
        assert_eq!(n("\u{2022}"), "");
    }

    #[test]
    fn real_words_survive() {
        assert_eq!(n("Edited by hand"), "Edited by hand");
        assert_eq!(n("Page layout"), "Page layout");
        assert_eq!(n("Chapter 3 of the book"), "Chapter 3 of the book");
    }
}
