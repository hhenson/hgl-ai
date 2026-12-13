//! Warm the lane's rolling peak estimates from the builder's own saved
//! summaries. Reused runs did not measure a new peak.
use hgl_ai_proto::build::{StepStatus, StepSummary, check_build_id};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;

const HISTORY: usize = 10;

#[derive(Default)]
pub(super) struct Peaks(BTreeMap<String, BTreeMap<String, VecDeque<u64>>>);

fn measured(step: &StepSummary) -> Option<u64> {
    step.peak_bytes
        .filter(|n| *n > 0 && step.status == StepStatus::Pass)
}

impl Peaks {
    pub fn load(logs: &Path) -> Self {
        // read_dir is unordered. Keep at most ten small records per step,
        // dropping the full summary before opening the next one.
        type Recent = BTreeMap<(Option<String>, String), u64>;
        let mut saved: BTreeMap<(String, String), Recent> = BTreeMap::new();
        for entry in std::fs::read_dir(logs).into_iter().flatten().flatten() {
            let Ok(id) = entry.file_name().into_string() else {
                continue;
            };
            if check_build_id(&id).is_ok()
                && let Some((s, _)) = crate::store::saved_builder_generation(&entry.path(), &id)
                && s.reused.is_none()
            {
                for step in s.steps {
                    if let Some(peak) = measured(&step) {
                        let recent = saved.entry((s.repo.clone(), step.name)).or_default();
                        recent.insert((s.ended_at.clone(), id.clone()), peak);
                        if recent.len() > HISTORY {
                            recent.pop_first();
                        }
                    }
                }
            }
        }
        let mut peaks = Self::default();
        for ((repo, name), recent) in saved {
            peaks
                .0
                .entry(repo)
                .or_default()
                .insert(name, recent.into_values().collect());
        }
        peaks
    }

    pub fn record(&mut self, repo: &str, step: &StepSummary) {
        if let Some(peak) = measured(step) {
            let recent = self
                .0
                .entry(repo.into())
                .or_default()
                .entry(step.name.clone())
                .or_default();
            recent.push_back(peak);
            if recent.len() > HISTORY {
                recent.pop_front();
            }
        }
    }

    pub fn expected(&self, repo: &str, step: &str, margin: u32) -> Option<u64> {
        let peak = *self.0.get(repo)?.get(step)?.iter().max()?;
        Some(peak.saturating_add(peak.saturating_mul(u64::from(margin)).div_ceil(100)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_loads_measured_passes_and_ignores_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let mut run: hgl_ai_proto::build::Summary = serde_json::from_value(serde_json::json!({
            "v":1, "id":"20261201-100000-aaaaaa", "host":"h", "repo":"demo", "platform":"linux",
            "executor":"local", "status":"pass", "started_at":"20261201T100000Z",
            "ended_at":"20261201T100005Z", "log_dir":"", "builder_job":true,
            "steps":[{"name":"test","status":"pass","selection":"full","peak_bytes":50}]
        }))
        .unwrap();
        crate::store::write_builder_final(&dir.path().join(&run.id), &run, 1).unwrap();
        run.reused = Some(hgl_ai_proto::build::Reused {
            from: run.id.clone(),
            host: run.host.clone(),
            how: hgl_ai_proto::build::ReuseKind::Pass,
        });
        run.id = "20261201-200000-bbbbbb".into();
        run.steps[0].peak_bytes = Some(100);
        crate::store::write_builder_final(&dir.path().join(&run.id), &run, 2).unwrap();
        assert_eq!(
            Peaks::load(dir.path()).expected("demo", "test", 10),
            Some(55)
        );
        run.reused = None;
        for i in (1..=10).rev() {
            run.id = format!("20261201-1100{i:02}-aaaaaa");
            run.ended_at = Some(format!("20261201T1100{i:02}Z"));
            run.steps[0].peak_bytes = Some(i);
            crate::store::write_builder_final(&dir.path().join(&run.id), &run, i).unwrap();
        }
        assert_eq!(
            Peaks::load(dir.path()).expected("demo", "test", 10),
            Some(11)
        );
    }

    #[test]
    fn margin_uses_only_the_last_ten_measured_passes_for_this_repo_and_step() {
        let mut peaks = Peaks::default();
        let mut step = StepSummary::new("test", StepStatus::Pass);
        for bytes in [90, 10, 11, 12, 13, 14, 15, 16, 17, 18] {
            step.peak_bytes = Some(bytes);
            peaks.record("demo", &step);
        }
        step.status = StepStatus::Fail;
        step.peak_bytes = Some(500);
        peaks.record("demo", &step);
        assert_eq!(peaks.expected("demo", "test", 10), Some(99));
        assert_eq!(peaks.expected("other", "test", 10), None);
        assert_eq!(peaks.expected("demo", "fmt", 10), None);
        step.status = StepStatus::Pass;
        step.peak_bytes = Some(20);
        peaks.record("demo", &step);
        assert_eq!(peaks.expected("demo", "test", 25), Some(25));
    }
}
