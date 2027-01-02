//! What the author of a Ready wrote, as it stands in the pull request's description:
//! between two comment lines of its own, above the adaptor's marker. The first line has a
//! number and a digest of the words, so a later Ready replaces the newest part that the
//! adaptor wrote and nothing else.
use super::{Intent, closing, closing::Scan};
use crate::fact::{digest, exact_commit};
use hgl_ai_kit::redact::redact;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{ops::Range, sync::LazyLock};

/// How each first line starts, also one from before it had a digest.
const MARK: &str = "<!-- forge-ready";
const BEGIN: &str = "<!-- forge-ready ";
const END: &str = "<!-- /forge-ready -->";
/// The number of the part in a create.
pub(super) const FIRST: u64 = 1;
/// The characters of both lines without the number, with the digest and the two line ends.
const LINES: usize = BEGIN.len() + " ".len() + 64 + " -->".len() + END.len() + 2;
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

/// The line before the words, with their number and digest.
fn begin(number: u64, digest: &str) -> String {
    format!("{BEGIN}{number} {digest} -->")
}

/// Which part the adaptor wrote last. The claim keeps it: somebody can change or take out
/// each part.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Numbers {
    /// The highest number that was given to a part, also if its edit failed. 0: none was.
    last: u64,
    /// The digest of all that stood before and after it, without the adaptor's closing
    /// lines. If that is another now, the part that is there can be a copy, and what
    /// somebody made of the last one is in the rest.
    #[serde(default)]
    around: String,
}

impl Numbers {
    pub(super) fn none(&self) -> bool {
        self.last == 0
    }
}

/// A description with the words of a Ready in it, before it is written.
#[derive(Debug, PartialEq)]
pub(super) struct Placed {
    pub(super) body: String,
    pub(super) numbers: Numbers,
    /// They are added though an earlier Ready's can be there.
    unknown: bool,
}

impl Intent {
    /// Whether this line is the adaptor's marker, of whichever create.
    fn marks(&self, line: &str) -> bool {
        let marker = format!("<!-- forge-task-{}", self.marker);
        let again = line.strip_prefix(&marker);
        let number = |n: &str| n.parse::<usize>().is_ok();
        again
            .and_then(|again| again.strip_suffix(" -->"))
            .is_some_and(|n| n.is_empty() || n.strip_prefix('-').is_some_and(number))
    }

    /// Whether the marker stands there at all, in a code block too.
    fn named(&self, body: &str) -> bool {
        lines(body).any(|(_, line)| self.marks(line))
    }

    /// Where the line of the marker starts. One in a code block can be an example.
    pub(super) fn marked(&self, body: &str) -> Option<usize> {
        let mut scan = Scan::default();
        let mut lines = lines(body);
        let found = lines.find(|(_, line)| {
            let plain = !scan.fenced();
            scan.plain(line);
            plain && self.marks(line)
        });
        found.map(|(place, _)| place.start)
    }

    /// Of these words under this number in this task's description alone.
    fn digest(&self, number: u64, said: &str) -> String {
        digest(&(&self.marker, number, said))
    }

    /// The words as they stand in a description between `before` and `after`, which count
    /// too. None: they leave no room for it.
    pub(super) fn part(
        &self,
        number: u64,
        said: &str,
        before: &str,
        after: &str,
    ) -> Option<String> {
        let count = |s: &str| s.chars().count();
        let around = count(before) + count(after) + LINES + number.to_string().len();
        let said = fitted(said, MOST.checked_sub(around)?)?;
        let begin = begin(number, &self.digest(number, &said));
        Some(format!("{begin}\n{said}\n{END}"))
    }

    /// Before the create with this description, which can have the first part.
    pub(super) fn created(&mut self, body: &str) {
        self.numbers.last = self.numbers.last.max(FIRST);
        let marker = self.marked(body);
        if let Some(place) = marker.and_then(|marker| self.newest(body, marker)) {
            self.numbers.around = self.around(&body[..place.start], &body[place.end..]);
        }
    }

    /// Of what stands before a part and after it.
    fn around(&self, before: &str, after: &str) -> String {
        // An edit on the forge's page can have changed the line ends.
        let [before, after] = [before, after].map(|s| s.replace("\r\n", "\n"));
        digest(&(closing::below(&before, self.issue), after))
    }

