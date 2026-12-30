//! Mask a log of any length in bounded memory. Only a private key can reach over a line
//! end, so whole lines are masked at a time and an open key is carried to the next ones.
use super::masked;
use std::{
    io::{self, Read, Write},
    ops::Range,
};

/// The most text masked at a time. A line that does not fit is withheld.
pub(crate) const WINDOW: usize = 4 << 20;
const MASK: &[u8] = b"[redacted]";
/// Stands before text that starts inside a key. The kit's rule then finds where it ends.
const OPEN_KEY: &str = "-----BEGIN PRIVATE KEY-----\n";
/// Stands after the text. Only a key that is still open masks its last byte.
const PROBE: &str = "\n.";
/// What is looked at again of an overlong line, for a key's marker across the cut.
const OVERLAP: usize = 4 << 10;

/// Write the masked bytes of each range of `input` to its output. A secret across a range's
/// edge is masked on both sides.
pub(crate) fn mask_ranges(
    mut input: impl Read,
    window: usize,
    outputs: &mut [(Range<u64>, impl Write)],
) -> io::Result<()> {
    let mut data = Vec::new();
    let mut offset = 0;
    // Whether the text so far ends inside a key, and inside a line that is withheld.
    let (mut key, mut long) = (false, false);
    let mut tail = String::new();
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
            _ => data.len(),
        };
        let text = readable(&mut data[..len]);
        let before = if key { OPEN_KEY } else { "" };
        let source = format!("{before}{tail}{text}{PROBE}");
        let start = before.len() + tail.len();
        let masks = masked(&source);
        let next_key = masks.excerpt(source.len() - 1..source.len()) == MASK;
        let end = offset + len as u64;
        for (range, output) in &mut *outputs {
            let (from, to) = (range.start.max(offset), range.end.min(end));
            if from >= to {
                continue;
            }
            // The output already has the mask that goes on here.
            let masked_before = (key || long) && range.start < offset;
            if withheld {
                if !masked_before {
                    output.write_all(MASK)?;
                }
                if to == end && cut.is_some() && !next_key {
                    output.write_all(&text.as_bytes()[len - 1..])?;
                }
                continue;
            }
            let at = |n: u64| start + (n - offset) as usize;
            let bytes = masks.excerpt(at(from)..at(to));
            let bytes = match bytes.strip_prefix(MASK) {
                Some(rest) if masked_before => rest,
                _ => &bytes,
            };
            output.write_all(bytes)?;
        }
        long = withheld && cut.is_none();
        tail.clear();
        if long {
            let mut from = len.saturating_sub(OVERLAP);
            while !text.is_char_boundary(from) {
                from += 1;
            }
            tail.push_str(&text[from..]);
        }
        key = next_key;
        offset = end;
        data.drain(..len);
    }
}

/// Put `?` for each byte that is not UTF-8, as a tool in another code page writes them.
/// The offsets stay.
fn readable(data: &mut [u8]) -> &str {
    let mut at = 0;
    while let Err(e) = std::str::from_utf8(&data[at..]) {
        at += e.valid_up_to();
        let count = e.error_len().unwrap_or(data.len() - at);
        data[at..at + count].fill(b'?');
        at += count;
    }
    std::str::from_utf8(data).expect("invalid bytes were replaced")
}

#[cfg(test)]
mod tests {
    use super::*;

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
        for (inner, open) in [
            ("-----BEGIN PRIVATE KEY-----", true),
            (
                "-----BEGIN PRIVATE KEY-----k-----END PRIVATE KEY-----",
                false,
            ),
            ("-----BEGIN CERTIFICATE-----", false),
        ] {
            let text = format!("{pad}{inner}{pad}\nbody\n-----END PRIVATE KEY-----\nafter\n");
            let expected = if open {
                "[redacted]\nafter\n"
            } else {
                "[redacted]\nbody\n-----END PRIVATE KEY-----\nafter\n"
            };
            for window in 32..100 {
                assert_eq!(all(text.as_bytes(), window), expected, "{inner} {window}");
            }
        }
    }

    #[test]
    fn bytes_of_another_code_page_do_not_hide_the_log() {
        let text = b"error in stra\xdfe\npassword=A\xffB\nend \xe2\x82";
        assert_eq!(all(text, 64), "error in stra?e\n[redacted]\nend ??");
    }
}
