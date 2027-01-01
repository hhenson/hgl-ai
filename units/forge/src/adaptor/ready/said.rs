//! What the author of a Ready wrote, as it stands in the pull request's description:
//! between two comment lines of its own, above the adaptor's marker. The first line has a
//! digest of the words, so a later Ready replaces what the adaptor wrote and nothing else.
use super::{Intent, closing, closing::Scan};
use crate::fact::{digest, exact_commit};
use hgl_ai_kit::redact::redact;
use regex::Regex;
use serde_json::Value;
use std::{ops::Range, sync::LazyLock};

/// How each first line starts, also one from before it had a digest.
const MARK: &str = "<!-- forge-ready";
const BEGIN: &str = "<!-- forge-ready ";
const END: &str = "<!-- /forge-ready -->";
/// The characters of both lines, with the digest and the two line ends.
const LINES: usize = BEGIN.len() + 64 + " -->".len() + END.len() + 2;
/// The most characters of a whole description, as of a review receipt's text. Forgejo states
/// no limit of its own.
const MOST: usize = 60_000;
const CUT: &str = "The rest is left out: it is too long.";

// What roles puts around the author's words (`stamp_ready` of `units/roles/src/note_send.rs`).
// The event has no field for the words alone. Where roles words these otherwise they only
// stand in the description too. So do its formatter diagnostics and merge remarks: nothing
// tells them from a section of the author's under the same heading.
const ABSENT: &str = "The author's text for this head is not at hand.";
const RESULTS: [&str; 2] = [
    "\n\nThe bridge added this result after the author's text above.\n\n",
    "\n\nThe bridge added this result.\n\n",
];
const REMARKS: &str = "\n\nMerge loss check\n";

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
    // Roles saves the headline and the author's text as one, so with a headline this sentence
    // is the author's too.
    let absent = rest.strip_prefix(ABSENT);
    let absent = absent.filter(|_| body["headline"].is_null());
    if absent.is_some_and(|more| more.is_empty() || more.starts_with(REMARKS)) {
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
    let text = match first.starts_with("Family ") && first.contains(", model ") {
        true => below,
        false => text,
    };
    let passed = format!("Release tests passed at this head ({head}).");
    let result = RESULTS
        .iter()
        .find_map(|line| text.rfind(&format!("{line}{passed}")));
    let text = result.map_or(text, |end| &text[..end]);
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

/// The line before the words, with their digest.
fn begin(digest: &str) -> String {
    format!("{BEGIN}{digest} -->")
}

/// A part of a description that is as the adaptor wrote it.
struct Part {
    place: Range<usize>,
    /// It stands outside a code block.
    plain: bool,
}

impl Intent {
    /// Where the line of the adaptor's marker starts, of whichever create. One in a code
    /// block counts only where no other is.
    pub(super) fn marked(&self, body: &str) -> Option<usize> {
        let marker = format!("<!-- forge-task-{}", self.marker);
        let own = |line: &str| {
            let again = line.strip_prefix(&marker)?.strip_suffix(" -->")?;
            let number = |n: &str| n.parse::<usize>().is_ok();
            (again.is_empty() || again.strip_prefix('-').is_some_and(number)).then_some(())
        };
        let (mut scan, mut fenced) = (Scan::default(), None);
        for (place, line) in lines(body) {
            if own(line).is_some() {
                if !scan.fenced() {
                    return Some(place.start);
                }
                fenced = fenced.or(Some(place.start));
            }
            scan.plain(line);
        }
        fenced
    }

    /// Of these words in this task's description: another text has another one.
    fn digest(&self, said: &str) -> String {
        digest(&(&self.marker, said))
    }

    /// The words as they stand in a description between `before` and `after`, which count
    /// too. None: they leave no room for it.
    pub(super) fn part(&self, said: &str, before: &str, after: &str) -> Option<String> {
        let count = |s: &str| s.chars().count();
        let most = MOST.checked_sub(count(before) + count(after) + LINES)?;
        let said = fitted(said, most)?;
        Some(format!("{}\n{said}\n{END}", begin(&self.digest(&said))))
    }

    /// The parts that the adaptor wrote and nobody changed since. What a person wrote
    /// between two such lines has not the digest of the first one.
    fn parts(&self, body: &str) -> Vec<Part> {
        let (mut scan, mut open, mut parts) = (Scan::default(), None, Vec::new());
        for (place, line) in lines(body) {
            if line.starts_with(BEGIN) {
                open = Some((place.clone(), line, !scan.fenced()));
            } else if line == END
                && let Some((first, begins, plain)) = open.take()
            {
                // An edit on the forge's page can have changed the line ends.
                let said = body[first.end..place.start].replace("\r\n", "\n");
                let said = said.strip_prefix('\n').and_then(|s| s.strip_suffix('\n'));
                if said.is_some_and(|said| begins == begin(&self.digest(said))) {
                    let place = first.start..place.end;
                    parts.push(Part { place, plain });
                }
            }
            scan.plain(line);
        }
        parts
    }

    /// The description with these words in place of those of an earlier Ready. None: it has
    /// them, somebody took the marker out, or what else stands there leaves no room.
    pub(super) fn place(&self, body: &str, said: &str) -> Option<String> {
        let marker = self.marked(body)?;
        let above = &body[..marker];
        let parts = self.parts(above);
        let text = |part: &Part| body[part.place.clone()].replace("\r\n", "\n");
        // The new description, and whether these words stand there already.
        let replaced = |earlier: &Part| {
            let (before, after) = (&body[..earlier.place.start], &body[earlier.place.end..]);
            let part = self.part(said, before, after)?;
            let same = text(earlier) == part;
            Some((format!("{before}{part}{after}"), same))
        };
        let last = parts.last();
        let beside = last.filter(|part| above[part.place.end..].trim().is_empty());
        // A Ready that is tried again adds no second part.
        if beside.and_then(replaced).is_some_and(|(_, same)| same) {
            return None;
        }
        let mut plain = parts.iter().filter(|part| part.plain);
        let earlier = match (plain.next(), plain.next()) {
            (Some(one), None) => Some(one),
            // Where somebody left a code block open above, the adaptor's own part is in it.
            // Of a part and its copy nothing tells which one is the adaptor's.
            _ => beside.filter(|own| parts.iter().filter(|p| text(p) == text(own)).count() == 1),
        };
        if let Some(earlier) = earlier {
            return replaced(earlier).and_then(|(body, same)| (!same).then_some(body));
        }
        let after = format!("\n\n{}", &body[marker..]);
        let part = self.part(said, above, &after)?;
        if lines(above).any(|(_, line)| line.starts_with(MARK) || line == END) {
            tracing::warn!(
                repo = %self.repository,
                issue = self.issue,
                "no known part of an earlier Ready: the words are added above the marker"
            );
        }
        Some(format!("{above}{part}{after}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const MARKER: &str = "<!-- forge-task-m -->";
    const SAMPLE: &str = "<!-- forge-ready -->\nA sample.\n<!-- /forge-ready -->";

    fn intent() -> Intent {
        let claim = json!({
            "repository": "Owner/demo", "issue": 12, "branch": "tasks/demo-12",
            "base": "main", "writer_id": 1, "marker": "m", "pr": 40
        });
        serde_json::from_value(claim).unwrap()
    }

    /// A description with `above` between its closing line and the marker.
    fn page(above: &str) -> String {
        format!("Closes #12\n\n{above}\n\n{MARKER}\n\nBelow.")
    }

    fn part(said: &str) -> String {
        intent().part(said, "", "").unwrap()
    }

    #[test]
    fn an_example_that_a_person_wrote_is_never_replaced() {
        let (one, two) = (part("One."), part("Two."));
        for sample in [
            SAMPLE.to_owned(),
            format!("```md\n{SAMPLE}\n```"),
            format!("~~~\n{SAMPLE}\n~~~"),
            // A copy of the real part.
            format!("```md\n{one}\n```"),
            // The real first line above other words.
            one.replace("One.", "Mine."),
        ] {
            for (above, expected) in [
                (format!("{one}\n\n{sample}"), format!("{two}\n\n{sample}")),
                (format!("{sample}\n\n{one}"), format!("{sample}\n\n{two}")),
            ] {
                for ends in ["\n", "\r\n"] {
                    let body = page(&above).replace('\n', ends);
                    let placed = intent().place(&body, "Two.").unwrap();
                    assert_eq!(placed.replace("\r\n", "\n"), page(&expected));
                    assert_eq!(intent().place(&placed, "Two."), None, "{body}");
                    assert_eq!(intent().place(&body, "One."), None, "{body}");
                }
            }
        }
    }

    #[test]
    fn beside_a_code_block_that_is_left_open_the_words_are_replaced_in_place() {
        let (one, two) = (part("One."), part("Two."));
        for above in [
            format!("{one}\n\n```md\n{SAMPLE}"),
            format!("```md\n{SAMPLE}\n\n{one}"),
            format!("```md\nOpen.\n\n{one}"),
        ] {
            for ends in ["\n", "\r\n"] {
                let body = page(&above).replace('\n', ends);
                let placed = intent().place(&body, "Two.").unwrap();
                let expected = page(&above.replace(&one, &two));
                assert_eq!(placed.replace("\r\n", "\n"), expected);
                assert_eq!(intent().place(&placed, "Two."), None);
            }
        }
    }

    #[test]
    fn where_no_part_is_known_the_words_are_added_once() {
        let (one, two, three) = (part("One."), part("Two."), part("Three."));
        for above in [
            // From before the digest, or a person's.
            SAMPLE.to_owned(),
            format!("```md\n{one}\n```"),
            one.replace("One.", "One, by hand."),
            format!("{one}\n\nAgain:\n\n{one}"),
            format!("{one}\n\n{one}\n\n```md\nOpen."),
            // Of another task.
            one.replace(&intent().digest("One."), &digest(&("other", "One."))),
        ] {
            let added = intent().place(&page(&above), "Two.").unwrap();
            assert_eq!(added, page(&format!("{above}\n\n{two}")));
            assert_eq!(intent().place(&added, "Two."), None);
            let next = intent().place(&added, "Three.").unwrap();
            assert_eq!(next, page(&format!("{above}\n\n{three}")));
        }
    }

    #[test]
    fn a_copy_of_the_whole_description_in_a_code_block_stays() {
        let (one, two) = (part("One."), part("Two."));
        let copy = format!("```md\n{}\n```", page(&one));
        let placed = intent().place(&page(&format!("{copy}\n\n{one}")), "Two.");
        assert_eq!(placed, Some(page(&format!("{copy}\n\n{two}"))));
    }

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
        let list = "- #41 done.\n\n- #43 too.";
        for (text, kept) in [
            (format!("{MODEL}\n\n{list}"), Some(list)),
            (
                format!("{MODEL}\n\n{list}{after}\n\nTree b.{remarks}"),
                Some(list),
            ),
            (format!("{MODEL}\n\n{list}{after}"), Some(list)),
            (
                format!("{MODEL}\n\n{list}\n\nCloses #41\nPart of #12\n"),
                Some(list),
            ),
            (format!("{MODEL}\n\n{ABSENT}{alone}"), None),
            (format!("{MODEL}\n\n{ABSENT}{remarks}"), None),
            (MODEL.to_owned(), None),
            (String::new(), None),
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
            ABSENT.to_owned(),
            format!("{ABSENT}{REMARKS}check incomplete: a\n\nMore."),
            format!("One.{REMARKS}check incomplete: the replay needs another pass."),
            format!("One.{REMARKS}None.\n\nMore."),
            "One.\n\nTurn-end formatter diagnostics\nrustfmt skipped generated files.".to_owned(),
            "Family names, model numbers.\n\nMore.".to_owned(),
        ] {
            let text = format!("{headline}\n\n{MODEL}\n\n{words}");
            let kept = format!("{headline}\n\n{words}");
            assert_eq!(said(Some(headline), &text), Some(kept));
        }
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
        let part = |said: &str, before: &str, after: &str| intent().part(said, before, after);
        let said = vec!["A line of it."; 6000].join("\n\n");
        for around in [0, 30_000] {
            let before = "b".repeat(around);
            let whole = format!("{before}{}after", part(&said, &before, "after").unwrap());
            let count = whole.chars().count();
            assert!((MOST - 20..=MOST).contains(&count), "{count}");
            assert!(whole.contains(&format!("of it.\n\n{CUT}\n{END}")));
        }
        for taken in [MOST, MOST + 9, MOST - CUT.len() - LINES + 1] {
            assert_eq!(part(&said, &"b".repeat(taken), ""), None);
        }
        let least = MOST - CUT.len() - LINES;
        assert!(part(&said, &"b".repeat(least), "").is_some());
    }
}
