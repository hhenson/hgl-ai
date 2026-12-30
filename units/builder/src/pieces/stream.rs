//! Mask a log of any length in bounded memory. Only a private key can reach over a line
//! end, so whole lines are masked at a time and an open key is carried to the next ones.
use super::{readable, xml};
use crate::redact::{Masked, sensitive_ranges};
use regex::Regex;
use std::{
    borrow::Cow,
    io::{self, Read, Write},
    ops::Range,
    sync::LazyLock,
};

/// The most text masked at a time. A line that does not fit is withheld.
pub(crate) const WINDOW: usize = 4 << 20;
const MASK: &[u8] = b"[redacted]";
/// Stands before text that starts inside a key. The kit's rule then finds where it ends.
const OPEN_KEY: &str = "-----BEGIN PRIVATE KEY-----\n";

// The markers of the kit's rule for a private key.
static BEGIN: LazyLock<Regex> = LazyLock::new(|| marker("BEGIN"));
static END: LazyLock<Regex> = LazyLock::new(|| marker("END"));

fn marker(word: &str) -> Regex {
    Regex::new(&format!("(?i)-----{word} [A-Z0-9 ]*PRIVATE KEY-----")).expect("key marker pattern")
}

/// The start of a marker that a cut can have split.
static PARTIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("(?i)(?:-{1,5}|-----(?:B|BE|BEG|BEGI|E|EN|(?:BEGIN|END)(?: [A-Z0-9 ]*-{0,4})?))$")
        .expect("partial marker pattern")
});
/// More than the end of a marker takes, from `PRIVATE` on.
const LABEL_END: usize = 64;

/// The start of an XML entity that a cut can have split.
static PARTIAL_ENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("&(?:#(?:[0-9]*|x[0-9A-Fa-f]*)|[a-z]{0,4})$").expect("partial entity pattern")
});
/// More digits than any character has, without the zeros before them.
const DIGITS: usize = 16;

/// Whether one view of the text ends inside a key.
#[derive(Default)]
struct Key {
    open: bool,
    partial: String,
}

impl Key {
    fn advance(&mut self, text: &str) {
        let joined = format!("{}{text}", self.partial);
        let mut rest = joined.as_str();
        loop {
            let marker = if self.open { &END } else { &BEGIN };
            let Some(found) = marker.find(rest) else {
                break;
            };
            rest = &rest[found.end()..];
            self.open = !self.open;
        }
        let partial = PARTIAL.find(rest).map_or("", |m| m.as_str());
        // A label can have any length. Its middle decides nothing.
        self.partial = match partial.find(' ') {
            Some(space) if partial.len() - space > 2 * LABEL_END => {
                let mut from = partial.len() - LABEL_END;
                while !partial.is_char_boundary(from) {
                    from += 1;
                }
                format!("{}{}", &partial[..=space], &partial[from..])
            }
            _ => partial.to_owned(),
        };
    }

    fn before(&self) -> &'static str {
        if self.open { OPEN_KEY } else { "" }
    }
}

/// The text as it is and with its XML entities decoded. A marker can stand in one alone.
#[derive(Default)]
struct Keys {
    raw: Key,
    decoded: Key,
    entity: String,
}

impl Keys {
    fn open(&self) -> bool {
        self.raw.open || self.decoded.open
    }

    fn advance(&mut self, text: &str) {
        self.raw.advance(text);
        let joined = format!("{}{text}", self.entity);
        let cut = PARTIAL_ENTITY
            .find(&joined)
            .map_or(joined.len(), |m| m.start());
        self.decoded.advance(&xml::unescape(&joined[..cut]));
        self.entity = shortened(&joined[cut..]);
    }

    /// The masks of whole lines, as the text before them leaves the two views.
    /// `source` is the text after [`Key::before`] of the raw view.
    fn masks<'a>(&self, source: &'a str, text: &str) -> Masked<'a> {
        let view = format!("{}{text}", self.decoded.before());
        let decoded = xml::unescape(&view);
        if matches!(decoded, Cow::Borrowed(_)) && self.raw.open == self.decoded.open {
            return Masked::new(source, std::iter::empty());
        }
        let mut offset = xml::original_offsets(&view);
        let start = source.len() - text.len();
        let mut at = |n| start + offset(n).saturating_sub(view.len() - text.len());
        Masked::new(
            source,
            sensitive_ranges(&decoded).map(|m| at(m.start)..at(m.end)),
        )
    }
}

