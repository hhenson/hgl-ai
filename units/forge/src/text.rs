//! How words are found in a text: case, accents and the kind of white space do not count,
//! and a word is found inside a longer one. No index of words: a plain scan. Copied from
//! `units/owner/src/text.rs`, so that a search of the threads and one of the issues agree.

use std::ops::Range;

use unicode_normalization::char::{decompose_canonical, is_combining_mark};

/// Give each character of `text` as it is compared, with the bytes that it comes from.
fn each(text: &str, mut give: impl FnMut(char, Range<usize>)) {
    let mut space = true;
    for (at, c) in text.char_indices() {
        let from = at..at + c.len_utf8();
        if c.is_whitespace() {
            if !space {
                give(' ', from);
            }
            space = true;
            continue;
        }
        decompose_canonical(c, |c| {
            for c in c.to_lowercase().filter(|c| !is_combining_mark(*c)) {
                space = false;
                let c = if matches!(c, '\u{2018}' | '\u{2019}') {
                    '\''
                } else {
                    c
                };
                give(c, from.clone());
            }
        });
    }
}

/// `text` as it is compared.
pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    each(text, |c, _| out.push(c));
    out
}

/// The words of a search, folded: each once, and those in double quotes as one phrase. A
/// quote that is not closed goes to the end.
pub fn terms(words: &str) -> Vec<String> {
    let mut out = Vec::new();
    let quote = |c| matches!(c, '"' | '\u{201c}' | '\u{201d}' | '\u{201e}');
    for (n, part) in words.split(quote).enumerate() {
        let quoted = n % 2 == 1;
        let found: Vec<&str> = match quoted {
            true => vec![part],
            false => part.split_whitespace().collect(),
        };
        for word in found {
            let word = fold(word).trim_end().to_owned();
            if !word.is_empty() && !out.contains(&word) {
                out.push(word);
            }
        }
    }
    out
}

/// One place where words were found, in its sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub before: String,
    pub hit: String,
    pub after: String,
    /// How many of the words its sentence has.
    pub terms: usize,
}

/// The places of `terms` in `text`, one for each sentence that has any of them, with at
/// most `side` characters of the sentence on each side.
pub fn places(text: &str, terms: &[String], side: usize) -> Vec<Found> {
    let (mut folded, mut from) = (String::new(), Vec::new());
    each(text, |c, bytes| {
        folded.push(c);
        from.resize(folded.len(), bytes);
    });
    let sentences = sentences(text);
    let of = |at: usize| sentences.partition_point(|s| s.end <= at);
    let sentence_of = |at: usize| of(from[at].start);
    // Join matches that start in the same sentence. An individual phrase can cross one.
    let mut spans: Vec<(Range<usize>, Vec<usize>)> = Vec::new();
    let found = terms.iter().enumerate();
    let mut found: Vec<_> = found
        .flat_map(|(n, t)| {
            let all = folded.match_indices(t.as_str());
            all.map(move |(at, _)| (at..at + t.len(), n))
        })
        .collect();
    found.sort_by_key(|(r, n)| (r.start, r.end, *n));
    for (r, n) in found {
        match spans.last_mut() {
            Some((last, terms))
                if sentence_of(last.start) == sentence_of(r.start)
                    && (r.start <= last.end || folded.get(last.end..r.start) == Some(" ")) =>
            {
                last.end = last.end.max(r.end);
                terms.push(n);
            }
            _ => spans.push((r, vec![n])),
        }
    }
    let distinct = |terms: &[usize]| {
        let mut terms = terms.to_vec();
        terms.sort_unstable();
        terms.dedup();
        terms.len()
    };
    let mut out = Vec::new();
    let mut rest = &spans[..];
    while let Some((first, _)) = rest.first() {
        let sentence = sentence_of(first.start);
        let same = rest.partition_point(|(r, _)| sentence_of(r.start) == sentence);
        let (here, next) = rest.split_at(same);
        rest = next;
        // The most words together, and of those the first.
        let best = here
            .iter()
            .rev()
            .max_by_key(|(r, terms)| (distinct(terms), r.len()));
        let Some((r, _)) = best else { break };
        let start = from[r.start].start;
        let mut end = from[r.end - 1].end;
        // The accent of the last letter, where it is a character of its own.
        while let Some(c) = text[end..].chars().next().filter(|c| is_combining_mark(*c)) {
            end += c.len_utf8();
        }
        let all: Vec<usize> = here.iter().flat_map(|(_, t)| t).copied().collect();
        out.push(Found {
            before: tail(&text[sentences[sentence].start.min(start)..start], side),
            hit: text[start..end].to_owned(),
            after: head(&text[end..sentences[of(end - 1)].end.max(end)], side),
            terms: distinct(&all),
        });
    }
    out
}

