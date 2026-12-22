//! Redaction for diagnostics and model evidence.

use regex::Regex;
use std::ops::Range;
use std::sync::LazyLock;

/// One sensitive shape each. Home paths are last.
const SHAPES: [&str; 8] = [
    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
    r"\b(?:github_pat_|sk-(?:proj-|ant-)?|AIza)[A-Za-z0-9_-]{12,}",
    r"\bgh[pousr]_[A-Za-z0-9_-](?:[A-Za-z0-9_-]|\.[A-Za-z0-9_-]){11,}",
    r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b|\bS[UAON][A-Z2-7]{54,56}\b",
    // A name may have a prefix, as an environment variable has. `seed` takes none:
    // a failing test's `random_seed=42` is evidence. After such a name a Bearer
    // value is masked at any length, and so is the value of a second name.
    concat!(
        r"(?:\b(?:(?:[A-Za-z0-9_-]*[_-])?(?:password|passwd|api[_-]?key|(?:access[_-]?)?token",
        r#"|secret(?:[_-]access[_-]key)?)|seed)["']?[ \t]*[:=][ \t]*(?:Bearer[ \t]+)?)+"#,
        r#"(?:"[^"\r\n]*"|'[^'\r\n]*'|[^\s,'";]+)"#,
    ),
    r"\bBearer[ \t]+[A-Za-z0-9._~+/=-]{12,}",
    r"\b(?:https?|nats|tls)://[^\s/:@]+:[^\s/@]+@",
    r#"(?:/(?:home|Users)/|[A-Z]:\\Users\\)[^\s"'<>]+"#,
];

static SENSITIVE: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let shape = |s: &&str| Regex::new(&format!("(?is){s}")).expect("sensitive pattern");
    SHAPES.iter().map(shape).collect()
});

/// The byte ranges of `shapes` in `s`, in order. Each shape is looked for in the whole
/// text and ranges that overlap become one, so a name assignment that ends inside a
/// longer secret does not leave the rest of it readable (hgl-ai#3460).
fn spans(shapes: &[Regex], s: &str) -> Vec<Range<usize>> {
    let found = shapes.iter().flat_map(|shape| shape.find_iter(s));
    let mut found: Vec<_> = found.map(|m| m.range()).collect();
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

/// Put `mask` of its text in place of each range of `shapes`.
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

static LOCAL_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(^|[\s"'`(=\[:])/[^/\s"'`<>(),:;][^\s"'`<>(),:;]*"#).expect("path pattern")
});

/// Put a name for each configured path that is absolute, where the text has
/// it as a path or as the start of one. These can have spaces in them. A
/// relative one tells nothing about the host and can be a plain word.
///
/// Credentials go first, from the text as it is: a name in place of a path
/// can take away the word that shows one, as in `/api/token: value`.
fn name_paths(s: &str, known: &[(&std::path::Path, &str)]) -> String {
    let credentials = &SENSITIVE[..SENSITIVE.len() - 1];
    let mut s = replace(credentials, s, |_| "[redacted]".into());
    for (path, name) in known {
        let Some(path) = path.to_str().filter(|p| p.starts_with('/') && p.len() > 1) else {
            continue;
        };
        let path = regex::escape(path.trim_end_matches('/'));
        let whole = Regex::new(&format!(
            r#"(^|[\s"'`(=\[:]){path}(?P<after>$|[/\s"'`<>(),:;])"#
        ));
        if let Ok(whole) = whole {
            s = whole
                .replace_all(&s, |m: &regex::Captures<'_>| {
                    format!("{}{name}{}", &m[1], &m["after"])
                })
                .into_owned();
        }
    }
    s
}

/// One line for readers on other hosts: also without this host's paths.
/// `known` holds paths that can have spaces. The text itself stays local.
pub fn shared(s: &str, known: &[&std::path::Path], max_bytes: usize) -> String {
    let known: Vec<_> = known.iter().map(|p| (*p, "[path]")).collect();
    let s = name_paths(s, &known);
    single_line(&LOCAL_PATH.replace_all(&s, "${1}[path]"), max_bytes)
}

/// One line for this host's log. The configured paths keep a name each, since
/// a home directory is masked with all that follows it.
pub fn local(s: &str, known: &[(&std::path::Path, &str)], max_bytes: usize) -> String {
    single_line(&name_paths(s, known), max_bytes)
}

/// Mask sensitive text, escape control characters and bound the rendered bytes.
pub fn single_line(s: &str, max_bytes: usize) -> String {
    let mut escaped = escape(&redact(s));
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
pub(crate) mod tests {
    use super::*;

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

    /// The case list of hgl-ai#2982 and hgl-ai#3460. The units that mask keep this file
    /// the same.
    pub(crate) fn cases() -> serde_json::Value {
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

    #[test]
    fn shared_errors_lose_their_paths_and_keep_the_rest() {
        let root = std::path::Path::new("/srv/tester root");
        for (text, told) in [
            (
                "/srv/tester root/logs/a: No such file",
                "[path]/logs/a: No such file",
            ),
            (
                "cannot open \"/var/lib/x.json\"",
                "cannot open \\\"[path]\\\"",
            ),
            ("cap:/opt/cap (os error 2)", "cap:[path] (os error 2)"),
            ("/home/someone/x: denied", "[path]: denied"),
            (
                "body/steps/0: 1/2 of units/demo, https://forge/x",
                "body/steps/0: 1/2 of units/demo, https://forge/x",
            ),
            ("ended", "ended"),
        ] {
            assert_eq!(shared(text, &[root], 240), told);
        }
        assert!(shared(&"a ".repeat(400), &[], 240).len() <= 240);
    }

    #[test]
    fn a_configured_path_is_named_only_where_the_text_has_that_path() {
        let path = std::path::Path::new;
        for (root, text, told) in [
            // A relative root can be any word.
            ("tester", "tester restarted", "tester restarted"),
            ("token", "token=fixture", "[redacted]"),
            ("token", "token: fixture", "[redacted]"),
            ("/srv/a b", "/srv/a b/logs: denied", "[path]/logs: denied"),
            ("/srv/a b/", "in /srv/a b: denied", "in [path]: denied"),
            ("/srv/a", "/srv/ab/x: denied", "[path]: denied"),
            ("/srv/a", "https://forge/srv/a", "https://forge/srv/a"),
            ("/srv/a", "password=/srv/a", "[redacted]"),
            (
                "/srv/a",
                "repo \"/api/token: fixture\"",
                "repo \\\"[path]\\\"",
            ),
            ("/api/token", "/api/token: fixture", "[path]"),
            ("/api/token", "/api/token/a: denied", "[path]/a: denied"),
        ] {
            assert_eq!(shared(text, &[path(root)], 300), told, "{root}: {text}");
        }
        let known = [(path("/home/someone/tester root"), "[root]")];
        let text = "/home/someone/tester root/index/a: password=fixture\nis wrong";
        let told = local(text, &known, 300);
        assert_eq!(told, r"[root]/index/a: [redacted]\nis wrong");
        assert!(local(&"a ".repeat(400), &known, 300).len() <= 300);
        let known = [(path("/api/token"), "[root]")];
        let told = local("/api/token: fixture", &known, 300);
        assert_eq!(told, "/api/[redacted]");
        let told = local("/home/someone/token: fixture", &[], 300);
        assert_eq!(told, "[redacted]");
    }
}
