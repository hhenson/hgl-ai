//! What the author of a Ready wrote, as it stands in the pull request's description:
//! between two comment lines of its own, above the adaptor's marker. A later Ready replaces
//! that part alone.
use super::{Intent, closing, closing::Scan};
use crate::fact::exact_commit;
use hgl_ai_kit::redact::redact;
use regex::Regex;
use serde_json::Value;
use std::{ops::Range, sync::LazyLock};

const BEGIN: &str = "<!-- forge-ready -->";
const END: &str = "<!-- /forge-ready -->";
/// The most characters of a whole description, as of a review receipt's text. Forgejo states
/// no limit of its own.
const MOST: usize = 60_000;
const CUT: &str = "The rest is left out: it is too long.";

// What roles puts around the author's words (`stamp_ready` of `units/roles/src/note_send.rs`,
// `send_ready` and `with_merge_remarks` of its `turn.rs`). The event has no field for the
// words alone. Where roles words these otherwise they only stand in the description too.
const ABSENT: &str = "The author's text for this head is not at hand.";
const RESULTS: [&str; 2] = [
    "\n\nThe bridge added this result after the author's text above.\n\n",
    "\n\nThe bridge added this result.\n\n",
];
const REMARKS: &str = "\n\nMerge loss check\n";
const FORMATTER: &str = "\n\nTurn-end formatter diagnostics\n";

/// Each line below those two headings, as roles writes them. Under any other line the heading
/// is the author's.
static REMARK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:check incomplete: |Further merge loss remarks omitted\.$",
        r"|(?:the uncommitted merge of main|merge) [0-9a-f]{40}[ ,])"
    ))
    .expect("remark pattern")
});
static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("^rustfmt (?:skipped[: ]|stopped by |kept an original )")
        .expect("diagnostic pattern")
});

/// A word right before the name of an issue. The forge's settings say which of them close
/// or reopen it, so each counts.
static ACTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(\p{L})([*_~`]*:?[*_~`]*\s+",
        r"\S*?(?:[#!][0-9]|/(?:issues|pulls)/[0-9]))"
    ))
    .expect("action pattern")
});
static MENTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|[^A-Za-z0-9])@([A-Za-z0-9_-])").expect("mention pattern"));

/// The author's words of an implementor's Ready. None: it has none at this head.
pub(super) fn of(body: &Value, head: &str, issue: u64) -> Option<String> {
    let text = body["text"].as_str()?;
    // The bridge gives the text again under the head that it made of a merge. The result
    // in it is of the head in its first line.
    let first = text.lines().next().unwrap_or_default();
    let stated = first.rsplit_once(" at ").map(|(_, head)| head);
    let stated = stated.map(|head| head.trim_end().trim_end_matches('.'));
    let head = stated.filter(|head| exact_commit(head)).unwrap_or(head);
    let text = closing::undirected(text, issue);
    let text = text.trim_start_matches('\n');
    let headline = body["headline"].as_str().unwrap_or_default();
    let below = text.strip_prefix(headline);
    let (headline, rest) = match below.filter(|s| s.is_empty() || s.starts_with("\n\n")) {
        Some(rest) => (headline, rest.trim_start_matches('\n')),
        None => ("", text),
    };
    let rest = authored(rest, head);
    if rest == ABSENT {
        return None;
    }
    let parts = [headline, rest].into_iter().filter(|s| !s.is_empty());
    // Masked before it is cut: a part of a secret has no shape.
    let text = inert(&redact(&parts.collect::<Vec<_>>().join("\n\n")));
    let text = text.trim_matches('\n').trim_end();
    if text.is_empty() {
        return None;
    }
    // The queue keeps it, and a document has a limit.
    fitted(text, MOST)
}

