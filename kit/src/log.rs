//! One log format for every unit: a JSON object a line on standard error, with the
//! time, the unit, the level and the message first, then the fields.

use std::io::Write;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::clock::Clock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

#[derive(Clone)]
enum Sink {
    Stderr,
    Buffer(Arc<Mutex<Vec<String>>>),
}

/// A unit's log.
#[derive(Clone)]
pub struct Log {
    unit: String,
    clock: Arc<dyn Clock>,
    sink: Sink,
}

impl Log {
    pub fn new(unit: &str, clock: Arc<dyn Clock>) -> Self {
        Self {
            unit: unit.to_owned(),
            clock,
            sink: Sink::Stderr,
        }
    }

    /// A log that keeps its lines, for a test to read.
    pub fn buffer(unit: &str, clock: Arc<dyn Clock>) -> (Self, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let log = Self {
            unit: unit.to_owned(),
            clock,
            sink: Sink::Buffer(lines.clone()),
        };
        (log, lines)
    }

    pub fn info(&self, msg: &str, fields: &[(&str, Value)]) {
        self.line(Level::Info, msg, fields);
    }

    pub fn warn(&self, msg: &str, fields: &[(&str, Value)]) {
        self.line(Level::Warn, msg, fields);
    }

    pub fn error(&self, msg: &str, fields: &[(&str, Value)]) {
        self.line(Level::Error, msg, fields);
    }

    pub fn line(&self, level: Level, msg: &str, fields: &[(&str, Value)]) {
        let text = format(
            &self.unit,
            &self
                .clock
                .now()
                .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
            level,
            msg,
            fields,
        );
        match &self.sink {
            // A log that cannot be written stops nothing.
            Sink::Stderr => drop(writeln!(std::io::stderr().lock(), "{text}")),
            Sink::Buffer(lines) => lines.lock().unwrap_or_else(|e| e.into_inner()).push(text),
        }
    }
}

/// One line of the format. A field cannot take the place of the four that lead.
pub fn format(unit: &str, time: &str, level: Level, msg: &str, fields: &[(&str, Value)]) -> String {
    let json = |v: &Value| v.to_string();
    let mut line = format!(
        "{{\"time\":{},\"unit\":{},\"level\":\"{}\",\"msg\":{}",
        json(&time.into()),
        json(&unit.into()),
        level.as_str(),
        json(&msg.into()),
    );
    let mut seen = vec!["time", "unit", "level", "msg"];
    for (k, v) in fields {
        if !seen.contains(k) {
            seen.push(k);
            line.push_str(&format!(",{}:{}", json(&(*k).into()), json(v)));
        }
    }
    line.push('}');
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ManualClock;
    use serde_json::json;

    #[test]
    fn one_line_each() {
        let (log, lines) = Log::buffer("sample", Arc::new(ManualClock::at_epoch()));
        log.warn(
            "stuck",
            &[("id", json!("m1")), ("msg", json!("not over the message"))],
        );
        let lines = lines.lock().unwrap();
        assert_eq!(
            lines[0],
            r#"{"time":"2026-12-18T00:00:00Z","unit":"sample","level":"warn","msg":"stuck","id":"m1"}"#
        );
    }
}