/// A split numeric entity with at most one leading zero and no more digits than decide
/// its value.
fn shortened(entity: &str) -> String {
    let digits = entity.find(|c: char| !"&#x".contains(c));
    let Some(digits) = digits.filter(|_| entity.starts_with("&#")) else {
        return entity.to_owned();
    };
    let (head, digits) = entity.split_at(digits);
    let value = digits.trim_start_matches('0');
    let zero = if value.len() < digits.len() { "0" } else { "" };
    format!("{head}{zero}{}", &value[..value.len().min(DIGITS)])
}

/// The bytes at the end of `data` that start a character and do not complete it.
fn split_character(data: &[u8]) -> usize {
    (1..=data.len().min(3))
        .find(|n| {
            std::str::from_utf8(&data[data.len() - n..])
                .is_err_and(|e| e.valid_up_to() == 0 && e.error_len().is_none())
        })
        .unwrap_or(0)
}

/// Write the masked bytes of each range of `input` to its output. A secret across a range's
/// edge is masked on both sides.
pub(crate) fn mask_ranges(
    mut input: impl Read,
    window: usize,
    outputs: &mut [(Range<u64>, impl Write)],
) -> io::Result<()> {
    let mut data = Vec::new();
    let mut offset = 0;
    let mut keys = Keys::default();
    // Whether the text so far ends inside a line that is withheld.
    let mut long = false;
    loop {
        let room = window - data.len();
        let ended = input.by_ref().take(room as u64).read_to_end(&mut data)? < room;
        if data.is_empty() {
            return Ok(());
        }
        let is_end = |b: &u8| matches!(b, b'\n' | b'\r');
        let cut = if long {
            data.iter().position(is_end)
        } else {
            data.iter().rposition(is_end)
        };
        let withheld = long || (cut.is_none() && !ended);
        let len = match cut {
            Some(at) if long || !ended => at + 1,
            None if !ended => data.len() - split_character(&data),
            _ => data.len(),
        };
        let text = readable(&mut data[..len]);
        let source = format!("{}{text}", keys.raw.before());
        let start = source.len() - text.len();
        let masks = (!withheld).then(|| keys.masks(&source, text));
        let masked_before = keys.open() || long;
        keys.advance(text);
        let end = offset + len as u64;
        for (range, output) in &mut *outputs {
            let (from, to) = (range.start.max(offset), range.end.min(end));
            if from >= to {
                continue;
            }
            // The output already has the mask that goes on here.
            let goes_on = masked_before && range.start < offset;
            let Some(masks) = &masks else {
                if !goes_on {
                    output.write_all(MASK)?;
                }
                if to == end && cut.is_some() && !keys.open() {
                    output.write_all(&text.as_bytes()[len - 1..])?;
                }
                continue;
            };
            let at = |n: u64| start + (n - offset) as usize;
            let bytes = masks.excerpt(at(from)..at(to));
            let bytes = match bytes.strip_prefix(MASK) {
                Some(rest) if goes_on => rest,
                _ => &bytes,
            };
            output.write_all(bytes)?;
        }
        long = withheld && cut.is_none();
        offset = end;
        data.drain(..len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pieces::masked;

    fn stream<const N: usize>(
        text: &[u8],
        window: usize,
        ranges: [Range<usize>; N],
    ) -> [String; N] {
        let mut outputs = ranges.map(|r| (r.start as u64..r.end as u64, Vec::new()));
        mask_ranges(text, window, &mut outputs).unwrap();
        outputs.map(|(_, bytes)| String::from_utf8(bytes).unwrap())
    }

    fn all(text: &[u8], window: usize) -> String {
        let [all, _] = stream(text, window, [0..text.len(), 0..0]);
        all
    }

    #[test]
    fn every_window_and_range_masks_as_the_whole_text_does() {
        let text = "first\r\npassword=&quot;ONE SAMPLE&quot; after\n\
            -----BEGIN PRIVATE KEY-----\nbody one\r\nbody two\n-----END PRIVATE KEY----- rest\n\
            -----BEGIN&#32;PRIVATE KEY-----\nbody three\n-----END&#32;PRIVATE KEY----- shown\n\
            token=SAMPLE_TWO\rprogress\n\n-----BEGIN CERTIFICATE-----\nshown\n\
            -----BEGIN RSA PRIVATE KEY-----\nnever closed\n";
        let whole = masked(text);
        let longest = text.split_inclusive(['\n', '\r']).map(str::len).max();
        let windows = (longest.unwrap()..text.len() + 2).step_by(5);
        for window in windows.chain([WINDOW]) {
            for cut in (0..=text.len()).step_by(3) {
                let ranges = [0..text.len(), 0..cut, cut..text.len()];
                let expected = ranges
                    .clone()
                    .map(|r| String::from_utf8(whole.excerpt(r)).unwrap());
                assert_eq!(stream(text.as_bytes(), window, ranges), expected);
            }
        }
    }

    #[test]
    fn an_encoded_key_ends_in_a_later_window() {
        let text =
            "-----BEGIN&#32;PRIVATE KEY-----\nbody\n-----END&#32;PRIVATE KEY----- rest\nlast\n";
        for window in 40..text.len() + 2 {
            assert_eq!(all(text.as_bytes(), window), "[redacted] rest\nlast\n");
        }
    }

    #[test]
    fn an_overlong_line_is_withheld_and_the_lines_around_it_stay() {
        let long = format!("token={}", "SAMPLE ".repeat(40));
        let text = format!("before\n{long}\nafter\n");
        for window in (16..long.len()).step_by(7) {
            assert_eq!(all(text.as_bytes(), window), "before\n[redacted]\nafter\n");
        }
    }

    #[test]
    fn a_key_that_an_overlong_line_opens_stays_masked_to_its_end() {
        let pad = "x".repeat(100);
        let label = "A ".repeat(300);
        let zeros = "0".repeat(300);
        for (inner, open) in [
            ("-----BEGIN PRIVATE KEY-----".to_owned(), true),
            (format!("-----BEGIN {label}PRIVATE KEY-----"), true),
            (format!("&#{zeros}45;----BEGIN PRIVATE KEY-----"), true),
            (format!("-----BEGIN&#x{zeros}20;PRIVATE KEY-----"), true),
            // The two markers share their dashes, so the second is none.
            (
                "-----BEGIN PRIVATE KEY-----END PRIVATE KEY-----".into(),
                true,
            ),
            (
                format!("-----BEGIN PRIVATE KEY-----k-----END {label}PRIVATE KEY-----"),
                false,
            ),
            (format!("-----BEGIN {label}CERTIFICATE-----"), false),
        ] {
            let line = format!("{pad}{inner}{pad}\n");
            let text = format!("{line}body\n-----END PRIVATE KEY-----\nafter\n");
            let (rest, next) = if open {
                ("\nafter\n", "[redacted]\nafter\n")
            } else {
                let rest = "body\n-----END PRIVATE KEY-----\nafter\n";
                (rest, rest)
            };
            let first = if open { "[redacted]" } else { "[redacted]\n" };
            for window in 32..100 {
                // The whole log, and the logs of two steps with the key across them.
                let ranges = [0..text.len(), 0..line.len(), line.len()..text.len()];
                assert_eq!(
                    stream(text.as_bytes(), window, ranges),
                    [format!("{first}{rest}"), first.into(), next.into()],
                    "{inner} {window}"
                );
            }
        }
    }

    #[test]
    fn bytes_of_another_code_page_do_not_hide_the_log() {
        let text = b"error in stra\xdfe\npassword=A\xffB\nend \xe2\x82";
        assert_eq!(all(text, 64), "error in stra?e\n[redacted]\nend ??");
    }
}