/// `text`, which follows the headline, without what roles puts around the author's words.
fn authored<'a>(text: &'a str, head: &str) -> &'a str {
    let (first, below) = text.split_once("\n\n").unwrap_or((text, ""));
    let mut text = match first.starts_with("Family ") && first.contains(", model ") {
        true => below,
        false => text,
    };
    let passed = format!("Release tests passed at this head ({head}).");
    let result = RESULTS
        .iter()
        .find_map(|line| text.rfind(&format!("{line}{passed}")));
    if let Some(end) = result {
        text = &text[..end];
    }
    for (line, shape) in [(REMARKS, &REMARK), (FORMATTER, &DIAGNOSTIC)] {
        // The first line of the Ready stood above a heading that has nothing else before it.
        let (end, from) = match text.rfind(line) {
            Some(at) => (at, at + line.len()),
            None if text.starts_with(&line[2..]) => (0, line.len() - 2),
            None => continue,
        };
        let below = text[from..].trim_end();
        if !below.is_empty() && below.lines().all(|line| shape.is_match(line)) {
            text = &text[..end];
        }
    }
    text.trim_matches('\n').trim_end()
}

/// It closes nothing, mentions nobody and hides nothing. A space of no width parts the
/// words, so they are shown as they were written, in a code block too.
fn inert(text: &str) -> String {
    let keep = |c: &char| !c.is_control() || matches!(c, '\n' | '\t');
    let text: String = text.chars().filter(keep).collect();
    let text = text.replace("<!--", "<\u{200b}!--");
    let text = ACTION.replace_all(&text, "${1}\u{200b}${2}");
    MENTION.replace_all(&text, "${1}@\u{200b}${2}").into_owned()
}

/// At most `most` characters of it, in whole paragraphs, with the line that says that it is
/// cut. That line alone stands there if no paragraph fits. None: not even that line does.
fn fitted(text: &str, most: usize) -> Option<String> {
    let whole = closed(text);
    if whole.chars().count() <= most {
        return Some(whole);
    }
    let least = CUT.chars().count();
    if most < least {
        return None;
    }
    let room = most.saturating_sub(least + 2);
    let end = text
        .char_indices()
        .nth(room)
        .map_or(text.len(), |(at, _)| at);
    // A paragraph can end right there.
    let reach = text.get(..end + 2).unwrap_or(&text[..end]);
    let ends = reach.rmatch_indices("\n\n");
    let mut shown = ends.map(|(at, _)| closed(text[..at].trim_end()));
    let shown = shown.find(|shown| shown.chars().count() <= room);
    Some(shown.map_or_else(|| CUT.to_owned(), |shown| format!("{shown}\n\n{CUT}")))
}

/// A code block that is open at the end is closed, or it would hold what follows.
fn closed(text: &str) -> String {
    let mut scan = Scan::default();
    for line in text.lines() {
        scan.plain(line);
    }
    match scan.close() {
        Some(close) => format!("{text}\n{close}"),
        None => text.to_owned(),
    }
}

/// As it stands in a description between `before` and `after`, which count too.
/// None: they leave no room for it.
pub(super) fn part(said: &str, before: &str, after: &str) -> Option<String> {
    let count = |s: &str| s.chars().count();
    let around = count(before) + count(after) + count(BEGIN) + count(END) + 2;
    let said = fitted(said, MOST.checked_sub(around)?)?;
    Some(format!("{BEGIN}\n{said}\n{END}"))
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
    /// them, somebody took the marker out, or what else stands there leaves no room.
    pub(super) fn place(&self, body: &str, said: &str) -> Option<String> {
        let marker = self.marked(body)?;
        let Some(earlier) = earlier(&body[..marker]) else {
            let (before, after) = (&body[..marker], format!("\n\n{}", &body[marker..]));
            return Some(format!("{before}{}{after}", part(said, before, &after)?));
        };
        let (before, after) = (&body[..earlier.start], &body[earlier.end..]);
        let part = part(said, before, after)?;
        // An edit on the forge's page can have changed the line ends.
        if body[earlier].replace("\r\n", "\n") == part {
            return None;
        }
        Some(format!("{before}{part}{after}"))
    }
}

