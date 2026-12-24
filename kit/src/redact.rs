//! Redaction for diagnostics and model evidence: the masking rule of every unit, once
//! (hgl-ai#3528). How a unit lays out its own text stays with the unit.

use regex::Regex;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::LazyLock;

/// One sensitive shape each, but for the named fields of [`fields`]. Home paths are last.
/// An escaped line end can stand right before one, where `\b` alone sees no word start.
const SHAPES: [&str; 6] = [
    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
    r"(?:\\[nrt]|\b)(?:github_pat_|sk-(?:proj-|ant-)?|AIza)[A-Za-z0-9_-]{12,}",
    r"(?:\\[nrt]|\b)gh[pousr]_[A-Za-z0-9_-](?:[A-Za-z0-9_-]|\.[A-Za-z0-9_-]){11,}",
    r"(?:\\[nrt]|\b)(?:(?:AKIA|ASIA)[A-Z0-9]{16}|S[UAON][A-Z2-7]{54,56})\b",
    r"(?:\\[nrt]|\b)(?:https?|nats|tls)://[^\s/:@]+:[^\s/@]+@",
    r#"(?:/(?:home|Users)/|[A-Z]:\\Users\\)[^\s"'<>]+"#,
];

static SENSITIVE: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let shape = |s: &&str| Regex::new(&format!("(?is){s}")).expect("sensitive pattern");
    SHAPES.iter().map(shape).collect()
});

/// Horizontal white space, a tab also as an escape writes it.
macro_rules! blank {
    () => {
        r"(?:[ \t]|\\+(?-i:t))"
    };
}

/// The name of a field with a secret value, up to where the value starts, or the scheme of
/// a credential without a name. A name may have a prefix, as an environment variable has.
/// `seed` takes none: a failing test's `random_seed=42` is evidence.
static NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:\\[nrt]|\b)(?:(?:Bearer|Basic)[ \t]+",
        r"|(?:(?:[A-Za-z0-9_-]*[_-])?(?:password|passwd|api[_-]?key|(?:access[_-]?)?token",
        r"|secret(?:[_-]access[_-]key)?|authorization)|seed)",
        r#"\\*["']?"#,
        blank!(),
        r"*[:=]{1,2}>?[ \t]*)",
    ))
    .expect("name pattern")
});

/// Whether a value under this name, as of an environment variable, is masked as a credential.
pub fn is_credential(name: &str) -> bool {
    let field = format!("{name}=");
    let whole = |m: regex::Match<'_>| m.start() == 0 && m.end() == field.len();
    NAME.find(&field).is_some_and(whole)
}

/// The scheme after a name, which is not yet the value. White space that an escape writes is
/// here and not in [`NAME`]: the next name can start with it.
static SCHEME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        "(?i)^",
        blank!(),
        "*(?:(?:Bearer|Basic|Digest|Negotiate|token)",
        blank!(),
        "+)*"
    ))
    .expect("scheme pattern")
});

/// Counts the bytes that [`fields`] reads, for the test that it reads none too often.
fn read(bytes: usize) {
    #[cfg(test)]
    tests::READ.set(tests::READ.get() + bytes);
    #[cfg(not(test))]
    let _ = bytes;
}

/// A quote with the backslashes before it.
#[derive(Clone, Copy, PartialEq)]
struct Quote {
    slashes: usize,
    mark: u8,
}

impl Quote {
    /// The quote at `at`, escaped or not.
    fn at(s: &str, at: usize) -> Option<Self> {
        let bytes = &s.as_bytes()[at..];
        let slashes = bytes.iter().take_while(|b| **b == b'\\').count();
        read(slashes + 1);
        let mark = *bytes.get(slashes)?;
        matches!(mark, b'"' | b'\'').then_some(Self { slashes, mark })
    }

