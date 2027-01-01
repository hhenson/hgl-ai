//! What the author of a Ready wrote, as it stands in the pull request's description:
//! between two comment lines of its own, above the adaptor's marker. A later Ready replaces
//! that part alone.
use super::{Intent, closing, closing::Scan};
use hgl_ai_kit::redact::redact;
use regex::Regex;
use std::{ops::Range, sync::LazyLock};

const BEGIN: &str = "<!-- forge-ready -->";
const END: &str = "<!-- /forge-ready -->";
/// The most characters of it, as in a review receipt.
const MOST: usize = 60_000;
const CUT: &str = "The rest is left out: it is too long.";

/// What `units/roles/src/note_send.rs` (`stamp_ready`) puts around the author's words. Where
/// roles words it otherwise it only stands in the description too.
const RESULT: &str = "\n\nThe bridge added this result";
const ABSENT: &str = "The author's text for this head is not at hand.";

/// A word that closes or reopens the issue named after it.
static CLOSING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(close[sd]?|fix(?:e[sd])?|resolve[sd]?|reopen(?:s|ed)?)",
        r"([*_~`]*:?[*_~`]*\s+\S*?(?:[#!][0-9]|://))"
    ))
    .expect("closing pattern")
});
static MENTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|[^A-Za-z0-9])@([A-Za-z0-9_-])").expect("mention pattern"));

/// The author's words of a Ready's text. None: it has none, as that of a pin updater.
pub(super) fn of(text: &str, issue: u64) -> Option<String> {
    let text = closing::undirected(text, issue);
    let text = match text.rfind(RESULT) {
        Some(end) => &text[..end],
        None => &text,
    };
    if text.trim_end().ends_with(ABSENT) {
        return None;
    }
    // The headline can stand before the line on the model.
    let model = |part: &&str| !(part.starts_with("Family ") && part.contains(", model "));
    let mut parts = text.trim_start_matches('\n').splitn(3, "\n\n");
    let opening = parts.by_ref().take(2).filter(model).collect::<Vec<_>>();
    let text = opening.into_iter().chain(parts).collect::<Vec<_>>();
    // Masked before it is cut: a part of a secret has no shape.
    let text = inert(&redact(&text.join("\n\n")));
    let text = text.trim_matches('\n').trim_end();
    (!text.trim().is_empty()).then(|| fitted(text, MOST))
}

/// It closes nothing, mentions nobody and hides nothing. A space of no width parts the
/// words, so they are shown as they were written, in a code block too.
fn inert(text: &str) -> String {
    let keep = |c: &char| !c.is_control() || matches!(c, '\n' | '\t');
    let text: String = text.chars().filter(keep).collect();
    let text = text.replace("<!--", "<\u{200b}!--");
    let text = CLOSING.replace_all(&text, "${1}\u{200b}${2}");
    MENTION.replace_all(&text, "${1}@\u{200b}${2}").into_owned()
}

/// At most `most` characters of it, in whole paragraphs where it has any. A code block that
/// is open at the end is closed, or it would hold what follows.
fn fitted(text: &str, most: usize) -> String {
    let end = text.char_indices().nth(most).map(|(end, _)| end);
    let shown = end.map_or(text, |end| {
        let head = &text[..end];
        head.rfind("\n\n").map_or(head, |at| &head[..at]).trim_end()
    });
    let mut scan = Scan::default();
    for line in shown.lines() {
        scan.plain(line);
    }
    let mut fitted = shown.to_owned();
    if let Some(close) = scan.close() {
        fitted += &format!("\n{close}");
    }
    if end.is_some() {
        fitted += &format!("\n\n{CUT}");
    }
    fitted
}

/// As it stands in the description.
pub(super) fn part(said: &str) -> String {
    format!("{BEGIN}\n{said}\n{END}")
}

/// The place of each line of `body`, without its end.
fn lines(body: &str) -> impl Iterator<Item = (Range<usize>, &str)> {
    let mut at = 0;
    body.split_inclusive('\n').map(move |line| {
        let start = at;
        at += line.len();
        let line = line.trim_end_matches(['\r', '\n']);
        (start..start + line.len(), line)
    })
}

