//! A finding names the rule and the file (`cmd.checks.*.v1`), and the report of one run.

use hgl_ai_kit::command::{Done, NotReady, WithValue};
use serde_json::{Map, Value, json};

/// The rules of `command`, which `--rule` may name; `None` for one that has no `--rule`.
/// A report refuses in a debug build a finding of a rule that is not here.
pub fn rules(command: &str) -> Option<&'static [&'static str]> {
    Some(match command {
        "change" => &[
            "one-area",
            "unit-name",
            "test-sleeps",
            "test-time",
            "new-copy",
            "release-workflow",
        ],
        "contracts" => &[
            "not-json",
            "no-example",
            "field-removed",
            "required-added",
            "stricter",
            "closed-list",
            "open-list",
            "level",
            "example-changed",
            "version-count",
            "version-ref",
            "version-in-use",
            "own-version",
        ],
        "units" => &[
            "unit-toml",
            "lib-toml",
            "library",
            "unknown-contract",
            "unprovided",
            "recipe",
            "tests",
            "release-list",
            "lock-source",
            "lock-lag",
            "unit-read",
            "untyped-read",
            "release-workflow",
            "script",
            "service-setting",
            "version-limit",
            "reader-behind",
        ],
        "literals" => &["deployment-literal"],
        "layers" => &[
            "layer-head",
            "layer-form",
            "layer-record",
            "layer-line",
            "layer-glossary",
            "layer-cap",
            "layer-near-cap",
        ],
        "skills" => &[
            "skill-head",
            "skill-size",
            "skill-links",
            "skill-commands",
            "skill-plain",
            "skill-keeper",
            "skill-mirror",
        ],
        _ => return None,
    })
}

/// One thing a rule refused.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Finding {
    pub file: String,
    pub line: Option<usize>,
    pub rule: &'static str,
    pub message: String,
    /// Reported, and does not fail the run.
    pub advisory: bool,
}

impl Finding {
    pub fn new(rule: &'static str, file: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            file: file.into(),
            line: None,
            rule,
            message: message.into(),
            advisory: false,
        }
    }

    /// A finding that is reported and does not fail the run (`unprovided`, `lock-lag`).
    pub fn advisory(mut self) -> Self {
        self.advisory = true;
        self
    }

    pub fn at(mut self, line: usize) -> Self {
        self.line = Some(line);
        self
    }

    fn value(&self) -> Value {
        let mut v = json!({ "rule": self.rule, "file": self.file, "message": self.message });
        if let Some(line) = self.line {
            v["line"] = json!(line);
        }
        if self.advisory {
            v["advisory"] = json!(true);
        }
        v
    }

    fn line_text(&self) -> String {
        let note = if self.advisory { " (advisory)" } else { "" };
        match self.line {
            Some(line) => format!(
                "{}:{line}: {}{note}: {}",
                self.file, self.rule, self.message
            ),
            None => format!("{}: {}{note}: {}", self.file, self.rule, self.message),
        }
    }
}

/// What one command found, and the fields it adds to its result.
pub struct Report {
    label: String,
    notes: Vec<String>,
    findings: Vec<Finding>,
    extra: Map<String, Value>,
}

impl Report {
    pub fn new(label: &'static str) -> Self {
        Self {
            label: label.to_owned(),
            notes: Vec::new(),
            findings: Vec::new(),
            extra: Map::new(),
        }
    }

    /// A line printed before the findings, also where the run passes (such as each layer's
    /// token count and cap).
    pub fn note(&mut self, line: impl Into<String>) {
        self.notes.push(line.into());
    }

    pub fn push(&mut self, finding: Finding) {
        debug_assert!(
            rules(&self.label).is_none_or(|rules| rules.contains(&finding.rule)),
            "{} is not in the rules of {}",
            finding.rule,
            self.label
        );
        self.findings.push(finding);
    }

    pub fn extend(&mut self, findings: impl IntoIterator<Item = Finding>) {
        for finding in findings {
            self.push(finding);
        }
    }

    /// A field of the result beside the findings (`areas`, `compared`).
    pub fn set(&mut self, key: &str, value: Value) {
        self.extra.insert(key.to_owned(), value);
    }

    pub fn findings(&self) -> &[Finding] {
        &self.findings
    }

    /// Keep only the findings of `rules`, for the result and the exit; all of them where
    /// `rules` is empty. The last line then names the rules, so that a pass of some rules
    /// does not read as a pass of the command.
    pub fn only(mut self, rules: &[String]) -> Self {
        if !rules.is_empty() {
            self.findings.retain(|f| rules.iter().any(|r| r == f.rule));
            let mut seen = std::collections::BTreeSet::new();
            let distinct: Vec<_> = rules
                .iter()
                .map(String::as_str)
                .filter(|rule| seen.insert(*rule))
                .collect();
            self.label = format!("{} (only {})", self.label, distinct.join(", "));
        }
        self
    }

