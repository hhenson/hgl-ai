//! `ctest`: one result per `N/M Test #k: name .... Passed|***Failed|...` line, the failing
//! test's message from the output `--output-on-failure` prints after it, and CTest's own
//! errors.

use std::sync::LazyLock;

use regex::Regex;

use super::{Found, Outcome, Parsed, Severity, TestCase, clip, lines};

/// A name can have spaces (every hgraph test does), so it runs up to the dot padding
/// CTest prints before the status, and the status is one of CTest's own words. A test
/// killed by a signal also names the signal before the `***`.
static RESULT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^\s*\d+/\d+ Test\s+#\d+:\s+(?P<name>.+?)\s+\.*\s*",
        r"(?P<reason>Subprocess (?:aborted|killed|terminated))?",
        r"(?P<status>\*{0,3}(?:Passed|Failed|Timeout|Skipped|Disabled|",
        r"Not Run(?: \(Disabled\))?|Exception(?::\s*\S*)?))\s+[\d.]+\s+sec\s*$"
    ))
    .unwrap()
});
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
            let word = c["status"].trim_start_matches('*').trim();
            let outcome = if word == "Passed" {
                Outcome::Pass
            } else if word.contains("Skipped") || word.contains("Disabled") {
                Outcome::Skip
            } else {
                Outcome::Fail
            };
            let status = match c.name("reason") {
                Some(reason) => format!("{} {word}", reason.as_str()),
                None => word.to_string(),
            };
            let mut tc = TestCase {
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

    /// The status words CTest 4.2 prints, including the signal a `***Exception` names.
    #[test]
    fn statuses_with_spaced_names() {
        let log = b"\
1/6 Test #1: a passing test with no failures ....................   Passed    0.01 sec
2/6 Test #2: a test killed by a signal .......................Subprocess aborted***Exception:   1.08 sec
3/6 Test #3: an exception with a detail ....................***Exception: SegFault  1.87 sec
4/6 Test #4: a timeout case ....................***Timeout   1.06 sec
5/6 Test #5: a disabled test ....................***Not Run (Disabled)   0.00 sec
6/6 Test #6: a skipped test ....................***Skipped   0.00 sec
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
                ("a test killed by a signal", Outcome::Fail),
                ("an exception with a detail", Outcome::Fail),
                ("a timeout case", Outcome::Fail),
                ("a disabled test", Outcome::Skip),
                ("a skipped test", Outcome::Skip),
            ]
        );
        assert_eq!(p.tests[1].message, "Subprocess aborted Exception:");
        assert_eq!(p.tests[2].message, "Exception: SegFault");
    }
}