impl Intent {
    /// Where the line of the adaptor's marker starts, of whichever create.
    pub(super) fn marked(&self, body: &str) -> Option<usize> {
        let marker = format!("<!-- forge-task-{}", self.marker);
        let own = |line: &str| {
            let again = line.strip_prefix(&marker)?.strip_suffix(" -->")?;
            let number = |n: &str| n.parse::<usize>().is_ok();
            (again.is_empty() || again.strip_prefix('-').is_some_and(number)).then_some(())
        };
        let mut lines = lines(body);
        lines.find_map(|(place, line)| own(line).map(|()| place.start))
    }

    /// The description with these words in place of those of an earlier Ready. None: it has
    /// them, or somebody took the marker out.
    pub(super) fn place(&self, body: &str, said: &str) -> Option<String> {
        let marker = self.marked(body)?;
        let part = part(said);
        let mut lines = lines(&body[..marker]);
        let begin = lines.find(|(_, line)| *line == BEGIN);
        let end = lines.find(|(_, line)| *line == END);
        let Some(((begin, _), (end, _))) = begin.zip(end) else {
            return Some(format!("{}{part}\n\n{}", &body[..marker], &body[marker..]));
        };
        let earlier = begin.start..end.end;
        // An edit on the forge's page can have changed the line ends.
        if body[earlier.clone()].replace("\r\n", "\n") == part {
            return None;
        }
        Some(format!(
            "{}{part}{}",
            &body[..earlier.start],
            &body[earlier.end..]
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "[claude] Ready for task demo#12 at abc";

    #[test]
    fn only_the_authors_words_are_kept() {
        let model = "Family claude, model claude-opus-5-6. ";
        let result =
            "The bridge added this result after the author's text above.\n\nRelease tests passed.";
        for (text, said) in [
            (
                format!(
                    "{FIRST}\n\nIt is faster.\n\n{model}\n\n- #41 done.\n\n- #43 too.\n\n{result}"
                ),
                Some("It is faster.\n\n- #41 done.\n\n- #43 too."),
            ),
            (format!("{FIRST}\n\n{model}\n\nDone."), Some("Done.")),
            (
                format!("{FIRST}\n\nOne.\n\nTwo.\n\nThree."),
                Some("One.\n\nTwo.\n\nThree."),
            ),
            (
                format!("{FIRST}\n\nDone.\n\nCloses #41\nPart of #12\n"),
                Some("Done."),
            ),
            (
                format!(
                    "{FIRST}\n\n{model}\n\n{ABSENT}\n\nThe bridge added this result.\n\nPassed."
                ),
                None,
            ),
            (format!("{FIRST}\n\n{model}"), None),
            (format!("{FIRST}."), None),
        ] {
            assert_eq!(of(&text, 12).as_deref(), said, "{text}");
        }
    }

    /// `integration/live/receiver/words.rs` gives the same page to a real Forgejo.
    #[test]
    fn the_words_close_nothing_and_mention_nobody() {
        let text = "Yes, @writer. Fixes #3\n\n(@writer) **Closes**: #3, resolves owner/words#3\n\n\
                    Closes the gap in #3, for a@writer.example.\n\n<!-- fixes #3 -->\n\n\
                    ```text\n@writer closes #3";
        let said = of(&format!("{FIRST}\n\n{text}"), 12).unwrap();
        let shown = include_str!("../../../tests/fixtures/ready.md");
        assert_eq!(format!("{said}\n"), shown);
        // Only what nobody sees was added, and the end of the open block.
        assert_eq!(said.replace('\u{200b}', ""), format!("{text}\n```"));
        assert!(said.contains("Closes the gap in #3, for a@writer.example."));
    }

    #[test]
    fn a_long_text_is_cut_at_a_paragraph() {
        assert_eq!(fitted("One.\n\nTwo.", 10), "One.\n\nTwo.");
        assert_eq!(fitted("One.\n\nTwo.", 9), format!("One.\n\n{CUT}"));
        assert_eq!(fitted("éééé", 2), format!("éé\n\n{CUT}"));
        assert_eq!(
            fitted("- One:\n\n  ~~~~sh\n  a\n\n  b\n  ~~~~", 24),
            format!("- One:\n\n  ~~~~sh\n  a\n  ~~~~\n\n{CUT}")
        );
        // A code span is no open block.
        assert_eq!(fitted("```a``` is one.", 99), "```a``` is one.");
    }
}
