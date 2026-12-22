//! The lane's rolling peak estimates: from the builder's own saved summaries at
//! startup, then from one file its processes on this host share, so a handover
//! loses no peak (hgl-ai#3154). Reused runs did not measure a new peak.
use crate::build::{StepStatus, StepSummary, check_build_id};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// A run's peak, and when it was measured, in microseconds of UTC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Measured {
    /// Whether `at` is the step's own time. The saved summary of an older builder has
    /// only the end of the whole build, which can be long after it.
    own: bool,
    at: i64,
    peak: u64,
}

/// Peaks by repository, step and build id. The id only recognises a run already
/// known: it holds the time of submission, and a long run ends after later short
/// ones. The completion says which runs are the newest.
type Saved = BTreeMap<String, BTreeMap<String, BTreeMap<String, Measured>>>;

pub(super) struct Peaks {
    saved: Saved,
    /// `step_peaks_kept` in force. It only counts where this history changes or is written:
    /// what is read stays whole until then, as a start reads before the figures are known.
    pub kept: usize,
    shared: Option<PathBuf>,
    /// The version of the shared file last read: each write is a new inode.
    seen: Option<(u64, i64, i64)>,
    /// The last failure to read or write it, logged once.
    failed: Option<String>,
    /// A measured pass is not in the shared file yet.
    pub unshared: bool,
}

