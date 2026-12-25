//! A finding names the rule and the file (`cmd.checks.*.v1`), and the report of one run.

use hgl_ai_kit::command::{Done, NotReady, WithValue};
use serde_json::{Map, Value, json};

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
    label: &'static str,
    notes: Vec<String>,
    findings: Vec<Finding>,
    extra: Map<String, Value>,
}

impl Report {
    pub fn new(label: &'static str) -> Self {
        Self {
            label,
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
        self.findings.push(finding);
    }

    pub fn extend(&mut self, findings: impl IntoIterator<Item = Finding>) {
        self.findings.extend(findings);
    }

    /// A field of the result beside the findings (`areas`, `compared`).
    pub fn set(&mut self, key: &str, value: Value) {
        self.extra.insert(key.to_owned(), value);
    }

    pub fn findings(&self) -> &[Finding] {
        &self.findings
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
}
