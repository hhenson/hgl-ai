//! How the tester names paths and lays out lines. The masking rule is the kit's.

use hgl_ai_kit::redact::{credentials, replace_path_matches};
pub use hgl_ai_kit::redact::{
    cut, escape, is_credential, is_plain, redact, redact_patch, redact_range, sensitive_ranges,
    single_line,
};
use regex::Regex;
use std::sync::LazyLock;

static LOCAL_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(^|[\s"'`(=\[:])/[^/\s"'`<>(),:;][^\s"'`<>(),:;]*"#).expect("path pattern")
});

/// What follows a whole path, or a whole directory of one: `/srv/x-old` is not `/srv/x`.
static AFTER_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\.*(?:$|[\s"'`<>(),:;\[\]{}|&=?\#!*\\\x1b…])|^/"#).expect("path end pattern")
});

/// Put a name for each configured path that is absolute, where the text has
/// it as a path or as the start of one. These can have spaces in them. A
/// relative one tells nothing about the host and can be a plain word.
///
/// Credentials go first, from the text as it is: a name in place of a path
/// can take away the word that shows one, as in `/api/token: value`.
fn name_paths(s: &str, known: &[(&std::path::Path, &str)]) -> String {
    let mut s = credentials(s);
    for (path, name) in known {
        let Some(path) = path.to_str() else {
            continue;
        };
        let windows = path.strip_prefix(r"\\?\").unwrap_or(path);
        let drive = matches!(windows.as_bytes(), [letter, b':', b'\\' | b'/', ..] if letter.is_ascii_alphabetic());
        let path = if drive {
            windows.trim_end_matches(['/', '\\'])
        } else {
            path.trim_end_matches('/')
        };
        let drive_root = drive && path.len() == 2;
        let pattern;
        let matches: Box<dyn Iterator<Item = _>> = if drive {
            let body = path
                .split(['/', '\\'])
                .map(regex::escape)
                .collect::<Vec<_>>()
                .join(r"[/\\]");
            let separator = if drive_root { r"[/\\]" } else { "" };
            let Ok(compiled) = Regex::new(&format!(r"(?i)(?:\\\\\?\\)?{body}{separator}")) else {
                continue;
            };
            pattern = compiled;
            Box::new(pattern.find_iter(&s).map(|m| m.range()))
        } else if path.starts_with('/') {
            Box::new(
                s.match_indices(path)
                    .map(|(start, _)| start..start + path.len()),
            )
        } else {
            continue;
        };
        if let Some(named) = replace_path_matches(&s, matches, |span| {
            if drive_root {
                Some((span.end - 1, *name))
            } else {
                AFTER_PATH
                    .is_match(&s[span.end..])
                    .then_some((span.end, *name))
            }
        }) {
            s = named;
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

/// Several lines for readers on other hosts: masked as one text, and what a line would not
/// show plainly is escaped. Quotes and backslashes stay, so doing it again changes nothing.
pub fn lines(s: &str) -> String {
    let masked = redact(s);
    let plain = |line: &str| {
        if is_plain(line) {
            return line.to_owned();
        }
        let mut shown = String::with_capacity(line.len());
        let mut buf = [0; 4];
        for c in line.chars() {
            let c: &str = c.encode_utf8(&mut buf);
            if is_plain(c) {
                shown.push_str(c);
            } else {
                shown.push_str(&escape(c));
            }
        }
        shown
    };
    masked.split('\n').map(plain).collect::<Vec<_>>().join("\n")
}

/// [`lines`], with `[path]` for each of the paths `known`. What a test printed is
/// evidence, so its other paths stay.
pub fn shared_lines(s: &str, known: &[&std::path::Path]) -> String {
    let known: Vec<_> = known.iter().map(|p| (*p, "[path]")).collect();
    lines(&name_paths(s, &known))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_escape_only_what_a_line_would_not_show() {
        let raw = "it's \"a\\b\" é\n\ttoken=fixture\r\n\u{1b}[31me\u{301}\u{301}\u{a0}x\n";
        let told = concat!(
            r#"it's "a\b" é"#,
            "\n",
            r"\t[redacted]\r",
            "\n",
            r"\u{1b}[31me\u{301}\u{301}\u{a0}x",
            "\n",
        );
        assert_eq!(lines(raw), told);
        assert_eq!(lines(told), told);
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

    /// hgl-ai#3196
    #[test]
    fn each_configured_path_in_a_printed_text_is_named() {
        let root = std::path::Path::new("/srv/a");
        for (text, told) in [
            (
                "cc -I/srv/a/include -L/srv/a",
                "cc -I[path]/include -L[path]",
            ),
            ("-isystem/srv/a/x", "-isystem[path]/x"),
            ("-Wl,-rpath,/srv/a/lib", "-Wl,-rpath,[path]/lib"),
            ("/srv/a /srv/a/logs", "[path] [path]/logs"),
            ("/srv/a:/srv/a:/srv/a/x", "[path]:[path]:[path]/x"),
            ("/srv/a\n/srv/a\n", "[path]\n[path]\n"),
            (r#""x\n/srv/a\n-I/srv/a""#, r#""x\n[path]\n-I[path]""#),
            (
                "file:///srv/a/x @/srv/a/args",
                "file://[path]/x @[path]/args",
            ),
            ("in /srv/a. {/srv/a}", "in [path]. {[path]}"),
        ] {
            assert_eq!(shared_lines(text, &[root]), told, "{text}");
            assert_eq!(shared_lines(told, &[root]), told);
        }
        for other in [
            "https://forge/srv/a/x https://my-forge:80/srv/a",
            "/mnt/srv/a -I/mnt/srv/a demo/srv/a ./srv/a ../srv/a",
            "/srv/ab /srv/a-old/x /srv/a.live/x -I/srv/ab",
            "/usr/include/x.h",
        ] {
            assert_eq!(shared_lines(other, &[root]), other);
        }
    }

    /// hgl-ai#3196
    #[test]
    fn a_long_list_of_configured_paths_is_searched_once() {
        // A look back from each path to the start of the word would not end in a test's time.
        let root = std::path::Path::new("/srv/a");
        for (part, told) in [
            ("/srv/a:", "[path]:"),
            ("-I/srv/a,", "-I[path],"),
            ("/mnt/srv/a:", "/mnt/srv/a:"),
            ("/srv/ab", "/srv/ab"),
        ] {
            let list = shared_lines(&part.repeat(200_000), &[root]);
            assert!(list == told.repeat(200_000), "{part}");
        }
        // The path before is still seen: these go on from it.
        for text in ["/mnt/srv/a/srv/a", "/mnt/srv/a-I/srv/a"] {
            assert_eq!(shared_lines(text, &[root]), text);
        }
        // What is left of the word before is no start of one, whatever the root ends with.
        let root = std::path::Path::new("/srv/test-");
        for (text, told) in [
            ("/srv/test-old/srv/test-/x", "/srv/test-old/srv/test-/x"),
            ("/srv/test-/x -old/srv/test-/x", "[path]/x -old[path]/x"),
        ] {
            assert_eq!(shared_lines(text, &[root]), told);
        }
        let root = std::path::Path::new("/srv");
        assert_eq!(
            shared_lines("file://srv/srv/x", &[root]),
            "file://srv[path]/x"
        );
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