    /// Exit 0 with the result where nothing was found; else exit 3 (a gate is not met)
    /// with the same result.
    pub fn finish(mut self) -> anyhow::Result<Done> {
        self.findings.sort();
        self.findings.dedup();
        let mut rules: Vec<&str> = self.findings.iter().map(|f| f.rule).collect();
        let mut files: Vec<&str> = self.findings.iter().map(|f| f.file.as_str()).collect();
        files.sort_unstable();
        files.dedup();
        rules.sort_unstable();
        rules.dedup();
        let mut value = Map::new();
        value.insert(
            "findings".into(),
            Value::Array(self.findings.iter().map(Finding::value).collect()),
        );
        value.insert("rules".into(), json!(rules));
        value.insert("files".into(), json!(files));
        value.extend(self.extra);
        let value = Value::Object(value);
        let failing = self.findings.iter().filter(|f| !f.advisory).count();
        let mut lines = self.notes;
        lines.extend(self.findings.iter().map(Finding::line_text));
        if failing == 0 {
            if self.findings.is_empty() {
                lines.push(format!("{}: pass", self.label));
            } else {
                lines.push(format!(
                    "{}: pass, with {} advisory finding(s)",
                    self.label,
                    self.findings.len()
                ));
            }
            return Ok(Done::new(value, lines.join("\n")));
        }
        lines.push(format!("{}: {failing} finding(s)", self.label));
        let n = failing;
        Err(
            WithValue::new(NotReady(format!("{} found {n}", self.label)), value)
                .text(lines.join("\n"))
                .into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::command::{EXIT_NOT_READY, exit_code_for};

    #[test]
    fn an_advisory_finding_is_reported_and_does_not_fail_the_run() {
        let mut report = Report::new("units");
        report.push(Finding::new("unprovided", "units/a/unit.toml", "x").advisory());
        let done = report.finish().expect("only advisory findings: exit 0");
        assert_eq!(done.value["rules"], json!(["unprovided"]));
        assert_eq!(done.value["findings"][0]["advisory"], json!(true));
        assert!(done.text.contains("(advisory)"), "{}", done.text);

        let mut mixed = Report::new("units");
        mixed.push(Finding::new("unprovided", "units/a/unit.toml", "x").advisory());
        mixed.push(Finding::new("recipe", "units/a/recipe.toml", "y"));
        let error = mixed
            .finish()
            .expect_err("a finding that is not advisory fails");
        let value = &error.downcast_ref::<WithValue>().unwrap().value;
        assert_eq!(value["rules"], json!(["recipe", "unprovided"]));
    }

    /// The README's table of commands names the rules that `--rule` takes, and no other.
    #[test]
    fn the_readme_lists_the_rules_of_each_command() {
        let readme = include_str!("../README.md");
        for command in [
            "change",
            "contracts",
            "units",
            "literals",
            "layers",
            "skills",
        ] {
            let row = readme
                .lines()
                .find_map(|line| line.strip_prefix(&format!("| `{command}` | ")))
                .unwrap();
            let named: Vec<_> = row
                .split('`')
                .skip(1)
                .step_by(2)
                .filter(|name| !name.contains('.'))
                .collect();
            assert_eq!(named, rules(command).unwrap(), "{command}");
        }
        assert_eq!(rules("settings"), None);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "recpie is not in the rules of units")]
    fn a_finding_of_an_unlisted_rule_is_a_fault() {
        Report::new("units").push(Finding::new("recpie", "units/a/recipe.toml", "x"));
    }

    /// One advisory finding and two that fail.
    fn mixed() -> Report {
        let mut report = Report::new("units");
        report.push(Finding::new("unprovided", "units/a/unit.toml", "x").advisory());
        report.push(Finding::new("recipe", "units/a/recipe.toml", "y"));
        report.push(Finding::new("tests", "units/b/tests.toml", "z"));
        report.set("areas", json!(["units/a"]));
        report
    }

    fn only(rules: &[&str]) -> anyhow::Result<Done> {
        let rules: Vec<String> = rules.iter().map(|r| (*r).to_owned()).collect();
        mixed().only(&rules).finish()
    }

    /// The printed JSON and text of a run that a finding fails.
    fn failed(run: anyhow::Result<Done>) -> (Value, String) {
        let error = run.expect_err("a finding fails the run");
        assert_eq!(exit_code_for(&error), EXIT_NOT_READY);
        let with = error.downcast::<WithValue>().unwrap();
        (with.value, with.text)
    }

    #[test]
    fn only_keeps_the_findings_of_the_named_rules() {
        let (value, text) = failed(only(&["recipe"]));
        assert_eq!(
            value,
            json!({
                "findings": [
                    { "rule": "recipe", "file": "units/a/recipe.toml", "message": "y" }
                ],
                "rules": ["recipe"],
                "files": ["units/a/recipe.toml"],
                "areas": ["units/a"],
            })
        );
        assert_eq!(
            text,
            "units/a/recipe.toml: recipe: y\nunits (only recipe): 1 finding(s)"
        );

        assert_eq!(failed(only(&["recipe", "recipe"])), (value, text));

        let (value, text) = failed(only(&["tests", "recipe", "tests"]));
        assert!(text.ends_with("units (only tests, recipe): 2 finding(s)"));
        assert_eq!(value["rules"], json!(["recipe", "tests"]));
        assert_eq!(value["findings"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn only_counts_the_named_rules_toward_the_exit() {
        let done = only(&["unprovided"]).expect("an advisory finding does not fail");
        assert_eq!(done.value["rules"], json!(["unprovided"]));
        assert_eq!(done.value["findings"][0]["advisory"], json!(true));
        assert!(
            done.text
                .ends_with("units (only unprovided): pass, with 1 advisory finding(s)"),
            "{}",
            done.text
        );

        let done = only(&["lock-lag"]).expect("no finding of the rule");
        assert_eq!(done.value["findings"], json!([]));
        assert_eq!(done.value["files"], json!([]));
        assert_eq!(done.text, "units (only lock-lag): pass");
    }

    #[test]
    fn only_with_no_rule_changes_nothing() {
        assert_eq!(failed(only(&[])), failed(mixed().finish()));
        assert!(failed(only(&[])).1.ends_with("units: 2 finding(s)"));
    }
}