    /// The only part with the last number. None also where somebody changed it. An older one
    /// is somebody's example, or the edit after it has no answer: nothing tells which.
    fn newest(&self, body: &str, marker: usize) -> Option<Range<usize>> {
        let number = self.numbers.last;
        if firsts(body, number) != 1 {
            return None;
        }
        let first = format!("{BEGIN}{number} ");
        let (mut scan, mut begun) = (Scan::default(), None);
        for (place, line) in lines(&body[..marker]) {
            if line.starts_with(BEGIN) {
                let own = line.starts_with(&first) && !scan.fenced();
                begun = own.then(|| (place.clone(), line));
            } else if line == END
                && let Some((begins, line)) = begun.take()
            {
                let said = body[begins.end..place.start].replace("\r\n", "\n");
                let said = said.strip_prefix('\n')?.strip_suffix('\n')?;
                let whole = line == begin(number, &self.digest(number, said));
                return whole.then_some(begins.start..place.end);
            }
            scan.plain(line);
        }
        None
    }

    /// The description with these words in place of those of an earlier Ready. None: it has
    /// them, no marker stands outside a code block, or what else stands there leaves no room.
    pub(super) fn place(&self, body: &str, said: &str) -> Option<Placed> {
        let placed = self.placed(body, said);
        let why = match &placed {
            Some(placed) if placed.unknown => {
                "the description has no known part of an earlier Ready: the words are added"
            }
            None if self.marked(body).is_none() && self.named(body) => {
                "the description has its marker in a code block: the words are left out"
            }
            _ => return placed,
        };
        tracing::warn!(repo = %self.repository, issue = self.issue, "{why}");
        placed
    }

    fn placed(&self, body: &str, said: &str) -> Option<Placed> {
        let marker = self.marked(body)?;
        // Somebody can have pasted a number that this claim has not given yet.
        let mut last = self.numbers.last.saturating_add(1);
        while firsts(body, last) > 0 {
            last = last.checked_add(1)?;
        }
        let with = |before: &str, after: &str, unknown| {
            let part = self.part(last, said, before, after)?;
            let around = self.around(before, after);
            Some(Placed {
                body: format!("{before}{part}{after}"),
                numbers: Numbers { last, around },
                unknown,
            })
        };
        if let Some(place) = self.newest(body, marker) {
            let (before, after) = (&body[..place.start], &body[place.end..]);
            let now = body[place].replace("\r\n", "\n");
            if self.part(self.numbers.last, said, before, after)? == now {
                return None;
            }
            if self.around(before, after) == self.numbers.around {
                return with(before, after, false);
            }
        }
        let (before, after) = (&body[..marker], format!("\n\n{}", &body[marker..]));
        let marks = |(_, line): (_, &str)| line.starts_with(MARK) || line == END;
        let unknown = !self.numbers.none() || lines(before).any(marks);
        with(before, &after, unknown)
    }
}