    /// The quote that opens right before `at`, if it is not itself part of a quoted quote.
    fn before(s: &str, at: usize) -> Option<Self> {
        let text = s[..at].strip_suffix(['"', '\''])?;
        let before = text.trim_end_matches('\\');
        read(text.len() - before.len() + 1);
        (!before.ends_with(['"', '\''])).then(|| Self {
            slashes: text.len() - before.len(),
            mark: s.as_bytes()[at - 1],
        })
    }

    fn len(self) -> usize {
        self.slashes + 1
    }
}

/// The end of the text from `from` in the quote `open`, if it closes on its line. A quote
/// with more backslashes than the opening one is part of the text, but for a backslash at
/// the end of a shell's single quotes, which escapes nothing.
fn closed(s: &str, from: usize, open: Quote) -> Option<usize> {
    let level = open.slashes;
    let mut slashes = 0;
    for (i, b) in s.bytes().enumerate().skip(from) {
        read(1);
        match b {
            b'\r' | b'\n' => return None,
            b'\\' => slashes += 1,
            b if b == open.mark
                && (slashes <= level
                    || (slashes - level).is_multiple_of(2 * (level + 1))
                    || (b == b'\'' && quoted_quote(s, i + 1, Some(open)).is_some())) =>
            {
                return Some(i + 1);
            }
            _ => slashes = 0,
        }
    }
    None
}

/// A shell's quote between two fragments of one value: escaped, as in `'it'\''s'`, or in
/// quotes of the other kind, as in `'it'"'"'s'`. Tells where it ends and whether the next
/// fragment opens there. `last` is the quote of the fragment before it.
fn quoted_quote(s: &str, at: usize, last: Option<Quote>) -> Option<(usize, bool)> {
    let first = Quote::at(s, at)?;
    let inside = at + first.len();
    let mut end = inside;
    while let Some(quote) = Quote::at(s, end) {
        if quote.mark != first.mark {
            end += quote.len();
            continue;
        }
        if quote == first && end > inside {
            end += quote.len();
            let next = Quote::at(s, end);
            return Some((end, next.is_some_and(|next| next.mark != first.mark)));
        }
        break;
    }
    let opens =
        last.is_some_and(|last| first.slashes > last.slashes && Quote::at(s, inside) == Some(last));
    opens.then_some((inside, true))
}

