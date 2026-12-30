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
/// `=== 2 failed, 1 passed, 1 error in 0.02s ===`, with `-q` without the frame.
static TOTAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:=+ )?(?P<counts>\d+ [a-z]+(?:, \d+ [a-z]+)*) in \d[\d.]*s\b.*$").unwrap()
});

#[derive(Default, PartialEq)]
enum Part {
    #[default]
    Other,
    Sections(bool, usize),
    Summary,
}

/// One run of `pytest`, up to its total.
#[derive(Default)]
struct Session {
    part: Part,
    /// By heading. Two files can have a test of one name.
    sections: Vec<(String, u64, u64, bool)>,
    /// Each summary entry before splitting the node ID from its reason.
    named: Vec<(String, u64, u64, bool)>,
}

impl Session {
    /// The failed tests: those of the summary, each with its section, then the sections
    /// that no summary names.
    fn failures(mut self) -> Vec<TestCase> {
        let mut tests = Vec::new();
        for (text, mut start, mut end, error) in self.named {
            let first = text.split_once(" - ").map_or(text.as_str(), |(id, _)| id);
            let node_end = first.find('[').unwrap_or(first.len());
            let node = &text[..node_end];
            let heading = match node.split_once("::") {
                Some((_, name)) => name.replace("::", "."),
                None => node.to_owned(),
            };
            let section = self
                .sections
                .iter()
                .enumerate()
                .filter_map(|(i, section)| {
                    if section.3 != error {
                        return None;
                    }
                    let parameter = section.0.strip_prefix(&heading)?;
                    let rest = text[node_end..].strip_prefix(parameter)?;
                    (rest.is_empty() || rest.starts_with(" - "))
                        .then_some((i, text.len() - rest.len()))
                })
                .max_by_key(|&(i, split)| (split, std::cmp::Reverse(i)));

            let split = if let Some((i, split)) = section {
                (_, start, end, _) = self.sections.remove(i);
                Some(split)
            } else {
                summary_reason(&text)
            };
            let (id, why) = split.map_or((text.as_str(), ""), |i| {
                (&text[..i], text.get(i + 3..).unwrap_or(""))
            });
            tests.push((id.to_owned(), why.to_owned(), start, end));
        }
        let rest = self.sections.into_iter();
        tests.extend(rest.map(|(name, start, end, _)| (name, String::new(), start, end)));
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

/// Without a heading, a balanced bracket expression in the reason does not
/// close the parameter. An extra closing bracket at a separator or at the
/// end can belong to the parameter itself.
fn summary_reason(text: &str) -> Option<usize> {
    let first = text.find(" - ")?;
    let Some(open) = text[..first].find('[') else {
        return Some(first);
    };
    let mut depth = 0;
    let mut reason = None;
    for (offset, byte) in text.bytes().enumerate().skip(open) {
        match byte {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                let end = offset + 1;
                if depth <= 0 && text[end..].starts_with(" - ") {
                    if reason.is_none() || depth < 0 {
                        reason = Some(end);
                    }
                    depth = 0;
                } else if depth < 0 && end == text.len() {
                    return None;
                }
            }
            _ => {}
        }
    }
    reason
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
                "FAILURES" => Part::Sections(false, now.sections.len()),
                "ERRORS" => Part::Sections(true, now.sections.len()),
                "short test summary info" => Part::Summary,
                _ => Part::Other,
            };
        } else if let Part::Sections(error, first) = now.part {
            if let Some(c) = SECTION.captures(t) {
                now.sections
                    .push((c["name"].to_owned(), l.start, l.end, error));
            } else if let Some(open) = now.sections[first..].last_mut() {
                open.2 = l.end;
            }
        } else if now.part == Part::Summary
            && let Some((kind @ ("FAILED" | "ERROR"), text)) = t.split_once(' ')
            && !text.is_empty()
        {
            now.named
                .push((text.to_owned(), l.start, l.end, kind == "ERROR"));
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
    fn parameterized_ids_keep_their_separators_and_ranges() {
        let log = b"=== FAILURES ===\n___ TestGroup.test_x[a::b] ___\nE   boom\n\
            === short test summary info ===\nFAILED a.py::TestGroup::test_x[a::b] - boom\n\
            === 1 failed, 1 passed in 0.01s ===\n";
        let p = parse(log);
        assert_eq!(named(&p), [("a.py::TestGroup::test_x[a::b]", "boom")]);
        assert_eq!(p.unnamed, (1, 0, 0));
        let t = &p.tests[0];
        assert_eq!(
            &log[t.start as usize..t.end as usize],
            b"___ TestGroup.test_x[a::b] ___\nE   boom"
        );

        let log = b"=== short test summary info ===\nFAILED a.py::test_x[a] - b] - boom\n\
            === 1 failed, 1 passed in 0.01s ===\n";
        let p = parse(log);
        assert_eq!(named(&p), [("a.py::test_x[a] - b]", "boom")]);
        assert_eq!(p.unnamed, (1, 0, 0));
        let t = &p.tests[0];
        assert_eq!(
            &log[t.start as usize..t.end as usize],
            b"FAILED a.py::test_x[a] - b] - boom"
        );
    }

    #[test]
    fn parameter_boundaries_survive_brackets_in_reasons_and_omitted_reasons() {
        let section = "___ test_x[1] ___\nE   assert a[0] - b == 0";
        let summary = "=== short test summary info ===\n\
            FAILED a.py::test_x[1] - assert a[0] - b == 0\n\
            FAILED a.py::test_x[a] - b]\n\
            === 2 failed, 1 passed in 0.01s ===\n";
        for prefix in [String::new(), format!("=== FAILURES ===\n{section}\n")] {
            let log = format!("{prefix}{summary}");
            let p = parse(log.as_bytes());
            assert_eq!(
                named(&p),
                [
                    ("a.py::test_x[1]", "assert a[0] - b == 0"),
                    ("a.py::test_x[a] - b]", "")
                ]
            );
            assert_eq!(p.unnamed, (1, 0, 0));
            let t = &p.tests[0];
            let expected = if prefix.is_empty() {
                "FAILED a.py::test_x[1] - assert a[0] - b == 0"
            } else {
                section
            };
            assert_eq!(&log[t.start as usize..t.end as usize], expected);
            let t = &p.tests[1];
            assert_eq!(
                &log[t.start as usize..t.end as usize],
                "FAILED a.py::test_x[a] - b]"
            );
        }
    }

    #[test]
    fn equal_headings_match_by_kind_in_either_summary_order() {
        let failed = "FAILED b.py::test_x - failure\n";
        let error = "ERROR a.py::test_x - setup\n";
        for summary in [[failed, error], [error, failed]] {
            let log = format!(
                "=== ERRORS ===\n___ ERROR at setup of test_x ___\nE   setup trace\n\
                 === FAILURES ===\n___ test_x ___\nE   failure trace\n\
                 === short test summary info ===\n{}{}=== 1 failed, 1 error in 0.01s ===\n",
                summary[0], summary[1],
            );
            let p = parse(log.as_bytes());
            assert_eq!(p.tests.len(), 2);
            assert_eq!(p.unnamed, (0, 0, 0));
            for (name, message, section) in [
                (
                    "a.py::test_x",
                    "setup",
                    "___ ERROR at setup of test_x ___\nE   setup trace",
                ),
                (
                    "b.py::test_x",
                    "failure",
                    "___ test_x ___\nE   failure trace",
                ),
            ] {
                let t = p.tests.iter().find(|t| t.name == name).unwrap();
                assert_eq!(t.message, message);
                assert_eq!(&log[t.start as usize..t.end as usize], section);
            }
        }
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
