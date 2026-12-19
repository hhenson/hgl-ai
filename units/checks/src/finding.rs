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
}

impl Finding {
    pub fn new(rule: &'static str, file: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            file: file.into(),
            line: None,
            rule,
            message: message.into(),
        }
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
        v
    }

    fn line_text(&self) -> String {
        match self.line {
            Some(line) => format!("{}:{line}: {}: {}", self.file, self.rule, self.message),
            None => format!("{}: {}: {}", self.file, self.rule, self.message),
        }
    }
}

/// What one command found, and the fields it adds to its result.
pub struct Report {
    label: &'static str,
    findings: Vec<Finding>,
    extra: Map<String, Value>,
}

impl Report {
    pub fn new(label: &'static str) -> Self {
        Self {
            label,
            findings: Vec::new(),
            extra: Map::new(),
        }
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
        if self.findings.is_empty() {
            return Ok(Done::new(value, format!("{}: pass", self.label)));
        }
        let mut lines: Vec<String> = self.findings.iter().map(Finding::line_text).collect();
        lines.push(format!(
            "{}: {} finding(s)",
            self.label,
            self.findings.len()
        ));
        let n = self.findings.len();
        Err(
            WithValue::new(NotReady(format!("{} found {n}", self.label)), value)
                .text(lines.join("\n"))
                .into(),
        )
    }
}
