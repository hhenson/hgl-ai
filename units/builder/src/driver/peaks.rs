//! The lane's rolling peak estimates: from the builder's own saved summaries at
//! startup, then from one file its processes on this host share, so a handover
//! loses no peak (hgl-ai#3154). Reused runs did not measure a new peak.
use crate::build::{StepStatus, StepSummary, check_build_id};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Passing runs kept for each step: the most that `step_peak_runs` can use.
pub(super) const KEPT: usize = 50;

/// Peaks by repository, step and build id. The id starts with the run's time,
/// so the last ids are the newest runs, and merging two histories is a union.
type Saved = BTreeMap<String, BTreeMap<String, BTreeMap<String, u64>>>;

#[derive(Default)]
pub(super) struct Peaks {
    saved: Saved,
    shared: Option<PathBuf>,
    /// The version of the shared file last read: each write is a new inode.
    seen: Option<(u64, i64, i64)>,
}

pub(super) fn namespace(repo: &str, unit: Option<&str>) -> String {
    unit.map_or_else(|| repo.into(), |unit| format!("{repo}/{unit}"))
}

fn measured(step: &StepSummary) -> Option<u64> {
    step.peak_bytes
        .filter(|n| *n > 0 && step.status == StepStatus::Pass)
}

impl Peaks {
    pub fn load(logs: &Path) -> Self {
        let mut peaks = Self::default();
        let index = logs.with_file_name("log-index");
        for entry in [logs, &index]
            .into_iter()
            .flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten())
        {
            let Ok(id) = entry.file_name().into_string() else {
                continue;
            };
            if check_build_id(&id).is_err() {
                continue;
            }
            let path = entry.path();
            let dir = if path.parent() == Some(index.as_path()) {
                if !entry.file_type().is_ok_and(|ty| ty.is_file()) {
                    continue;
                }
                let Ok(target) = std::fs::read_to_string(path) else {
                    continue;
                };
                let target = std::path::PathBuf::from(target);
                if !target.is_absolute() || !target.ends_with(&id) {
                    continue;
                }
                target
            } else {
                path
            };
            if dir.symlink_metadata().is_ok_and(|m| m.is_dir())
                && !dir.join("unit").is_symlink()
                && let Some((s, _)) = crate::store::saved_builder_generation(&dir, &id)
                && s.reused.is_none()
            {
                let unit = std::fs::read_to_string(dir.join("unit"))
                    .ok()
                    .filter(|u| crate::recipe::name_ok(u));
                let key = namespace(&s.repo, unit.as_deref());
                for step in s.steps {
                    if let Some(peak) = measured(&step) {
                        peaks.add(&key, &step.name, &id, peak);
                    }
                }
            }
        }
        peaks
    }

    /// Share this history through `file`, which the lane's other process on
    /// this host may already have written.
    pub fn share(&mut self, file: PathBuf) {
        self.shared = Some(file);
        self.refresh();
    }

    fn add(&mut self, repo: &str, step: &str, id: &str, peak: u64) {
        let steps = self.saved.entry(repo.into()).or_default();
        let recent = steps.entry(step.into()).or_default();
        recent.insert(id.into(), peak);
        if recent.len() > KEPT {
            recent.pop_first();
        }
    }

    /// Merge the shared file if it changed. An unreadable one adds nothing:
    /// a peak is an estimate, never a reason to stop admission.
    pub fn refresh(&mut self) {
        let Some(file) = &self.shared else { return };
        let Ok(meta) = std::fs::metadata(file) else {
            return;
        };
        let version = Some((meta.ino(), meta.mtime(), meta.mtime_nsec()));
        if version == self.seen {
            return;
        }
        self.seen = version;
        let read = std::fs::read(file)
            .and_then(|data| serde_json::from_slice::<Saved>(&data).map_err(Into::into));
        match read {
            Ok(saved) => {
                for (repo, steps) in saved {
                    for (step, recent) in steps {
                        for (id, peak) in recent.into_iter().filter(|(_, peak)| *peak > 0) {
                            self.add(&repo, &step, &id, peak);
                        }
                    }
                }
            }
            Err(e) => tracing::warn!("step peaks {}: {e}", file.display()),
        }
    }

    /// Whether the step measured a new peak.
    pub fn record(&mut self, repo: &str, id: &str, step: &StepSummary) -> bool {
        let peak = measured(step);
        if let Some(peak) = peak {
            self.add(repo, &step.name, id, peak);
        }
        peak.is_some()
    }

    /// Write the merged history. Call it under the ledger's gate, so that no
    /// other process writes between the read and the write.
    pub fn publish(&mut self) -> std::io::Result<()> {
        self.refresh();
        let Some(file) = &self.shared else {
            return Ok(());
        };
        crate::store::write_atomic(file, &serde_json::to_vec(&self.saved)?)
    }

    /// The highest of the step's last `runs` peaks and `margin` percent more.
    pub fn expected(&self, repo: &str, step: &str, runs: usize, margin: u32) -> Option<u64> {
        let recent = self.saved.get(repo)?.get(step)?.values();
        let peak = *recent.rev().take(runs).max()?;
        Some(peak.saturating_add(peak.saturating_mul(u64::from(margin)).div_ceil(100)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_loads_measured_passes_and_ignores_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let mut run: crate::build::Summary = serde_json::from_value(serde_json::json!({
            "v":1, "id":"20261201-100000-aaaaaa", "host":"h", "repo":"demo", "platform":"linux",
            "executor":"local", "status":"pass", "started_at":"20261201T100000Z",
            "ended_at":"20261201T100005Z", "log_dir":"", "builder_job":true,
            "steps":[{"name":"test","status":"pass","selection":"full","peak_bytes":50}]
        }))
        .unwrap();
        crate::store::write_builder_final(&dir.path().join(&run.id), &run, 1).unwrap();
        let index = dir.path().join("log-index");
        std::fs::create_dir(&index).unwrap();
        let task = dir.path().join("task/logs").join(&run.id);
        crate::store::write_builder_final(&task, &run, 1).unwrap();
        std::fs::write(task.join("unit"), "common").unwrap();
        std::fs::write(index.join(&run.id), task.to_str().unwrap()).unwrap();
        let from_task = Peaks::load(&dir.path().join("logs"));
        assert_eq!(from_task.expected("demo/common", "test", 10, 10), Some(55));
        assert_eq!(from_task.expected("demo/other", "test", 10, 10), None);
        run.reused = Some(crate::build::Reused {
            from: run.id.clone(),
            host: run.host.clone(),
            how: crate::build::ReuseKind::Pass,
        });
        run.id = "20261201-200000-bbbbbb".into();
        run.steps[0].peak_bytes = Some(100);
        crate::store::write_builder_final(&dir.path().join(&run.id), &run, 2).unwrap();
        assert_eq!(
            Peaks::load(dir.path()).expected("demo", "test", 10, 10),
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
            Peaks::load(dir.path()).expected("demo", "test", 10, 10),
            Some(11)
        );
    }

    #[test]
    fn margin_uses_only_the_last_ten_measured_passes_for_this_repo_and_step() {
        let mut peaks = Peaks::default();
        let mut step = StepSummary::new("test", StepStatus::Pass);
        for (i, bytes) in [90, 10, 11, 12, 13, 14, 15, 16, 17, 18].iter().enumerate() {
            step.peak_bytes = Some(*bytes);
            assert!(peaks.record("demo", &format!("run-{i:02}"), &step));
        }
        step.status = StepStatus::Fail;
        step.peak_bytes = Some(500);
        assert!(!peaks.record("demo", "run-10", &step));
        assert_eq!(peaks.expected("demo", "test", 10, 10), Some(99));
        assert_eq!(peaks.expected("other", "test", 10, 10), None);
        assert_eq!(peaks.expected("demo", "fmt", 10, 10), None);
        step.status = StepStatus::Pass;
        step.peak_bytes = Some(20);
        peaks.record("demo", "run-11", &step);
        assert_eq!(peaks.expected("demo", "test", 10, 25), Some(25));
        // Other counts of runs: the last two, more than there were, and none.
        assert_eq!(peaks.expected("demo", "test", 2, 0), Some(20));
        assert_eq!(peaks.expected("demo", "test", 30, 0), Some(90));
        assert_eq!(peaks.expected("demo", "test", 0, 0), None);
    }

    /// hgl-ai#3154: the incoming builder had read its history before the
    /// outgoing one finished the only run that measured the step.
    #[test]
    fn processes_share_peaks_and_an_unreadable_file_keeps_what_is_known() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".peaks");
        let open = || {
            let mut peaks = Peaks::default();
            peaks.share(file.clone());
            peaks
        };
        let (mut old, mut new) = (open(), open());
        let pass = |peaks: &mut Peaks, id: &str, name: &str, bytes| {
            let mut step = StepSummary::new(name, StepStatus::Pass);
            step.peak_bytes = Some(bytes);
            assert!(peaks.record("demo", id, &step));
            peaks.publish().unwrap();
        };
        pass(&mut old, "run-1", "compiler", 22);
        assert_eq!(new.expected("demo", "compiler", 10, 0), None);
        new.refresh();
        assert_eq!(new.expected("demo", "compiler", 10, 0), Some(22));
        // Each writes what the other wrote before it.
        pass(&mut new, "run-2", "test", 7);
        pass(&mut old, "run-3", "fmt", 1);
        for step in ["compiler", "test", "fmt"] {
            assert!(open().expected("demo", step, 10, 0).is_some(), "{step}");
        }
        std::fs::write(&file, "{").unwrap();
        new.refresh();
        assert_eq!(new.expected("demo", "compiler", 10, 0), Some(22));
        // The next pass writes a whole file again.
        pass(&mut new, "run-4", "compiler", 23);
        assert_eq!(open().expected("demo", "compiler", 10, 0), Some(23));
    }
}
