//! cmd.cap.run.v2 records. One warning per threshold, even if the next
//! sample is below it and a later sample crosses it again.
use super::{CapOutcome, CapSpec, PREFIX};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Clone, Default)]
pub struct SoftLimits {
    pub memory: Option<(u64, String)>,
    pub time: Option<(Duration, String)>,
}

impl SoftLimits {
    pub(super) fn observe(&mut self, elapsed: Duration, peak: Option<u64>) {
        for line in self.crossings(elapsed, peak).into_iter().flatten() {
            eprintln!("{line}");
        }
    }

    pub(super) fn observe_peak(&mut self, peak: Option<u64>) {
        self.time = None;
        self.observe(Duration::ZERO, peak);
    }

    fn crossings(&mut self, elapsed: Duration, peak: Option<u64>) -> [Option<Value>; 2] {
        [
            self.time
                .take_if(|(t, _)| elapsed >= *t)
                .map(|(_, s)| warning("time", s)),
            self.memory
                .take_if(|(n, _)| peak.is_some_and(|p| p >= *n))
                .map(|(_, s)| warning("memory", s)),
        ]
    }
}

fn warning(limit: &str, soft: String) -> Value {
    json!({"cap": "soft", "limit": limit, "soft": soft,
        "text": format!("{PREFIX}: the {soft} soft {limit} limit was passed")})
}

impl CapOutcome {
    /// `refused` says which socket calls of the run a limit of cap's own refused.
    pub(super) fn result_line(&self, spec: &CapSpec, refused: Option<String>) -> Value {
        let mut line = json!(self);
        line["cap"] = json!("result");
        line["mem_bytes"] = json!(spec.mem_bytes);
        let text = self
            .report(spec)
            .into_iter()
            .next()
            .or_else(|| self.peak_line(spec));
        let text = match (text, refused) {
            (Some(text), Some(refused)) => Some(format!("{text}; {refused}")),
            (None, Some(refused)) => Some(format!("{PREFIX}: {refused}")),
            (text, None) => text,
        };
        if let Some(text) = text {
            line["text"] = json!(text);
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_are_independent_and_keep_the_callers_spelling() {
        let mut soft = SoftLimits {
            memory: Some((512, ".5kiB".into())),
            time: Some((Duration::from_secs(60), "1m".into())),
        };
        assert_eq!(soft.crossings(Duration::ZERO, Some(511)), [None, None]);
        let [time, memory] = soft.crossings(Duration::ZERO, Some(512));
        assert!(time.is_none());
        assert_eq!(memory.unwrap()["soft"], ".5kiB");
        let [time, memory] = soft.crossings(Duration::from_secs(60), Some(513));
        assert!(memory.is_none());
        assert_eq!(time.unwrap()["soft"], "1m");
        assert_eq!(
            soft.crossings(Duration::from_secs(70), Some(514)),
            [None, None]
        );
    }
}
