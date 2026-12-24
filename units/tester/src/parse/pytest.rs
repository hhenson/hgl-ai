//! `pytest`'s own output: a result for each test it names as failed or in error, with the
//! byte range of its section, and the counts of its last line. It names no passed test
//! unless asked, so those are counts alone.

use std::sync::LazyLock;

use regex::Regex;

use super::{Outcome, Parsed, TestCase, clip, lines};

/// `=== FAILURES ===`, `=== ERRORS ===`, `=== short test summary info ===`.
static PART: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^=+ (?P<title>.+?) =+$").unwrap());
/// `___ TestGroup.test_name[a b] ___`, `___ ERROR at setup of test_name ___`. A traceback
/// has lines of `_ _ _` between its frames.
static SECTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^_+ (?:ERROR (?:at (?:setup|teardown) of|collecting) )?(?P<name>.*[^_ ].*?) _+$")
        .unwrap()
});
/// A line of the summary: the node id, and why if there is room for it.
static NAMED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:FAILED|ERROR) (?P<id>[^\[]+?(?:\[.*?\])?)(?: - (?P<why>.*))?$").unwrap()
});
/// `=== 2 failed, 1 passed, 1 error in 0.02s ===`, with `-q` without the frame.
static TOTAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:=+ )?(?P<counts>\d+ [a-z]+(?:, \d+ [a-z]+)*) in \d[\d.]*s\b.*$").unwrap()
});

#[derive(Default, PartialEq)]
enum Part {
    #[default]
    Other,
    Sections,
    Summary,
}

/// One run of `pytest`, up to its total.
#[derive(Default)]
struct Session {
    part: Part,
    /// By heading. Two files can have a test of one name.
    sections: Vec<(String, u64, u64)>,
    /// By node id, with why.
    named: Vec<(String, String, u64, u64)>,
}

impl Session {
    /// The failed tests: those of the summary, each with its section, then the sections
    /// that no summary names.
    fn failures(mut self) -> Vec<TestCase> {
        let mut tests = Vec::new();
        for (id, why, mut start, mut end) in self.named {
            let heading = match id.split_once("::") {
                Some((_, name)) => name.replace("::", "."),
                None => id.clone(),
            };
            if let Some(i) = self.sections.iter().position(|s| s.0 == heading) {
                (_, start, end) = self.sections.remove(i);
            }
            tests.push((id, why, start, end));
        }
        let rest = self.sections.into_iter();
        tests.extend(rest.map(|(name, start, end)| (name, String::new(), start, end)));
        let failed = |(name, why, start, end): (String, String, u64, u64)| TestCase {
            xml_id: None,
            name,
            outcome: Outcome::Fail,
            message: clip(&why),
            start,
            end,
            source: None,
            group: None,
        };
        tests.into_iter().map(failed).collect()
    }
}

pub fn parse(log: &[u8]) -> Parsed {
    let mut p = Parsed::default();
    let mut now = Session::default();
    for l in lines(log) {
        let t = l.text.as_ref();
        if let Some(c) = TOTAL.captures(t) {
            let tests = std::mem::take(&mut now).failures();
            let mut failed = 0;
            for count in c["counts"].split(", ") {
                let (n, word) = count.split_once(' ').unwrap_or_default();
                let n: u64 = n.parse().unwrap_or(0);
                match word {
                    "passed" => p.unnamed.0 += n,
                    "failed" | "error" | "errors" => failed += n,
                    "skipped" => p.unnamed.2 += n,
                    _ => {}
                }
            }
            p.unnamed.1 += failed.saturating_sub(tests.len() as u64);
            p.tests.extend(tests);
        } else if let Some(c) = PART.captures(t) {
            now.part = match &c["title"] {
                "FAILURES" | "ERRORS" => Part::Sections,
                "short test summary info" => Part::Summary,
                _ => Part::Other,
            };
        } else if now.part == Part::Sections {
            if let Some(c) = SECTION.captures(t) {
                now.sections.push((c["name"].to_owned(), l.start, l.end));
            } else if let Some(open) = now.sections.last_mut() {
                open.2 = l.end;
            }
        } else if now.part == Part::Summary
            && let Some(c) = NAMED.captures(t)
        {
            let why = c.name("why").map_or("", |w| w.as_str());
            now.named
                .push((c["id"].to_owned(), why.to_owned(), l.start, l.end));
        }
    }
    // One that was cut off has no total.
    p.tests.extend(now.failures());
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(p: &Parsed) -> Vec<(&str, &str)> {
        let row = |t: &TestCase| (t.outcome == Outcome::Fail).then_some(());
        assert!(p.tests.iter().all(|t| row(t).is_some()));
        let tests = p.tests.iter();
        tests
            .map(|t| (t.name.as_str(), t.message.as_str()))
            .collect()
    }

    #[test]
    fn each_failed_test_has_its_name_and_its_section() {
        let log = include_bytes!("../../tests/fixtures/pytest.txt");
        let p = parse(log);
        assert_eq!(
            named(&p),
            [
                ("test_demo.py::test_sums", "assert [1, 2] == [1, 3]"),
                (
                    "test_demo.py::TestGroup::test_param[a b]",
                    "ValueError: no a b"
                ),
                (
                    "test_demo.py::test_setup",
                    "RuntimeError: fixture is broken"
                ),
            ]
        );
        // The fourth failed count is none: all three have a name.
        assert_eq!(p.unnamed, (1, 0, 1));
        let text = |i: usize| {
            let t = &p.tests[i];
            std::str::from_utf8(&log[t.start as usize..t.end as usize]).unwrap()
        };
        assert!(text(0).contains(" test_sums __") && text(0).ends_with("\na printed line"));
        assert!(text(1).contains(" TestGroup.test_param[a b] __"));
        assert!(text(1).ends_with("test_demo.py:12: ValueError"));
        assert!(text(2).contains("ERROR at setup of test_setup"));
        assert!(text(2).ends_with("test_demo.py:14: RuntimeError"));
    }

    #[test]
    fn a_log_without_sections_or_without_a_summary_still_names_its_tests() {
        let quiet = b".FE\n=== short test summary info ===\n\
            FAILED a.py::test_x[1 - 2] - assert [1] == [2]\nERROR b.py\n\
            2 failed, 3 passed, 1 error in 0.01s\n";
        let p = parse(quiet);
        let want = [("a.py::test_x[1 - 2]", "assert [1] == [2]"), ("b.py", "")];
        assert_eq!(named(&p), want);
        assert_eq!(p.unnamed, (3, 1, 0));

        let bare = b"=== FAILURES ===\n____ test_x ____\nframe\n_ _ _ _ _ _\nframe\n\
            === 1 failed in 61.20s (0:01:01) ===\n";
        let p = parse(bare);
        assert_eq!(named(&p), [("test_x", "")]);
        assert_eq!((p.tests[0].start, p.unnamed), (17, (0, 0, 0)));
    }
}