/// The sentences of `text`, one after another with nothing between them. A line ends one.
fn sentences(text: &str) -> Vec<Range<usize>> {
    let (mut out, mut start) = (Vec::new(), 0);
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let last = chars.peek().is_none_or(|(_, next)| next.is_whitespace());
        if c == '\n' || last && matches!(c, '.' | '!' | '?' | '\u{2026}') {
            let end = at + c.len_utf8();
            out.push(start..end);
            start = end;
        }
    }
    out.push(start..text.len());
    out
}

const MORE: char = '\u{2026}';

/// The last `max` characters of `s`, marked where it has more.
fn tail(s: &str, max: usize) -> String {
    let s = s.trim_start();
    match s.char_indices().rev().nth(max) {
        Some((at, c)) => format!("{MORE}{}", &s[at + c.len_utf8()..]),
        None => s.to_owned(),
    }
}

/// The first `max` characters of `s`, marked where it has more.
fn head(s: &str, max: usize) -> String {
    let s = s.trim_end();
    match s.char_indices().nth(max) {
        Some((at, _)) => format!("{}{MORE}", &s[..at]),
        None => s.to_owned(),
    }
}

/// `s` for a terminal: it is another's text, so no control character of it is printed, nor
/// one that turns the direction of the line. `lines`: line breaks and tabs stay.
pub fn plain(s: &str, lines: bool) -> String {
    let turns = |c| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    s.chars()
        .map(|c| match c {
            '\n' | '\t' if lines => c,
            c if c.is_control() || turns(c) => ' ',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str, words: &str) -> Vec<(String, String, String)> {
        let found = places(text, &terms(words), 40);
        let parts = |f: Found| (f.before, f.hit, f.after);
        found.into_iter().map(parts).collect()
    }

    fn hit(before: &str, hit: &str, after: &str) -> (String, String, String) {
        (before.into(), hit.into(), after.into())
    }

    #[test]
    fn words_and_phrases() {
        assert_eq!(
            terms(" Zone  \"two  Weeks\" zone ÉTÉ"),
            ["zone", "two weeks", "ete"]
        );
        assert_eq!(
            terms("\u{201c}time zone\u{201d} \"not closed"),
            ["time zone", "not closed"]
        );
        assert!(terms("\"\" \" \"").is_empty());
        assert_eq!(fold("Cafe\u{301} C\u{327}a\n va"), "cafe ca va");
        assert_eq!(fold("don\u{2019}t"), "don't");
    }

    #[test]
    fn a_hit_is_shown_as_it_stands_in_its_sentence() {
        let text = "Weekly is too much work. Every two\nweeks, please. And zoned_datetime?";
        assert_eq!(
            at(text, "\"two weeks\""),
            [hit("Every ", "two\nweeks", ", please.")]
        );
        assert_eq!(at(text, "ZONE"), [hit("And ", "zone", "d_datetime?")]);
        // Side by side they are one hit; the other sentence has its own.
        assert_eq!(
            at("The time zone. A time.", "zone time"),
            [hit("The ", "time zone", "."), hit("A ", "time", ".")]
        );
        // The bytes are those of the text, whatever the folding makes of them.
        assert_eq!(
            at("\u{130}stanbul: cafe\u{301}, déjà vu", "café DEJA"),
            [hit("\u{130}stanbul: ", "cafe\u{301}", ", déjà vu")]
        );
        assert_eq!(at("x", "y"), []);
    }

    #[test]
    fn adjacent_words_on_separate_lines_have_separate_hits() {
        let words = terms("red green blue gold silver");
        for newline in ["\n", "\r\n"] {
            let text = format!("red green blue vs gold{newline}silver");
            let found = places(&text, &words, 40);
            let hits: Vec<_> = found.iter().map(|f| (f.hit.as_str(), f.terms)).collect();
            assert_eq!(hits, [("red green blue", 4), ("silver", 1)]);
        }
    }

    #[test]
    fn a_long_sentence_is_cut() {
        let text = format!("{}é word é{}", "a".repeat(50), "b".repeat(50));
        let found = places(&text, &terms("word"), 3);
        assert_eq!(found[0].before, "\u{2026}aé ");
        assert_eq!(found[0].after, " éb\u{2026}");
    }

    #[test]
    fn nothing_that_steers_a_terminal_is_printed() {
        assert_eq!(plain("a\x1b[2J\u{202e}b\nc", false), "a [2J b c");
        assert_eq!(plain("a\nb\rc", true), "a\nb c");
    }
}