/// How many parts start with that number, whatever became of the words below the line or
/// stands before it.
fn firsts(body: &str, number: u64) -> usize {
    body.matches(&format!("{BEGIN}{number} ")).count()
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

    fn part(number: u64, said: &str) -> String {
        intent().part(number, said, "", "").unwrap()
    }

    /// The claim once it has given that number and the description was `body`.
    fn wrote(last: u64, body: &str) -> Intent {
        let mut intent = intent();
        if last > 0 {
            intent.numbers.last = last;
            intent.created(body);
        }
        intent
    }

    /// Writes the words, and says whether they were added to what is not known.
    fn write(intent: &mut Intent, body: &str, said: &str) -> Option<(String, bool)> {
        let placed = intent.placed(body, said)?;
        intent.numbers = placed.numbers;
        // A Ready that is tried again changes nothing.
        assert_eq!(intent.placed(&placed.body, said), None);
        Some((placed.body, placed.unknown))
    }

    #[test]
    fn an_example_that_a_person_wrote_is_never_replaced() {
        let (one, two) = (part(1, "One."), part(2, "Two."));
        for sample in [
            SAMPLE.to_owned(),
            format!("```md\n{SAMPLE}\n```"),
            format!("~~~\n{SAMPLE}\n~~~"),
            part(7, "Mine."),
        ] {
            for (above, expected) in [
                (format!("{one}\n\n{sample}"), format!("{two}\n\n{sample}")),
                (format!("{sample}\n\n{one}"), format!("{sample}\n\n{two}")),
            ] {
                for ends in ["\n", "\r\n"] {
                    let body = page(&above).replace('\n', ends);
                    // The example was there as the part was written.
                    let mut intent = wrote(1, &body);
                    assert_eq!(intent.placed(&body, "One."), None, "{body}");
                    let (now, unknown) = write(&mut intent, &body, "Two.").unwrap();
                    assert_eq!(now.replace("\r\n", "\n"), page(&expected));
                    assert!(!unknown);
                }
            }
        }
    }

    #[test]
    fn an_older_part_that_somebody_put_back_is_never_replaced() {
        let (old, live, next) = (part(1, "Old."), part(2, "Live."), part(3, "Old."));
        let fenced = format!("```md\n{old}\n```");
        for (above, expected) in [
            (format!("{live}\n\n{old}"), format!("{next}\n\n{old}")),
            (format!("{old}\n\n{live}"), format!("{old}\n\n{next}")),
            (format!("{live}\n\n{fenced}"), format!("{next}\n\n{fenced}")),
        ] {
            // The words of the older one are no reason to leave the live one.
            let body = page(&above);
            let now = write(&mut wrote(2, &body), &body, "Old.");
            assert_eq!(now, Some((page(&expected), false)));
        }
    }

    #[test]
    fn where_the_last_part_is_not_known_the_words_are_added_once() {
        let (one, two) = (part(1, "One."), part(2, "Two."));
        let other = digest(&("other", 1, "One."));
        for (above, last) in [
            // From before the digest, or a person's.
            (SAMPLE.to_owned(), 0),
            (format!("```md\n{one}\n```"), 1),
            (one.replace("One.", "One, by hand."), 1),
            // One of them is the copy, in a code block or not.
            (format!("{one}\n\nAgain:\n\n{one}"), 1),
            (format!("```md\n{one}\n```\n\n{one}"), 1),
            (format!("{one}\n\n```md\n{one}\n```"), 1),
            // Somebody changed one of them, so the other one can be the copy.
            (format!("{one}\n\n{}", one.replace("One.", "Mine.")), 1),
            (format!("{}\n\n{one}", one.replace("One.", "Mine.")), 1),
            (format!("{one}\n\n{}", one.replace(END, "")), 1),
            (format!("{one}\n\n> {}", one.replace('\n', "\n> ")), 1),
            // The last one was changed, or is gone with its lines or without them.
            (format!("{one}\n\n{}", two.replace("Two.", "Mine.")), 2),
            (format!("{one}\n\n{}", two.replace(END, "")), 2),
            (format!("{one}\n\n{}", two.replace("ready 2", "ready")), 2),
            (format!("{one}\n\nTwo."), 2),
            ("One.".to_owned(), 1),
            // Of another task.
            (one.replace(&intent().digest(1, "One."), &other), 1),
        ] {
            for said in ["One.", "New."] {
                for ends in ["\n", "\r\n"] {
                    let body = page(&above).replace('\n', ends);
                    let mut intent = wrote(last, &body);
                    let (added, unknown) = write(&mut intent, &body, said).unwrap();
                    let expected = format!("{above}\n\n{}", part(last + 1, said));
                    assert_eq!(added.replace("\r\n", "\n"), page(&expected));
                    assert!(unknown);
                    // The next one finds it: they do not pile up.
                    let (next, unknown) = write(&mut intent, &added, "Three.").unwrap();
                    let expected = format!("{above}\n\n{}", part(last + 2, "Three."));
                    assert_eq!(next.replace("\r\n", "\n"), page(&expected));
                    assert!(!unknown);
                }
            }
        }
        // A number that this claim has not given yet is not given again.
        let pasted = one.replace(&intent().digest(1, "One."), &other);
        let now = write(&mut intent(), &page(&pasted), "Two.");
        assert_eq!(now, Some((page(&format!("{pasted}\n\n{two}")), true)));
        // The first words of all are no such case.
        let now = write(&mut intent(), &page("Text."), "One.");
        assert_eq!(now, Some((page(&format!("Text.\n\n{one}")), false)));
    }

    #[test]
    fn a_copy_stays_if_something_is_left_of_the_other_one() {
        let one = part(1, "One.\n\nMore.");
        let words = "One.\n\nMore.";
        for left in [
            format!("{words}\n{END}"),
            format!("<!-- Notes -->\n{words}\n{END}"),
            format!("<!-- forge-ready 7 x -->\n{words}\n{END}"),
            format!("<!-- Notes -->\nOne, by hand.\n{END}"),
            format!("> {END}"),
            format!("<!-- forge-ready example, edited by hand -->\nOne, by hand.\n{END}"),
            "<!-- forge-ready example, edited by hand -->\nOne, by hand.".to_owned(),
            format!("<!-- forge-ready 9 x -->\nOne, by hand.\n{END}"),
            // An example that is new since then can be the last part, changed by somebody.
            SAMPLE.to_owned(),
            format!("```md\n{SAMPLE}\n```"),
            format!("<!-- forge-ready -->\nOne, by hand.\n{END}"),
            format!("```md\n<!-- forge-ready -->\nOne, by hand.\n{END}\n```"),
            format!("Text <!-- forge-ready -->\nOne, by hand.\n{END}"),
            format!("<!-- forge-ready -->\n<!-- forge-ready x -->\nOne, by hand.\n{END}"),
            words.to_owned(),
            one.clone(),
        ] {
            for body in [
                page(&format!("{one}\n\n{left}")),
                page(&format!("{left}\n\n{one}")),
                format!("{}\n\n{left}", page(&one)),
            ] {
                for ends in ["\n", "\r\n"] {
                    let mut intent = wrote(1, &page(&one));
                    let body = body.replace('\n', ends);
                    let (now, unknown) = write(&mut intent, &body, "Two.").unwrap();
                    assert!(unknown, "{body}");
                    let added = format!("{}\n\n", part(2, "Two."));
                    assert_eq!(now.replacen(&added, "", 1), body);
                    // What is left is there from now on, and the words do not pile up.
                    let (now, unknown) = write(&mut intent, &now, "Three.").unwrap();
                    assert!(!unknown && !now.contains("Two."));
                }
            }
        }
    }

    #[test]
    fn a_copy_stays_whatever_became_of_the_other_one() {
        let one = part(1, "One.");
        let mine = format!("<!-- forge-ready -->\nOne, by hand.\n{END}");
        let old = format!("{SAMPLE}\n\n{one}\n\n- [ ] Look.");
        for now in [
            // The sample is gone, and the last part became one like it.
            format!("{one}\n\n{mine}\n\n- [ ] Look."),
            format!("{mine}\n\n{one}\n\n- [ ] Look."),
            // Or it became plain text, or nothing.
            format!("{SAMPLE}\n\n{one}\n\nOne, by hand.\n\n- [ ] Look."),
            format!("{SAMPLE}\n\nOne, by hand.\n\n{one}\n\n- [ ] Look."),
            format!("{SAMPLE}\n\n- [ ] Look.\n\n{one}"),
            // Nothing tells this from a part that nobody moved.
            format!("{SAMPLE}\n\n{one}\n\n- [x] Look."),
        ] {
            for ends in ["\n", "\r\n"] {
                let mut intent = wrote(1, &page(&old));
                let body = page(&now).replace('\n', ends);
                let (added, unknown) = write(&mut intent, &body, "Two.").unwrap();
                let expected = page(&format!("{now}\n\n{}", part(2, "Two.")));
                assert_eq!((added.replace("\r\n", "\n"), unknown), (expected, true));
            }
        }
        // Nor does it hide in what looks like a closing line.
        let body = page(&one).replacen("\n\n", "\nAlso settles One, by hand.\n\n", 1);
        let now = write(&mut wrote(1, &page(&one)), &body, "Two.");
        assert!(now.is_some_and(|(now, unknown)| unknown && now.contains(&one)));
    }

    #[test]
    fn the_part_before_an_edit_without_an_answer_is_not_known() {
        let (one, three) = (part(1, "One."), part(3, "Two."));
        let body = page(&one);
        let mut intent = wrote(1, &body);
        intent.numbers = intent.placed(&body, "Two.").unwrap().numbers;
        let added = intent.placed(&body, "Two.").unwrap();
        let both = page(&format!("{one}\n\n{three}"));
        assert_eq!((added.body, added.unknown), (both, true));
    }

    #[test]
    fn the_adaptors_own_closing_lines_do_not_count_as_the_words() {
        for (said, next) in [
            ("Closes", "Part of #12\n\n"),
            ("#12", "Closes #12\nAlso settles #41, #43\n\n"),
            ("Also settles", "Closes #12\nAlso settles #41\n\n"),
        ] {
            for ends in ["\n", "\r\n"] {
                let mut intent = intent();
                let body = intent.body(None, Some(said));
                intent.created(&body);
                // The closing lines change with the words, or in an edit before.
                let body = body.replace("Closes #12\n\n", next).replace('\n', ends);
                let (now, unknown) = write(&mut intent, &body, "Two.").unwrap();
                let expected = format!("{next}{}\n\n{MARKER}", part(2, "Two."));
                assert_eq!((now.replace("\r\n", "\n"), unknown), (expected, false));
            }
        }
    }

    #[test]
    fn a_marker_in_a_code_block_takes_no_words() {
        let one = part(1, "One.");
        let copy = format!("```md\n{}\n```", page(&one));
        for body in [
            // Somebody took out the real one.
            copy.clone(),
            format!("```md\n{}", page(&one)),
            format!("{copy}\n\n```md\nOpen."),
            // Or left a code block open above it.
            page(&format!("{one}\n\n```md\n{SAMPLE}")),
            page(&format!("```md\n{SAMPLE}\n\n{one}")),
        ] {
            for ends in ["\n", "\r\n"] {
                let body = body.replace('\n', ends);
                assert!(intent().named(&body));
                assert_eq!(wrote(1, &page(&one)).place(&body, "Two."), None, "{body}");
            }
        }
        // Once the code block ends, the words go on.
        let body = page(&format!("{one}\n\n```md\n{SAMPLE}\n```"));
        assert!(wrote(1, &page(&one)).place(&body, "Two.").is_some());
        // The copy is above the real marker, and the real part is gone.
        let two = part(2, "Two.");
        let now = write(&mut wrote(1, &page(&one)), &page(&copy), "Two.");
        assert_eq!(now, Some((page(&format!("{copy}\n\n{two}")), true)));
    }

    #[test]
    fn a_fence_that_is_indented_as_code_ends_no_example() {
        let two = part(2, "Two.");
        for (open, inner) in [
            ("~~~md", "    ~~~"),
            ("```md", "    ```"),
            ("~~~md", "\t~~~"),
            ("~~~md", "  \t~~~"),
            ("   ~~~md", "    ~~~"),
            ("~~~md", "~~~\u{00a0}"),
            ("~~~md", "\u{00a0}~~~"),
            ("```md", "```\u{00a0}"),
            // None of these is a list item around the fence.
            ("- - -\n\n  ~~~md", "    ~~~"),
            ("* * *\n\n  ~~~md", "    ~~~"),
            ("Text.\n2. More.\n\n   ~~~md", "     ~~~"),
            ("Text.\n*\n\n  ~~~md", "    ~~~"),
            ("-\n\n  ~~~md", "    ~~~"),
            ("- <!--\nText.\n-->\n  ~~~md", "    ~~~"),
            ("<!--\n- One:\n-->\n  ~~~md", "    ~~~"),
            ("- One:\n\nText.\n\n  ~~~md", "    ~~~"),
            ("- One:\n\n  >\nOutside.\n\n  ~~~md", "    ~~~"),
            ("- One:\n\n  <div>\nOutside.\n\n  ~~~md", "    ~~~"),
            ("- One:\n\n  <div>\n  inner\nOutside.\n\n  ~~~md", "    ~~~"),
            ("- One:\n\n  <pre>\n  inner\nOutside.\n\n  ~~~md", "    ~~~"),
            ("- One:\n\n  <span>\nOutside.\n\n  ~~~md", "    ~~~"),
            (
                "- One:\n\n  <span title=\">\">\nOutside.\n\n  ~~~md",
                "    ~~~",
            ),
            ("- One:\n\n  [a]: /url\nOutside.\n\n  ~~~md", "    ~~~"),
            ("- One:\n\n  [a]: </my uri>\nOutside.\n\n  ~~~md", "    ~~~"),
            (
                "- One:\n\n  [a]: </my uri> \"title\"\nOutside.\n\n  ~~~md",
                "    ~~~",
            ),
            ("- One:\n\n  > <!--\nOutside.\n-->\n\n  ~~~md", "    ~~~"),
            ("- One:\n  ===\nOutside.\n\n  ~~~md", "    ~~~"),
            ("<div>\n# Heading\n2. Two:\n\n   ~~~md", "     ~~~"),
            ("- One:\n# Heading\n\n  ~~~md", "    ~~~"),
            ("- One:\n> Quote\n\n  ~~~md", "    ~~~"),
            ("- One:\n<!-- note -->\n\n  ~~~md", "    ~~~"),
            ("    - One:\n\n  ~~~md", "    ~~~"),
        ] {
            let mark = if open.contains('~') { "~~~" } else { "```" };
            let example = format!("{open}\n{inner}\n{MARKER}\n{mark}");
            for ends in ["\n", "\r\n"] {
                let body = page(&example).replace('\n', ends);
                let (now, _) = write(&mut wrote(1, &page("")), &body, "Two.").unwrap();
                let expected = page(&format!("{example}\n\n{two}"));
                assert_eq!(now.replace("\r\n", "\n"), expected);
                // Without the real marker nothing is changed, the closing lines neither.
                let body = format!("Closes #12\n\n{example}").replace('\n', ends);
                assert_eq!(intent().placed(&body, "Two."), None, "{body}");
                let edited = intent().edited(&json!({"body":body}), Some("Part of #12\n\n"), None);
                assert!(edited.is_err(), "{body}");
            }
        }
    }

    #[test]
    fn a_fence_in_a_list_ends_only_within_reach_of_its_item() {
        for (open, inner, end) in [
            ("- One:\n\n  ~~~md", "      ~~~", "  ~~~"),
            ("- One:\n\n  ~~~md", "\t  ~~~", "     ~~~"),
            ("- - -\n- One:\n\n  ~~~md", "      ~~~", "     ~~~"),
            ("- * * *\n\n  ~~~md", "      ~~~", "     ~~~"),
            ("1. One:\n2. Two:\n\n   ~~~md", "       ~~~", "      ~~~"),
            ("- One:\n  2. Two:\n\n   ~~~md", "      ~~~", "     ~~~"),
        ] {
            let mut scan = Scan::default();
            for line in open.lines() {
                scan.plain(line);
            }
            for (line, fenced) in [(inner, true), ("   Text.", true), (end, false)] {
                assert!(!scan.plain(line), "{open}\n{line}");
                assert_eq!(scan.fenced(), fenced, "{open}\n{line}");
            }
        }
    }

    #[test]
    fn a_fence_ends_its_example_as_far_in_as_its_list_allows() {
        for example in [
            "~~~md\n   ~~~",
            "   ~~~md\n~~~",
            "- One:\n  ~~~md\n  a\n    ~~~",
            "- One:\n\n  ~~~md\n     ~~~",
            "- One:\nText.\n\n  ~~~md\n     ~~~",
            "- One:\n\n  [a]: </broken\nText.\n\n  ~~~md\n     ~~~",
            "- One:\n\n  <span title=\"a\">hi</span>\nText.\n\n  ~~~md\n     ~~~",
            "- One:\n  Text <!--\nmore\n-->\n\n  ~~~md\n     ~~~",
            "10. One:\n\n    ~~~md\n    ~~~",
            "1. One:\n   - Two:\n\n     ~~~md\n       ~~~",
            "- 1. One:\n\n     ~~~md\n        ~~~",
            "-\tOne:\n\n\t~~~md\n\t~~~",
            "- One <!-- note -->\n  ~~~md\n     ~~~",
            "- One:\n  <!-- note -->\n  ~~~md\n     ~~~",
            "<!-- note -->\n2. Two:\n   ~~~md\n      ~~~",
            "# Heading\n2. Two:\n   ~~~md\n      ~~~",
            "Heading\n===\n2. Two:\n   ~~~md\n      ~~~",
            "1. One:\n2. Two:\n\n   ~~~md\n      ~~~",
            "-\n  One:\n\n  ~~~md\n     ~~~",
            // Code by its indent alone, in pairs.
            "    ~~~\n    ~~~",
        ] {
            let now = write(&mut intent(), &page(example), "One.");
            let expected = page(&format!("{example}\n\n{}", part(1, "One.")));
            assert_eq!(now, Some((expected, false)), "{example}");
        }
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
        let part = |said: &str, before: &str, after: &str| intent().part(1, said, before, after);
        let said = vec!["A line of it."; 6000].join("\n\n");
        for around in [0, 30_000] {
            let before = "b".repeat(around);
            let whole = format!("{before}{}after", part(&said, &before, "after").unwrap());
            let count = whole.chars().count();
            assert!((MOST - 20..=MOST).contains(&count), "{count}");
            assert!(whole.contains(&format!("of it.\n\n{CUT}\n{END}")));
        }
        for taken in [MOST, MOST + 9, MOST - CUT.len() - LINES] {
            assert_eq!(part(&said, &"b".repeat(taken), ""), None);
        }
        let least = MOST - CUT.len() - LINES - 1;
        assert!(part(&said, &"b".repeat(least), "").is_some());
    }
}