impl Default for Peaks {
    fn default() -> Self {
        Self {
            saved: Saved::default(),
            kept: super::figures::Rules::of(0).peaks_kept,
            shared: None,
            seen: None,
            failed: None,
            unshared: false,
        }
    }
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
                let ended = s.ended_at.as_deref().and_then(crate::parse_stamp);
                let ended = ended.map_or(0, |t| t.timestamp_micros());
                for step in s.steps {
                    if let Some(peak) = measured(&step) {
                        let own = step.peak_at_us.is_some();
                        let at = step.peak_at_us.unwrap_or(ended);
                        peaks.add(&key, &step.name, &id, Measured { own, at, peak });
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

    /// An interrupted build runs again under its id: the run keeps its later time, by the
    /// step's own clock where that is known, and its higher peak, so the order of merges
    /// never matters.
    fn add(&mut self, repo: &str, step: &str, id: &str, run: Measured) {
        let steps = self.saved.entry(repo.into()).or_default();
        let recent = steps.entry(step.into()).or_default();
        let known = recent.entry(id.into()).or_insert(run);
        (known.own, known.at) = (known.own, known.at).max((run.own, run.at));
        known.peak = known.peak.max(run.peak);
    }

    /// Keep the newest `kept` runs of each step.
    fn trim(&mut self) {
        for recent in self.saved.values_mut().flat_map(BTreeMap::values_mut) {
            let excess = recent.len().saturating_sub(self.kept);
            if excess > 0 {
                let mut oldest: Vec<_> = recent.iter().map(|(id, run)| (run.at, id)).collect();
                oldest.sort_unstable();
                let oldest: Vec<_> = oldest
                    .iter()
                    .take(excess)
                    .map(|(_, id)| (*id).clone())
                    .collect();
                recent.retain(|id, _| !oldest.contains(id));
            }
        }
    }

    /// Merge the shared file if it changed. One that cannot be read now is tried
    /// again at the next check, and admission goes on from what is known: a peak
    /// is an estimate, never a reason to stop admission.
    pub fn refresh(&mut self) {
        let read = self.merge();
        self.told(read);
    }

    /// Under the ledger's gate: as [`Self::refresh`], and write what the file lacks. False
    /// when that failed. The next call tries again.
    pub fn sync(&mut self) -> bool {
        let done = if self.unshared {
            self.publish()
        } else {
            self.merge()
        };
        self.told(done)
    }

    fn told(&mut self, done: std::io::Result<()>) -> bool {
        let failed = done.err().map(|e| e.to_string());
        if let Some(why) = &failed
            && self.failed != failed
        {
            tracing::warn!("sharing the step peaks: {why}");
        }
        self.failed = failed;
        self.failed.is_none()
    }

    /// An error means the file may hold peaks that are not merged. One that was
    /// read but holds no history has none to lose.
    fn merge(&mut self) -> std::io::Result<()> {
        let Some(file) = &self.shared else {
            return Ok(());
        };
        let meta = match std::fs::metadata(file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            read => read?,
        };
        let version = Some((meta.ino(), meta.mtime(), meta.mtime_nsec()));
        if version == self.seen {
            return Ok(());
        }
        let data = std::fs::read(file)?;
        self.seen = version;
        match serde_json::from_slice::<Saved>(&data) {
            Ok(saved) => {
                for (repo, steps) in saved {
                    for (step, recent) in steps {
                        for (id, run) in recent.into_iter().filter(|(_, run)| run.peak > 0) {
                            self.add(&repo, &step, &id, run);
                        }
                    }
                }
            }
            Err(e) => tracing::warn!("step peaks {}: {e}", file.display()),
        }
        Ok(())
    }

    /// Whether the step measured a new peak. It is unshared until it is published.
    pub fn record(&mut self, repo: &str, id: &str, step: &StepSummary) -> bool {
        let Some((peak, at)) = measured(step).zip(step.peak_at_us) else {
            return false;
        };
        let own = true;
        self.add(repo, &step.name, id, Measured { own, at, peak });
        self.trim();
        self.unshared = true;
        true
    }

    /// Write the merged history. Call it under the ledger's gate, so that no
    /// other process writes between the read and the write. A file that cannot be
    /// read is left as it is, and the next try writes both histories.
    pub fn publish(&mut self) -> std::io::Result<()> {
        self.merge()?;
        self.trim();
        if let Some(file) = &self.shared {
            crate::store::write_atomic(file, &serde_json::to_vec(&self.saved)?)?;
        }
        self.unshared = false;
        Ok(())
    }

    /// The highest of the step's last `runs` peaks and `margin` percent more.
    pub fn expected(&self, repo: &str, step: &str, runs: usize, margin: u32) -> Option<u64> {
        let recent = self.saved.get(repo)?.get(step)?;
        let mut newest: Vec<_> = recent
            .iter()
            .map(|(id, run)| (run.at, id, run.peak))
            .collect();
        newest.sort_unstable_by(|a, b| b.cmp(a));
        let peak = newest.iter().take(runs).map(|(.., peak)| *peak).max()?;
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
            step.peak_at_us = Some(i as i64);
            assert!(peaks.record("demo", &format!("run-{i:02}"), &step));
        }
        step.status = StepStatus::Fail;
        step.peak_bytes = Some(500);
        step.peak_at_us = Some(10);
        assert!(!peaks.record("demo", "run-10", &step));
        assert_eq!(peaks.expected("demo", "test", 10, 10), Some(99));
        assert_eq!(peaks.expected("other", "test", 10, 10), None);
        assert_eq!(peaks.expected("demo", "fmt", 10, 10), None);
        step.status = StepStatus::Pass;
        step.peak_bytes = Some(20);
        step.peak_at_us = Some(11);
        peaks.record("demo", "run-11", &step);
        assert_eq!(peaks.expected("demo", "test", 10, 25), Some(25));
        // Other counts of runs: the last two, more than there were, and none.
        assert_eq!(peaks.expected("demo", "test", 2, 0), Some(20));
        assert_eq!(peaks.expected("demo", "test", 30, 0), Some(90));
        assert_eq!(peaks.expected("demo", "test", 0, 0), None);
    }

    fn open(dir: &tempfile::TempDir) -> Peaks {
        let mut peaks = Peaks::default();
        peaks.share(dir.path().join(".peaks"));
        peaks
    }
    fn pass(peaks: &mut Peaks, id: &str, name: &str, ended: i64, bytes: u64) {
        let mut step = StepSummary::new(name, StepStatus::Pass);
        step.peak_bytes = Some(bytes);
        step.peak_at_us = Some(ended);
        assert!(peaks.record("demo", id, &step));
    }

    /// As in v2's #3152: a long run was submitted before ten short ones and ended
    /// after them, so by its id it was already the oldest.
    #[test]
    fn the_newest_runs_are_those_that_completed_last() {
        let dir = tempfile::tempdir().unwrap();
        let (mut peaks, mut peer) = (open(&dir), open(&dir));
        let mut next = |id: i64, ended, bytes| {
            pass(&mut peaks, &format!("run-{id:02}"), "test", ended, bytes);
            peaks.publish().unwrap();
            peer.refresh();
            let asks = |p: &Peaks| p.expected("demo", "test", 10, 0);
            assert_eq!(asks(&peaks), asks(&peer));
            asks(&peer)
        };
        for i in 1..=10 {
            next(i, i, 2);
        }
        assert_eq!(next(0, 11, 22), Some(22));
        for i in 12..=20 {
            assert_eq!(next(i, i, 2), Some(22), "{i}");
        }
        assert_eq!(next(21, 21, 2), Some(2));
        // The kept history drops the run that completed first, not the lowest id.
        for i in 22..=70 {
            next(i, i, 2);
        }
        assert_eq!(next(0, 71, 30), Some(30));
        assert_eq!(peaks.saved["demo"]["test"].len(), 50);
    }

    /// A start reads the history before it knows the figures in force, and a longer one
    /// must outlast that.
    #[test]
    fn the_history_is_as_long_as_the_figure_in_force() {
        let dir = tempfile::tempdir().unwrap();
        let mut peaks = open(&dir);
        peaks.kept = 60;
        for i in 1..=70 {
            // The first run that is kept has the highest peak.
            let bytes = if i == 11 { 22 } else { 2 };
            pass(&mut peaks, &format!("run-{i:02}"), "test", i, bytes);
        }
        peaks.publish().unwrap();
        let asks = |p: &Peaks| p.expected("demo", "test", 60, 0);
        let mut next = open(&dir);
        assert!(next.kept < 60);
        assert_eq!(asks(&next), Some(22));
        next.kept = 61;
        pass(&mut next, "run-71", "test", 71, 2);
        next.publish().unwrap();
        assert_eq!(open(&dir).saved["demo"]["test"].len(), 61);
        // A lower one counts from the next run on.
        next.kept = 5;
        pass(&mut next, "run-72", "test", 72, 3);
        next.publish().unwrap();
        let last = open(&dir);
        let runs: Vec<_> = last.saved["demo"]["test"].keys().collect();
        assert_eq!(runs, ["run-68", "run-69", "run-70", "run-71", "run-72"]);
    }

    /// As in v2's #3152: the end of a build, which is all that an older builder saved, can
    /// be long after its step passed. It must not move a run whose own time is known.
    #[test]
    fn a_saved_summary_never_replaces_the_time_a_step_passed() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        let id = |n: i64| format!("20261201-0900{n:02}-aaaaaa");
        let asks = |p: &Peaks| p.expected("demo", "test", 10, 0);
        for saved in [None, Some(0)] {
            let mut run: crate::build::Summary = serde_json::from_value(serde_json::json!({
                "v":1, "id":id(0), "host":"h", "repo":"demo", "platform":"linux",
                "executor":"local", "status":"pass", "started_at":"20261201T090000Z",
                "ended_at":"20261201T100000Z", "log_dir":"", "builder_job":true,
                "steps":[{"name":"test","status":"pass","selection":"full","peak_bytes":22}]
            }))
            .unwrap();
            run.steps[0].peak_at_us = saved;
            crate::store::write_builder_final(&logs.join(&run.id), &run, 1).unwrap();
            let loaded = || Peaks::load(&logs);
            assert_eq!(asks(&loaded()), Some(22));
            // The own time comes before the saved one, or after it.
            let small = |peaks: &mut Peaks| {
                for n in 1..=10 {
                    pass(peaks, &id(n), "test", n, 2);
                }
            };
            let mut live = Peaks::default();
            pass(&mut live, &id(0), "test", 0, 22);
            small(&mut live);
            assert_eq!(asks(&live), Some(2));
            let file = dir.path().join(format!("peaks-{saved:?}"));
            live.share(file.clone());
            live.publish().unwrap();
            let mut incoming = loaded();
            incoming.share(file);
            let mut last = loaded();
            pass(&mut last, &id(0), "test", 0, 22);
            small(&mut last);
            assert_eq!((asks(&incoming), asks(&last)), (Some(2), Some(2)));
            // Once the live history has dropped the run, only its summary tells the time.
            let mut later = loaded();
            small(&mut later);
            assert_eq!(asks(&later), saved.map_or(Some(22), |_| Some(2)));
        }
    }