/// The part of an earlier Ready: the last one that has both its lines, with neither of them
/// between. Where a person took out one line, what is there is theirs from then on.
fn earlier(body: &str) -> Option<Range<usize>> {
    let (mut begin, mut found) = (None, None);
    for (place, line) in lines(body) {
        if line == BEGIN {
            begin = Some(place.start);
        } else if line == END
            && let Some(start) = begin.take()
        {
            found = Some(start..place.end);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const MODEL: &str = "Family claude, model claude-opus-5-6. ";

    fn said(headline: Option<&str>, text: &str) -> Option<String> {
        let text = format!("[claude] Ready for task demo#12 at {HEAD}\n\n{text}");
        let mut body = json!({"text":text});
        if let Some(headline) = headline {
            body["headline"] = json!(headline);
        }
        of(&body, HEAD, 12)
    }

    #[test]
    fn only_the_authors_words_are_kept() {
        let after = format!("{}Release tests passed at this head ({HEAD}).", RESULTS[0]);
        let alone = format!("{}Release tests passed at this head ({HEAD}).", RESULTS[1]);
        let remarks = format!("{REMARKS}check incomplete: a\nmerge {HEAD} skipped: b");
        let errors = format!("{FORMATTER}rustfmt skipped a.rs: b\nrustfmt stopped by c");
        let list = "- #41 done.\n\n- #43 too.";
        for (text, kept) in [
            (format!("{MODEL}\n\n{list}"), Some(list)),
            (
                format!("{MODEL}\n\n{list}{after}\n\nTree b.{remarks}"),
                Some(list),
            ),
            (format!("{MODEL}\n\n{list}{errors}{after}"), Some(list)),
            (format!("{MODEL}\n\n{list}{errors}{remarks}"), Some(list)),
            (
                format!("{MODEL}\n\n{list}\n\nCloses #41\nPart of #12\n"),
                Some(list),
            ),
            (format!("{MODEL}\n\n{ABSENT}{alone}"), None),
            (format!("{MODEL}\n\n{ABSENT}{remarks}"), None),
            (MODEL.to_owned(), None),
            (String::new(), None),
            (remarks[2..].to_owned(), None),
            (errors[2..].to_owned(), None),
        ] {
            assert_eq!(said(None, &text).as_deref(), kept, "{text}");
        }
    }

    #[test]
    fn words_like_those_of_roles_stay_the_authors() {
        let headline = "Family plans, model cars and more.";
        for words in [
            "The bridge added this result to the page.\n\nMore.".to_owned(),
            format!("One.{}By hand.\n\nMore.", RESULTS[0]),
            format!("It no longer says so: {ABSENT}"),
            format!("One.{REMARKS}None.\n\nMore."),
            format!("One.{REMARKS}It found none."),
            format!("One.{REMARKS}check incomplete: a\nI ran it again."),
            format!("One.{FORMATTER}There are none.\n\nMore."),
            format!("One.{FORMATTER}rustfmt is not in this turn."),
            "Family names, model numbers.\n\nMore.".to_owned(),
        ] {
            let text = format!("{headline}\n\n{MODEL}\n\n{words}");
            let kept = format!("{headline}\n\n{words}");
            assert_eq!(said(Some(headline), &text), Some(kept));
        }
        let text = format!("{headline}\n\n{MODEL}\n\n{ABSENT}");
        assert_eq!(said(Some(headline), &text), None);
    }

    #[test]
    fn the_result_is_known_under_the_head_that_the_bridge_gives_it_again() {
        let result = format!("{}Release tests passed at this head ({HEAD}).", RESULTS[0]);
        let text = format!("[claude] Ready: demo#40 at {HEAD}\n\n{MODEL}\n\nDone.{result}");
        let other = "b".repeat(40);
        let said = of(&json!({"text":text}), &other, 12);
        assert_eq!(said.as_deref(), Some("Done."));
    }

    #[test]
    fn what_the_queue_keeps_is_bounded() {
        // Each of them grows by a space of three bytes.
        let text = format!("{MODEL}\n\n{}", "a #1 @b\n\n".repeat(100_000));
        let said = said(None, &text).unwrap();
        assert!(said.chars().count() <= MOST);
        assert!(said.ends_with(CUT));
    }

    #[test]
    fn no_word_of_the_forges_settings_acts_on_an_issue() {
        for (text, apart) in [
            ("Erledigt #3", "Erledigt| #3"),
            (
                "schlie\u{df}t: owner/words#3",
                "schlie\u{df}t|: owner/words#3",
            ),
            (
                "Done https://forge.example/o/r/issues/3",
                "Done| https://forge.example/o/r/issues/3",
            ),
            ("Done !3, (#4) and **#5**", "Done| !3, (#4) and| **#5**"),
            (
                "#3 is done. See https://forge.example/",
                "#3 is done. See https://forge.example/",
            ),
        ] {
            assert_eq!(inert(text), apart.replace('|', "\u{200b}"));
        }
    }

    /// `integration/live/receiver/words.rs` gives the same page to a real Forgejo.
    #[test]
    fn the_words_close_nothing_and_mention_nobody() {
        let text = "Yes, @writer. Fixes #3\n\n(@writer) **Closes**: #3, resolves owner/words#3\n\n\
                    Closes the gap in #3, for a@writer.example.\n\n<!-- fixes #3 -->\n\n\
                    ```text\n@writer closes #3";
        let said = closed(&said(None, text).unwrap());
        let shown = include_str!("../../../tests/fixtures/ready.md");
        assert_eq!(format!("{said}\n"), shown);
        // Only what nobody sees was added, and the end of the open block.
        assert_eq!(said.replace('\u{200b}', ""), format!("{text}\n```"));
        assert!(said.contains("Closes the gap in\u{200b} #3, for a@writer.example."));
    }

    #[test]
    fn a_long_text_is_cut_at_a_paragraph() {
        let cut = CUT.len() + 2;
        let cut_to = |text: &str, most| fitted(text, most).unwrap();
        assert_eq!(fitted(&"b".repeat(CUT.len()), CUT.len() - 1), None);
        assert_eq!(cut_to("One.\n\nTwo.", 10), "One.\n\nTwo.");
        let long = "Two. ".repeat(20);
        let text = format!("\u{e9}ne.\n\n{long}\n\nThree.");
        assert_eq!(cut_to(&text, 4 + cut), format!("\u{e9}ne.\n\n{CUT}"));
        assert_eq!(cut_to(&text, 3 + cut), CUT);
        assert_eq!(cut_to(&long, 60), CUT);
        // The end of the code block counts too.
        let text = format!("- One:\n\n  ~~~~sh\n  a\n\n  b{long}\n  ~~~~");
        let shown = "- One:\n\n  ~~~~sh\n  a\n  ~~~~";
        assert_eq!(
            cut_to(&text, shown.len() + cut),
            format!("{shown}\n\n{CUT}")
        );
        assert_eq!(
            cut_to(&text, shown.len() + cut - 1),
            format!("- One:\n\n{CUT}")
        );
        // A code span is no open block.
        assert_eq!(cut_to("```a``` is one.", 99), "```a``` is one.");
    }

    #[test]
    fn what_stands_around_the_words_counts_for_the_limit() {
        let said = vec!["A line of it."; 6000].join("\n\n");
        for around in [0, 30_000] {
            let before = "b".repeat(around);
            let whole = format!("{before}{}after", part(&said, &before, "after").unwrap());
            let count = whole.chars().count();
            assert!((MOST - 20..=MOST).contains(&count), "{count}");
            assert!(whole.contains(&format!("of it.\n\n{CUT}\n{END}")));
        }
        for taken in [
            MOST,
            MOST + 9,
            MOST - CUT.len() - BEGIN.len() - END.len() - 1,
        ] {
            assert_eq!(part(&said, &"b".repeat(taken), ""), None);
        }
        let least = MOST - CUT.len() - BEGIN.len() - END.len() - 2;
        assert!(part(&said, &"b".repeat(least), "").is_some());
    }
}
