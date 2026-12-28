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
    pub(super) fn observe(
        &mut self,
        elapsed: Duration,
        peak: Option<u64>,
        hard_at_ms: Option<u64>,
    ) {
        for line in self
            .crossings(elapsed, peak, hard_at_ms)
            .into_iter()
            .flatten()
        {
            eprintln!("{line}");
        }
    }

    pub(super) fn observe_peak(&mut self, peak: Option<u64>) {
        self.time = None;
        self.observe(Duration::ZERO, peak, None);
    }

    fn crossings(
        &mut self,
        elapsed: Duration,
        peak: Option<u64>,
        hard_at_ms: Option<u64>,
    ) -> [Option<Value>; 2] {
        [
            self.time
                .take_if(|(t, _)| elapsed >= *t)
                .map(|(_, s)| {
                    let mut line = warning("time", s);
                    if let Some(at) = hard_at_ms {
                        line["hard_at_ms"] = json!(at);
                    }
                    line
                }),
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
        assert_eq!(
            soft.crossings(Duration::ZERO, Some(511), None),
            [None, None]
        );
        let [time, memory] = soft.crossings(Duration::ZERO, Some(512), None);
        assert!(time.is_none());
        assert_eq!(memory.unwrap()["soft"], ".5kiB");
        let [time, memory] = soft.crossings(Duration::from_secs(60), Some(513), None);
        assert!(memory.is_none());
        let time = time.unwrap();
        assert_eq!(time["soft"], "1m");
        assert!(time.get("hard_at_ms").is_none());
        assert_eq!(
            soft.crossings(Duration::from_secs(70), Some(514), None),
            [None, None]
        );
    }

    #[test]
    fn delayed_observation_keeps_the_launch_deadline() {
        for elapsed in [60, 75] {
            let mut soft = SoftLimits {
                time: Some((Duration::from_secs(60), "1m".into())),
                memory: Some((512, "512B".into())),
            };
            let [time, memory] =
                soft.crossings(Duration::from_secs(elapsed), Some(512), Some(70_000));
            assert_eq!(time.unwrap()["hard_at_ms"], 70_000);
            assert!(memory.unwrap().get("hard_at_ms").is_none());
        }
    }
}