/// Whether a quote that ends at `at` ends the value too: what follows is no part of a word.
fn value_ends(s: &str, at: usize) -> bool {
    let next = s[at..].chars().next();
    next.is_none_or(|c| c.is_whitespace() || r#",;:.)]}>"'`\=/&|"#.contains(c))
}

/// The end of the line of `at`.
fn line_end(s: &str, at: usize) -> usize {
    let end = s[at..].find(['\r', '\n']).map_or(s.len(), |n| at + n);
    read(end - at);
    end
}

/// How a value goes on after a part of it.
enum Next {
    Ends(usize),
    Word(usize),
    /// A quote opens. One that is `sure` to belong to the value takes the rest of its line
    /// if it stays open; any other is then an apostrophe.
    Opens {
        at: usize,
        sure: bool,
    },
}

/// How the value goes on at `at`, after a fragment in the quote `last` or after a word. A
/// quote there may also be the one around the whole field, which is no part of the value.
fn next(s: &str, mut at: usize, last: Option<Quote>) -> Next {
    while let Some((end, opens)) = quoted_quote(s, at, last) {
        if opens {
            return Next::Opens {
                at: end,
                sure: true,
            };
        }
        at = end;
    }
    let Some(quote) = Quote::at(s, at) else {
        return if value_ends(s, at) {
            Next::Ends(at)
        } else {
            Next::Word(at)
        };
    };
    let text = at + quote.len();
    // `$'\n'`, the shell's quotes with escapes.
    let escapes = s[..at].ends_with('$') && s[text..].starts_with('\\');
    if escapes || !value_ends(s, text) {
        return Next::Opens { at, sure: false };
    }
    // An escaped quote, then a fragment in quotes of another kind.
    match Quote::at(s, text) {
        Some(open) if open.slashes < quote.slashes && !value_ends(s, text + open.len()) => {
            Next::Opens {
                at: text,
                sure: false,
            }
        }
        _ => Next::Ends(at),
    }
}

/// The end of the text from `from` in the quote `open` around a whole field, before the
/// closing quote, and whether it has more than one of a shell's fragments. Text that stays
/// open ends with its line. With `parameters`, a quote after `=` opens a parameter's value.
fn enclosed(s: &str, from: usize, open: Quote, parameters: bool) -> (usize, bool) {
    let mut at = from;
    let mut fragments = false;
    while let Some(end) = closed(s, at, open) {
        let text = s[at..end - 1].trim_end_matches('\\');
        if parameters && text.ends_with('=') {
            match closed(s, end, open) {
                Some(end) => at = end,
                None => break,
            }
            continue;
        }
        match quoted_quote(s, end, Some(open)) {
            Some((next, true)) => {
                fragments = true;
                at = next + Quote::at(s, next).map_or(0, Quote::len);
            }
            Some((next, false)) => return (next, true),
            None => return ((at + text.len()).max(end - open.len()), fragments),
        }
    }
    (line_end(s, at), fragments)
}

/// The byte ranges of the named fields in `s`, each from its name to the end of its value.
/// A value ends at its closing quote, or at white space, a comma, a semicolon or a closing
/// bracket outside quotes; a bracket inside a word does not end it, nor does a quote. The
/// fragments that a shell joins to one word are one value. A quote that stays open ends
/// with its line. After the scheme `Digest` the value is the rest of the line, or of the
/// quotes around the header. Each name is found on its own, so no value can take the name
/// of the field after it (hgl-ai#3506).
fn fields(s: &str) -> Vec<Range<usize>> {
    // Names can share a run of schemes and a value's end. These keep the search linear in
    // the text: the last two runs, before and in a quote, and whether `Digest` is in them,
    // the last value, the last stretch without a quote, the end of the last `Digest` value,
    // and where a value ends that goes on after a word (`None`: with that word) or after a
    // fragment in quotes of so many backslashes.
    let mut runs = [(0..0, false), (0..0, false)];
    let mut value: Option<Range<usize>> = None;
    let mut plain = 0..0;
    let mut word_end = 0;
    let mut digest_end = 0;
    let mut ends: HashMap<(usize, Option<usize>), Option<usize>> = HashMap::new();
    let mut found = Vec::new();
    for name in NAME.find_iter(s) {
        let named = name.as_str().contains([':', '=']);
        let mut after_scheme = |at: usize| {
            if let Some((run, digest)) = runs.iter().find(|(run, _)| run.contains(&at)) {
                return (run.end, *digest);
            }
            let scheme = SCHEME.find(&s[at..]).map_or("", |m| m.as_str());
            read(scheme.len() + 1);
            let digest = scheme.to_ascii_lowercase().contains("digest");
            let end = at + scheme.len();
            if end > at {
                runs.swap(0, 1);
                runs[0] = (at..end, digest);
            }
            (end, digest)
        };
        let (from, mut digest) = after_scheme(name.end());
        let mut around = Quote::before(s, name.start())
            .filter(|_| named && !name.as_str().contains(['"', '\'']));
        let mut text = from;
        let known = value.clone().filter(|value| value.start == from);
        let first = match known {
            Some(_) => None,
            None => Quote::at(s, from),
        };
        if let Some(quote) = first {
            let (end, quoted_digest) = after_scheme(from + quote.len());
            if quoted_digest && !digest {
                (text, digest, around) = (end, true, Some(quote));
            }
        }
        if named && digest && name.start() >= digest_end {
            digest_end =
                around.map_or_else(|| line_end(s, text), |open| enclosed(s, text, open, true).0);
            found.push(name.start()..digest_end);
        } else if let Some(open) = around
            && let (end, true) = enclosed(s, name.end(), open, false)
        {
            found.push(name.start()..end);
        }

        let end = if let Some(value) = known {
            value.end
        } else {
            let mut at = from;
            let mut passed = Vec::new();
            let mut opens = first.map(|quote| (quote, true));
            let mut end = loop {
                if let Some((quote, sure)) = opens.take() {
                    let mut text = at + quote.len();
                    if at == from && s.as_bytes()[text..].starts_with(&[quote.mark; 2]) {
                        text += 2;
                    }
                    match closed(s, text, quote) {
                        Some(end) => {
                            let key = (end, Some(quote.slashes));
                            if let Some(Some(end)) = ends.get(&key) {
                                break *end;
                            }
                            passed.push(key);
                            match next(s, end, Some(quote)) {
                                Next::Ends(end) => break end,
                                Next::Word(word) => at = word,
                                Next::Opens { at: open, sure } => {
                                    at = open;
                                    opens = Quote::at(s, at).map(|quote| (quote, sure));
                                    continue;
                                }
                            }
                        }
                        None if sure => break line_end(s, at),
                        None => at = text,
                    }
                }
                if !plain.contains(&at) {
                    let stop = |c: char| c.is_whitespace() || ",;\"'".contains(c);
                    let mut stop = s[at..].find(stop).map_or(s.len(), |n| at + n);
                    read(stop - at + 1);
                    if s[stop..].starts_with(['"', '\'']) {
                        stop = at + s[at..stop].trim_end_matches('\\').len();
                    }
                    plain = at..stop;
                    word_end = at + s[at..stop].trim_end_matches([')', ']', '}']).len();
                }
                let stop = plain.end;
                let key = (stop, None);
                let next = match ends.get(&key) {
                    Some(Some(end)) => break *end,
                    Some(None) => Next::Ends(stop),
                    None => next(s, stop, None),
                };
                match next {
                    Next::Ends(end) if end == stop => {
                        ends.insert(key, None);
                        break if word_end > at { word_end } else { stop };
                    }
                    Next::Ends(end) => break end,
                    Next::Word(word) => at = word,
                    Next::Opens { at: open, sure } => {
                        at = open;
                        opens = Quote::at(s, at).map(|quote| (quote, sure));
                    }
                }
                passed.push(key);
            };
            ends.extend(passed.into_iter().map(|key| (key, Some(end))));
            let pair = |(open, close)| s[from..].starts_with(open) && s[end..].starts_with(close);
            if [('(', ')'), ('[', ']'), ('{', '}')].into_iter().any(pair) {
                end += 1;
            }
            value = Some(from..end);
            end
        };
        // A scheme with no name is a common word: a short word after it stays.
        let least = if named { 1 } else { 12 };
        if end - name.end() >= least {
            found.push(name.start()..end);
        }
    }
    found
}

/// The byte ranges of `shapes` and of the named fields in `s`, in order. Each is looked for
/// in the whole text and ranges that overlap become one, so a field that ends inside a
/// longer secret does not leave the rest of it readable (hgl-ai#3460).
fn spans(shapes: &[Regex], s: &str) -> Vec<Range<usize>> {
    let found = shapes.iter().flat_map(|shape| shape.find_iter(s));
    let mut found: Vec<_> = found.map(|m| m.range()).chain(fields(s)).collect();
    for m in &mut found {
        // The escaped line end before a shape stays.
        m.start += if s[m.start..].starts_with('\\') { 2 } else { 0 };
    }
    found.sort_unstable_by_key(|m| m.start);
    let mut spans: Vec<Range<usize>> = Vec::with_capacity(found.len());
    for m in found {
        match spans.last_mut() {
            Some(last) if m.start < last.end => last.end = last.end.max(m.end),
            _ => spans.push(m),
        }
    }
    spans
}

/// Put `mask` of its text in place of each range of [`spans`].
fn replace(shapes: &[Regex], s: &str, mask: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(s.len());
    let mut at = 0;
    for span in spans(shapes, s) {
        out.push_str(&s[at..span.start]);
        out.push_str(&mask(&s[span.clone()]));
        at = span.end;
    }
    out.push_str(&s[at..]);
    out
}

/// Mask known credential shapes and local home paths.
pub fn redact(s: &str) -> String {
    replace(&SENSITIVE, s, |_| "[redacted]".into())
}

/// As [`redact`], but local home paths stay, for a caller that names paths itself.
pub fn credentials(s: &str) -> String {
    replace(&SENSITIVE[..SENSITIVE.len() - 1], s, |_| {
        "[redacted]".into()
    })
}

/// Byte ranges of known credentials and local home paths in the original text.
pub fn sensitive_ranges(s: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    spans(&SENSITIVE, s).into_iter()
}

/// Render a byte range, masking overlapping credentials and any additional spans
/// mapped back to original offsets by a caller with a decoded view of the text.
pub fn redact_range(
    s: &str,
    range: Range<usize>,
    additional: impl Iterator<Item = Range<usize>>,
) -> Vec<u8> {
    let source = s.as_bytes();
    let mut out = Vec::with_capacity(range.len());
    if range.is_empty() {
        return out;
    }
    let mut masks: Vec<_> = sensitive_ranges(s)
        .take_while(|m| m.start < range.end)
        .chain(additional)
        .filter(|m| m.start < range.end && m.end > range.start)
        .collect();
    masks.sort_unstable_by_key(|m| m.start);
    let mut start = range.start;
    for m in masks {
        let mask_start = m.start.max(range.start);
        if mask_start >= start {
            out.extend_from_slice(&source[start..mask_start]);
            out.extend_from_slice(b"[redacted]");
        }
        start = start.max(m.end.min(range.end));
    }
    out.extend_from_slice(&source[start..range.end]);
    out
}

/// As [`redact`], for a diff: a secret over several rows keeps their count and markers.
pub fn redact_patch(patch: &str) -> String {
    replace(&SENSITIVE, patch, |secret| {
        let mut replacement = String::from("[redacted]");
        // Preserve the diff row markers and line count when a secret spans rows.
        for row in secret.split('\n').skip(1) {
            replacement.push('\n');
            if let Some(marker @ (' ' | '+' | '-')) = row.chars().next() {
                replacement.push(marker);
            }
            replacement.push_str("[redacted]");
        }
        replacement
    })
}

/// Characters a rendered line shows only escaped: Unicode other (control,
/// format, surrogate, private, unassigned), marks and separators but the space.
/// The regex crate's tables are pinned by `Cargo.lock`, so the set does not
/// change with the toolchain as `str::escape_debug`'s does (hgl-ai#376).
const UNPLAIN: &str = r"\p{C}\p{M}\p{Z}";

static UNPLAIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("[{UNPLAIN}&&[^ ]]")).expect("unplain class"));

