//! `ctest`: one result per `N/M Test #k: name .... Passed|***Failed|...` line, the failing
//! test's message from the output `--output-on-failure` prints after it, and CTest's own
//! errors.

use std::sync::LazyLock;

use regex::Regex;

use super::{Found, Outcome, Parsed, Severity, TestCase, clip, lines};

/// `N/M Test #k: name <dot padding>[reason]***Status[ reason] <time> sec`. The name can
/// hold spaces and a failure can carry text on either side of the `***` (a signal, a
/// `FAIL_REGULAR_EXPRESSION` reason), so the line splits at its dot padding and the tail
/// is classified fail-open: only `Passed` is a pass, a `Skipped`/`Disabled` status a
/// skip, and everything else a failure. The time is optional because CTest splits a long
/// reason over lines.
static RESULT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*\d+/\d+ Test\s+#\d+:\s+(?P<name>.+)\s+\.{3,}\s*(?P<tail>.*)$").unwrap()
});
static TIME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+[\d.]+\s+sec\s*$").unwrap());
static START: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*Start\s+\d+: ").unwrap());
/// Both forms: `99% tests passed, 1 tests failed out of 2803` and, with no failure,
/// `100% tests passed out of 2802`.
static TOTAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+% tests passed(?:, \d+ tests? failed)? out of \d+").unwrap());
static TELLING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(error|fail|assert|expected|abort|exception|segmentation|sanitizer)").unwrap()
});

pub fn parse(log: &[u8]) -> Parsed {
    let all = lines(log);
    let mut p = Parsed::default();
    let mut i = 0;
    while i < all.len() {
        let l = &all[i];
        let t = l.text.as_ref();
        if let Some(c) = RESULT.captures(t) {
            let tail = TIME.replace(&c["tail"], "");
            let (reason, word) = match tail.find("***") {
                Some(at) => (tail[..at].trim(), tail[at + 3..].trim()),
                None => ("", tail.trim()),
            };
            let outcome = if word == "Passed" {
                Outcome::Pass
            } else if word.starts_with("Skipped")
                || word.starts_with("Disabled")
                || word.starts_with("Not Run (Disabled)")
            {
                Outcome::Skip
            } else {
                Outcome::Fail
            };
            let status = if reason.is_empty() {
                word.to_string()
            } else {
                format!("{reason} {word}")
            };
            let mut tc = TestCase {
                xml_id: None,
                name: c["name"].to_string(),
                outcome,
                message: String::new(),
                start: l.start,
                end: l.end,
                source: None,
                group: None,
            };
            if outcome == Outcome::Fail {
                // Its output, up to the next test, start line or total.
                let mut j = i + 1;
                let mut telling = None;
                while j < all.len()
                    && !RESULT.is_match(&all[j].text)
                    && !START.is_match(&all[j].text)
                    && !TOTAL.is_match(&all[j].text)
                {
                    let s = all[j].text.trim();
                    if telling.is_none() && TELLING.is_match(s) {
                        telling = Some(s.to_string());
                    }
                    tc.end = all[j].end;
                    j += 1;
                }
                tc.message = clip(&match telling {
                    Some(s) => format!("{status}: {s}"),
                    None => status.clone(),
                });
            }
            p.tests.push(tc);
        } else if let Some(m) = t.strip_prefix("CMake Error") {
            p.push(Found::new(
                Severity::Error,
                format!("CMake Error{m}"),
                l.start,
                l.end,
            ));
        } else if t.starts_with("Unable to find executable:")
            || t.starts_with("Could not find executable")
        {
            p.push(Found::new(Severity::Error, t, l.start, l.end));
        } else if t.starts_with("No tests were found") {
            let mut f = Found::new(Severity::Error, t, l.start, l.end);
            f.code = Some("ctest".into());
            p.push(f);
        }
        i += 1;
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The status words, reasons and signal prefixes CTest 4.2 prints; the regex-failure
    /// rows are from a live probe with `FAIL_REGULAR_EXPRESSION` and
    /// `PASS_REGULAR_EXPRESSION`, the last one split over lines.
    #[test]
    fn statuses_reasons_and_signals() {
        let log = b"\
1/9 Test #1: a passing test with no failures ....................   Passed    0.01 sec
2/9 Test #2: a failed regular expression ..........***Failed  Error regular expression found in output. Regex=[boom]  0.01 sec
boom
3/9 Test #3: a missing regular expression ...***Failed  Required regular expression not found. Regex=[needle
]  0.01 sec
hay
4/9 Test #4: killed by SIGQUIT ...................SIGQUIT***Exception:   0.11 sec
5/9 Test #5: killed by SIGHUP ....................SIGHUP***Exception:   0.00 sec
6/9 Test #6: aborted .............................Subprocess aborted***Exception:   1.15 sec
7/9 Test #7: a disabled test ....................***Not Run (Disabled)   0.00 sec
8/9 Test #8: a skipped test ....................***Skipped   0.00 sec
9/9 Test #9: a test out of resources ....................***Skipped (Resource error)   0.00 sec
";
        let p = parse(log);
        let t: Vec<_> = p
            .tests
            .iter()
            .map(|t| (t.name.as_str(), t.outcome))
            .collect();
        assert_eq!(
            t,
            [
                ("a passing test with no failures", Outcome::Pass),
                ("a failed regular expression", Outcome::Fail),
                ("a missing regular expression", Outcome::Fail),
                ("killed by SIGQUIT", Outcome::Fail),
                ("killed by SIGHUP", Outcome::Fail),
                ("aborted", Outcome::Fail),
                ("a disabled test", Outcome::Skip),
                ("a skipped test", Outcome::Skip),
                ("a test out of resources", Outcome::Skip),
            ]
        );
        assert_eq!(
            p.tests[1].message,
            "Failed  Error regular expression found in output. Regex=[boom]"
        );
        assert_eq!(
            p.tests[2].message,
            "Failed  Required regular expression not found. Regex=[needle"
        );
        assert_eq!(p.tests[3].message, "SIGQUIT Exception:");
        assert_eq!(p.tests[4].message, "SIGHUP Exception:");
        assert_eq!(p.tests[5].message, "Subprocess aborted Exception:");
    }
}