    /// An interrupted build runs again under its id, and the first attempt's peak
    /// came back from the shared file over the retry's.
    #[test]
    fn a_run_measured_twice_keeps_its_higher_peak() {
        for (first, retry) in [(2, 22), (22, 2)] {
            let dir = tempfile::tempdir().unwrap();
            let (mut peaks, mut peer) = (open(&dir), open(&dir));
            pass(&mut peaks, "run-1", "test", 1, first);
            peaks.publish().unwrap();
            // The peer rewrites the file while the retry runs.
            pass(&mut peer, "run-2", "fmt", 2, 1);
            peer.publish().unwrap();
            pass(&mut peaks, "run-1", "test", 3, retry);
            peaks.publish().unwrap();
            assert_eq!(open(&dir).expected("demo", "test", 10, 0), Some(22));
            let run = Measured {
                own: true,
                at: 3,
                peak: 22,
            };
            assert_eq!(peaks.saved["demo"]["test"]["run-1"], run);
        }
    }

    /// One failed read marked the peer's file as read, and the next pass wrote over
    /// peaks it had never merged.
    #[test]
    fn a_failed_read_is_tried_again_and_never_replaces_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".peaks");
        // Neither mode changes the file's version.
        let mode = |bits| {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(bits)).unwrap();
        };
        let mut peer = open(&dir);
        pass(&mut peer, "run-1", "compiler", 1, 22);
        peer.publish().unwrap();
        mode(0);
        let mut peaks = open(&dir);
        pass(&mut peaks, "run-2", "test", 2, 7);
        // Root reads it all the same.
        if std::fs::read(&file).is_err() {
            assert!(peaks.publish().is_err());
            assert_eq!(peaks.expected("demo", "compiler", 10, 0), None);
        }
        // Admission goes on from memory.
        assert_eq!(peaks.expected("demo", "test", 10, 0), Some(7));
        mode(0o600);
        peaks.refresh();
        assert_eq!(peaks.expected("demo", "compiler", 10, 0), Some(22));
        peaks.publish().unwrap();
        peer.refresh();
        assert_eq!(peer.expected("demo", "test", 10, 0), Some(7));
    }

    /// hgl-ai#3154: the incoming builder had read its history before the
    /// outgoing one finished the only run that measured the step.
    #[test]
    fn processes_share_peaks_and_an_unreadable_file_keeps_what_is_known() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".peaks");
        let (mut old, mut new) = (open(&dir), open(&dir));
        let pass = |peaks: &mut Peaks, id: &str, name: &str, bytes| {
            pass(peaks, id, name, 1, bytes);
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
            assert!(open(&dir).expected("demo", step, 10, 0).is_some(), "{step}");
        }
        std::fs::write(&file, "{").unwrap();
        new.refresh();
        assert_eq!(new.expected("demo", "compiler", 10, 0), Some(22));
        // The next pass writes a whole file again.
        pass(&mut new, "run-4", "compiler", 23);
        assert_eq!(open(&dir).expected("demo", "compiler", 10, 0), Some(23));
    }
}