static ESCAPED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r#"[{UNPLAIN}\\'"&&[^ ]]"#)).expect("escaped class"));

/// Whether [`escape`] leaves `s` unchanged but for backslashes and quotes.
pub fn is_plain(s: &str) -> bool {
    !UNPLAIN_RE.is_match(s)
}

/// Escape `s` for one line: quote backslashes and quotes, and write each
/// character [`is_plain`] rejects as `\t`, `\r`, `\n`, `\0` or `\u{hex}`.
pub fn escape(s: &str) -> String {
    ESCAPED_RE
        .replace_all(s, |m: &regex::Captures<'_>| {
            m[0].chars()
                .map(|c| match c {
                    '\\' | '\'' | '"' => format!("\\{c}"),
                    '\t' => r"\t".to_owned(),
                    '\r' => r"\r".to_owned(),
                    '\n' => r"\n".to_owned(),
                    '\0' => r"\0".to_owned(),
                    c => format!("\\u{{{:x}}}", c as u32),
                })
                .collect::<String>()
        })
        .into_owned()
}

/// Mask sensitive text, escape control characters and bound the rendered bytes.
pub fn single_line(s: &str, max_bytes: usize) -> String {
    cut(escape(&redact(s)), max_bytes)
}

/// At most `max_bytes` of a rendered line, on a character boundary.
pub fn cut(mut escaped: String, max_bytes: usize) -> String {
    if escaped.len() > max_bytes {
        let suffix = if max_bytes >= 3 { "…" } else { "" };
        let mut end = max_bytes - suffix.len();
        while !escaped.is_char_boundary(end) {
            end -= 1;
        }
        escaped.truncate(end);
        escaped.push_str(suffix);
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// The bytes that `fields` has read on this thread.
        pub(super) static READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn synthetic_stateless_token(prefix: &str) -> String {
        let header = format!("eyJ{}", "aB0_-".repeat(16));
        let payload = format!("eyJ{}", "cD1_-".repeat(66));
        let signature = format!("sig{}", "eF2_-".repeat(17));
        format!("{prefix}123456_{header}.{payload}.{signature}")
    }

    #[test]
    fn dotted_stateless_tokens_are_redacted_inline_and_in_patches() {
        for prefix in ["ghs_", "ghp_", "gho_", "ghu_", "ghr_"] {
            let tok = synthetic_stateless_token(prefix);
            assert!(tok.len() > 500, "len={}", tok.len());
            assert_eq!(redact(&tok), "[redacted]");

            let inline = format!("request rejected with {tok}.");
            let masked = redact(&inline);
            assert_eq!(masked, "request rejected with [redacted].");
            for segment in tok.split('.') {
                assert!(!masked.contains(segment), "{prefix}: {masked}");
            }
        }

        let ghs = synthetic_stateless_token("ghs_");
        let patch = format!(
            "@@ -1,3 +1,3 @@\n context\n-let old = \"ghs_foo.\";\n+let auth = \"{ghs}\";\n"
        );
        let redacted_patch = redact_patch(&patch);
        assert_eq!(
            redacted_patch,
            "@@ -1,3 +1,3 @@\n context\n-let old = \"ghs_foo.\";\n+let auth = \"[redacted]\";\n"
        );
        for segment in ghs.split('.') {
            assert!(!redacted_patch.contains(segment), "{redacted_patch}");
        }

        // Preserve existing short-token coverage (>= 12 chars after prefix).
        assert_eq!(redact("ghp_abcdefghijklmnop"), "[redacted]");
        assert_eq!(redact("ghs_123456789012"), "[redacted]");
    }

    /// The case list of hgl-ai#2982, hgl-ai#3460, hgl-ai#3506 and hgl-ai#3528.
    fn cases() -> serde_json::Value {
        serde_json::from_str(include_str!("../tests/fixtures/redaction.json")).unwrap()
    }

    #[test]
    fn the_shared_cases_are_masked() {
        let text = |case: &serde_json::Value, key: &str| case[key].as_str().unwrap().to_owned();
        for case in cases()["inline"].as_array().unwrap() {
            let (raw, masked) = (text(case, "text"), text(case, "masked"));
            assert_eq!(redact(&raw), masked, "{raw}");
            let line = redact(&format!("env: A=1 {raw}\nB=2, end"));
            assert_eq!(line, format!("env: A=1 {masked}\nB=2, end"));
        }
        for case in cases()["whole"].as_array().unwrap() {
            assert_eq!(redact(&text(case, "text")), text(case, "masked"));
        }
    }

    /// Every form of a secret beside every other one, with each text between them
    /// (hgl-ai#3506).
    #[test]
    fn no_field_shows_the_secret_of_its_neighbour() {
        let cases = cases();
        let rows = |key: &str| cases[key].as_array().unwrap();
        let text = |row: &serde_json::Value| row["text"].as_str().unwrap().to_owned();
        for (first, second) in rows("fields")
            .iter()
            .flat_map(|first| rows("fields").iter().map(move |second| (first, second)))
        {
            for between in rows("between") {
                let between = between.as_str().unwrap();
                let log = format!("A=1 {}{between}{}\nB=2, end", text(first), text(second));
                let masked = redact(&log);
                assert!(masked.starts_with("A=1 "), "{log}");
                assert!(masked.ends_with("\nB=2, end"), "{log}");
                let masks = sensitive_ranges(&log).collect::<Vec<_>>();
                for secret in [first, second]
                    .iter()
                    .flat_map(|row| row["secret"].as_array().unwrap())
                {
                    let secret = secret.as_str().unwrap();
                    assert!(!masked.contains(secret), "{log}\n{masked}");
                    for (at, _) in log.match_indices(secret) {
                        let end = at + secret.len();
                        let whole = masks.iter().any(|m| m.start <= at && end <= m.end);
                        assert!(whole, "{log}\n{masked}");
                        let part = redact_range(&log, at + 1..end, std::iter::empty());
                        assert_eq!(part, b"[redacted]", "{log}");
                    }
                }
            }
        }
    }

    #[test]
    fn credentials_leaves_home_paths_and_masks_the_rest() {
        let text = "/home/someone/x C:\\Users\\someone\\y token=fixture ghp_abcdefghijklmnop";
        assert_eq!(
            credentials(text),
            "/home/someone/x C:\\Users\\someone\\y [redacted] [redacted]"
        );
        assert_eq!(redact(text), "[redacted] [redacted] [redacted] [redacted]");
        // The value of a name is masked whole, also when it is a home path.
        assert_eq!(credentials("token=/home/someone/x"), "[redacted]");
    }

    #[test]
    fn a_name_is_a_credential_only_as_a_whole() {
        for name in ["TOKEN", "DB_PASSWORD", "AWS_SECRET_ACCESS_KEY", "seed"] {
            assert!(is_credential(name), "{name}");
        }
        for name in ["HOME", "TOKEN_COUNT", "random_seed", "x token", ""] {
            assert!(!is_credential(name), "{name}");
        }
    }

    /// A name, a run of schemes or a fragment is not read again for each name before it
    /// (hgl-ai#3533): the bytes read grow as the line does.
    #[test]
    fn a_long_line_of_names_is_read_a_fixed_number_of_times() {
        let slashes = "\\".repeat(4_000);
        for (part, tail) in [
            ("token=", ")"),
            ("token=\"", ")"),
            ("token=a'b\"", ")"),
            ("token=\\\"x", ")"),
            ("Basic ", "x"),
            ("Bearer Basic\t", "x"),
            ("token=Basic ", "x"),
            ("Authorization: Digest ", "x"),
            ("Authorization: Digest Basic ", "x"),
            ("'Authorization: Digest a=", "x"),
            ("\"Authorization: Digest a=\"", "x"),
            ("Authorization: \"Digest ", "x"),
            ("Basic ", "'a "),
            ("Basic ", "\\"),
            ("Basic ", "\"Basic "),
            ("token='a'\\''", "x"),
            ("'token=a'\\''", "x"),
            ("token='a'\"'\"'", "x"),
            ("token=a\"'\"", "x"),
            ("token=$'\\n", "x"),
            ("token=", &format!("{slashes}\"")),
            ("token=", &format!("{slashes}\"x")),
            ("token=", &format!("'a'{slashes}''b'")),
        ] {
            let line = format!(
                "{}{}",
                part.repeat(4_000),
                tail.repeat(4_000 / tail.len() + 1)
            );
            READ.set(0);
            assert!(!redact(&line).contains("token"), "{part}");
            let read = READ.get();
            assert!(read <= 12 * line.len(), "{part}: {read} of {}", line.len());
        }
    }

    #[test]
    fn every_range_of_a_shared_case_hides_its_secret() {
        for case in ["inline", "whole"]
            .iter()
            .flat_map(|k| cases()[k].as_array().unwrap().clone())
        {
            let log = format!("env: A=1 {}", case["text"].as_str().unwrap());
            for secret in case["secret"].as_array().into_iter().flatten() {
                let secret = secret.as_str().unwrap();
                let start = log.find(secret).unwrap();
                for at in start..start + secret.len() {
                    let part = |range| redact_range(&log, range, std::iter::empty());
                    assert_eq!(part(at..at + 1), b"[redacted]", "{log}");
                    assert!(part(at..log.len()).starts_with(b"[redacted]"), "{log}");
                    assert!(part(0..at + 1).ends_with(b"[redacted]"), "{log}");
                }
            }
        }
    }

    #[test]
    fn a_range_of_a_log_masks_a_prefixed_name() {
        let log = "HOME_DIR=x\nDB_PASSWORD=hunter2\nrandom_seed=42\n";
        let cut = |from: &str, to: &str| {
            let range = log.find(from).unwrap()..log.find(to).unwrap() + to.len();
            String::from_utf8(redact_range(log, range, std::iter::empty())).unwrap()
        };
        assert_eq!(cut("HOME", "=42"), "HOME_DIR=x\n[redacted]\nrandom_seed=42");
        // The excerpt starts inside the value, away from its name.
        assert_eq!(cut("ter2", "=42"), "[redacted]\nrandom_seed=42");
    }

    #[test]
    fn ordinary_prose_is_not_over_matched() {
        for prose in [
            "ghs_foo.",
            "See ghs_foo. Next sentence.",
            "ghs_foo.bar",
            "ghs_foo.bar.",
            "my_ghs_123456789012_identifier",
            "ghs_.123456789012",
        ] {
            assert_eq!(redact(prose), prose, "{prose}");
        }

        assert_eq!(
            redact("token ghs_123456789012. Next"),
            "token [redacted]. Next"
        );
        assert_eq!(
            redact("token ghs_123456789012..tail"),
            "token [redacted]..tail"
        );
    }

    #[test]
    fn single_line_bounds_and_redacts_git_errors() {
        let token = "synthetic".repeat(4);
        let tail = "é".repeat(100);
        let error = format!("git fetch failed:\n\x1b[31m remote rejected Bearer {token} {tail}");
        let diagnostic = single_line(&error, 80);
        assert!(
            diagnostic.starts_with(r"git fetch failed:\n\u{1b}[31m remote rejected [redacted] ")
        );
        assert!(!diagnostic.contains(&token));
        assert!(diagnostic.len() <= 80);
        assert!(diagnostic.ends_with('…'));
    }

    #[test]
    fn cut_keeps_within_its_bytes_on_a_character_boundary() {
        for (max, told) in [(6, "ééé"), (5, "é…"), (3, "…"), (2, "é"), (1, ""), (0, "")] {
            assert_eq!(cut("ééé".into(), max), told, "{max}");
        }
    }

    #[test]
    fn escape_is_fixed_for_marks_and_invisible_characters() {
        let raw = "a\\b'c\"d\t\r\n\0\u{1b}\u{7f}\u{85} e\u{301}\u{301}\u{200b}\u{200e}\u{202e}\u{2028}\u{a0}\u{feff}\u{fe0f}\u{e000}\u{10ffff} é";
        assert_eq!(
            escape(raw),
            r#"a\\b\'c\"d\t\r\n\0\u{1b}\u{7f}\u{85} e\u{301}\u{301}\u{200b}\u{200e}\u{202e}\u{2028}\u{a0}\u{feff}\u{fe0f}\u{e000}\u{10ffff} é"#
        );
        // A leading mark too, which `escape_debug` treats apart from the rest.
        assert_eq!(escape("\u{301}x"), r"\u{301}x");
        assert!(is_plain(r#"plain \ 'quoted' "text" é"#));
        for c in [
            "\n", "\u{301}", "\u{202e}", "\u{2028}", "\u{a0}", "\u{fe0f}",
        ] {
            assert!(!is_plain(c), "{c:?}");
            assert!(is_plain(&escape(c)));
        }
    }
}
