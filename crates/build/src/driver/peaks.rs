//! The lane's rolling peak estimates: from the builder's own saved summaries at
//! startup, then from one file its processes on this host share, so a handover
//! loses no peak (hgl-ai#3149). Reused runs did not measure a new peak.
use chrono::{DateTime, Utc};
use hgl_ai_config::figures::Figures;
use hgl_ai_proto::build::{StepStatus, StepSummary, check_build_id};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The runs kept, and the most `step_peak_runs` can count.
const HISTORY: usize = 50;

/// The attempt that measured a run, when that completed, and the run's peak. The time is
/// a UTC stamp that sorts by time: to the nanosecond for a pass seen by a running
/// builder, to the second for one loaded from its build's saved summary, which sorts
/// after that second's passes. The latter is the end of the whole build, so the pass's
/// own time in the same attempt always replaces it.
type Measured = (u32, String, u64);

/// Peaks by repository, step and build id. The id only recognises a run already
/// known: it holds the time of submission, and a long run ends after later short
/// ones. The completion stamp says which runs are the newest.
type Saved = BTreeMap<String, BTreeMap<String, BTreeMap<String, Measured>>>;

#[derive(Default)]
pub(super) struct Peaks {
    saved: Saved,
    shared: Option<PathBuf>,
    /// The version of the shared file last read: each write is a new inode.
    seen: Option<(u64, i64, i64)>,
    /// The last failure to read it, logged once.
    failed: Option<String>,
}

/// Two builders can finish a step within one second, so the order needs its fraction.
fn completed(at: DateTime<Utc>) -> String {
    at.format("%Y%m%dT%H%M%S%.9fZ").to_string()
}

/// Builds saved before attempts were numbered ran once.
fn numbered(attempt: Option<u32>) -> u32 {
    attempt.unwrap_or(1)
}

fn measured(step: &StepSummary) -> Option<u64> {
    step.peak_bytes
        .filter(|n| *n > 0 && step.status == StepStatus::Pass)
}

impl Peaks {
    pub fn load(logs: &Path) -> Self {
        let mut peaks = Self::default();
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
                        let ended = s.ended_at.clone().unwrap_or_default();
                        let run = (numbered(s.attempt), ended, peak);
                        peaks.add(&s.repo, &step.name, &id, run);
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

    /// An interrupted build runs again under its id: the run keeps the completion of its
    /// last attempt, by the pass's own time where one is known, and its higher peak, so
    /// the order of merges never matters.
    fn add(&mut self, repo: &str, step: &str, id: &str, (attempt, ended, peak): Measured) {
        let steps = self.saved.entry(repo.into()).or_default();
        let recent = steps.entry(step.into()).or_default();
        let known = recent.entry(id.into()).or_default();
        let own = |stamp: &str| stamp.contains('.');
        if (attempt, own(&ended), &ended) > (known.0, own(&known.1), &known.1) {
            (known.0, known.1) = (attempt, ended);
        }
        known.2 = known.2.max(peak);
        if recent.len() > HISTORY {
            let oldest = recent.iter().min_by_key(|(id, (_, ended, _))| (ended, *id));
            let oldest = oldest.map(|(id, _)| id.clone()).expect("not empty");
            recent.remove(&oldest);
        }
    }

    /// Merge the shared file if it changed. One that cannot be read now is tried
    /// again at the next check, and admission goes on from what is known: a peak
    /// is an estimate, never a reason to stop admission.
    pub fn refresh(&mut self) {
        let failed = self.merge().err().map(|e| e.to_string());
        if let Some(why) = &failed
            && self.failed != failed
        {
            tracing::warn!("reading the shared step peaks: {why}");
        }
        self.failed = failed;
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
                        for (id, run) in recent.into_iter().filter(|(_, run)| run.2 > 0) {
                            self.add(&repo, &step, &id, run);
                        }
                    }
                }
            }
            Err(e) => tracing::warn!("step peaks {}: {e}", file.display()),
        }
        Ok(())
    }

    /// Whether the step, which completed at `ended`, measured a new peak.
    pub fn record(
        &mut self,
        repo: &str,
        id: &str,
        attempt: Option<u32>,
        ended: DateTime<Utc>,
        step: &StepSummary,
    ) -> bool {
        let peak = measured(step);
        if let Some(peak) = peak {
            let run = (numbered(attempt), completed(ended), peak);
            self.add(repo, &step.name, id, run);
        }
        peak.is_some()
    }

    /// Write the merged history. Call it under the ledger's gate, so that no
    /// other process writes between the read and the write. A file that cannot be
    /// read is left as it is; this process's next pass writes both histories.
    pub fn publish(&mut self) -> std::io::Result<()> {
        self.merge()?;
        let Some(file) = &self.shared else {
            return Ok(());
        };
        crate::store::write_atomic(file, &serde_json::to_vec(&self.saved)?)
    }

    pub fn expected(&self, repo: &str, step: &str, figures: &Figures) -> Option<u64> {
        let recent = self.saved.get(repo)?.get(step)?;
        let mut runs: Vec<_> = recent.iter().map(|(id, run)| (&run.1, id, run.2)).collect();
        runs.sort_unstable_by(|a, b| b.cmp(a));
        let newest = runs.iter().take(figures.step_peak_runs as usize);
        let peak = newest.map(|(.., peak)| *peak).max()?;
        let margin = figures.step_peak_margin_percent;
        Some(peak.saturating_add(peak.saturating_mul(u64::from(margin)).div_ceil(100)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn margin(percent: u32) -> Figures {
        Figures {
            step_peak_margin_percent: percent,
            ..Default::default()
        }
    }

    fn millis(at: usize) -> DateTime<Utc> {
        let start = hgl_ai_proto::parse_stamp("20261201T100000Z").unwrap();
        start + chrono::TimeDelta::milliseconds(at as i64)
    }

    fn stamp(second: usize) -> DateTime<Utc> {
        millis(second * 1000)
    }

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
            Peaks::load(dir.path()).expected("demo", "test", &margin(10)),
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
            Peaks::load(dir.path()).expected("demo", "test", &margin(10)),
            Some(11)
        );
    }

    #[test]
    fn margin_uses_only_the_last_ten_measured_passes_for_this_repo_and_step() {
        let mut peaks = Peaks::default();
        let mut step = StepSummary::new("test", StepStatus::Pass);
        for (i, bytes) in [90, 10, 11, 12, 13, 14, 15, 16, 17, 18].iter().enumerate() {
            step.peak_bytes = Some(*bytes);
            assert!(peaks.record("demo", &format!("run-{i:02}"), None, stamp(i), &step));
        }
        step.status = StepStatus::Fail;
        step.peak_bytes = Some(500);
        assert!(!peaks.record("demo", "run-10", None, stamp(10), &step));
        assert_eq!(peaks.expected("demo", "test", &margin(10)), Some(99));
        assert_eq!(peaks.expected("other", "test", &margin(10)), None);
        assert_eq!(peaks.expected("demo", "fmt", &margin(10)), None);
        step.status = StepStatus::Pass;
        step.peak_bytes = Some(20);
        peaks.record("demo", "run-11", None, stamp(11), &step);
        assert_eq!(peaks.expected("demo", "test", &margin(25)), Some(25));
    }

    /// r5 on #3152: a long run was submitted before ten short ones and ended after
    /// them, so by its id it was already the oldest.
    #[test]
    fn the_newest_runs_are_those_that_completed_last() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            let mut peaks = Peaks::default();
            peaks.share(dir.path().join(".peaks"));
            peaks
        };
        let (mut peaks, mut peer) = (open(), open());
        let mut pass = |id: usize, ended, bytes| {
            let mut step = StepSummary::new("test", StepStatus::Pass);
            step.peak_bytes = Some(bytes);
            assert!(peaks.record("demo", &format!("run-{id:02}"), None, stamp(ended), &step));
            peaks.publish().unwrap();
            peer.refresh();
            let asks = |p: &Peaks| p.expected("demo", "test", &margin(0));
            assert_eq!(asks(&peaks), asks(&peer));
            asks(&peer)
        };
        for i in 1..=10 {
            pass(i, i, 2);
        }
        assert_eq!(pass(0, 11, 22), Some(22));
        for i in 12..=20 {
            assert_eq!(pass(i, i, 2), Some(22), "{i}");
        }
        assert_eq!(pass(21, 21, 2), Some(2));
        // The kept history drops the run that completed first, not the lowest id.
        for i in 22..=70 {
            pass(i, i, 2);
        }
        assert_eq!(pass(0, 71, 30), Some(30));
        assert_eq!(peaks.saved["demo"]["test"].len(), HISTORY);
    }

    /// r5 on #3152: a long run submitted first passed 0.8 s after a short one, within
    /// one second, and by their ids it counted as the older.
    #[test]
    fn runs_that_complete_within_one_second_keep_their_order_across_builders() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            let mut peaks = Peaks::default();
            peaks.share(dir.path().join(".peaks"));
            peaks
        };
        let (mut peaks, mut peer) = (open(), open());
        let pass = |peaks: &mut Peaks, id: usize, at, bytes| {
            let mut step = StepSummary::new("test", StepStatus::Pass);
            step.peak_bytes = Some(bytes);
            assert!(peaks.record("demo", &format!("run-{id:02}"), None, millis(at), &step));
            peaks.publish().unwrap();
        };
        pass(&mut peer, 1, 100, 2);
        pass(&mut peaks, 0, 900, 22);
        for i in 2..=10 {
            pass(&mut peer, i, i * 1000, 2);
            peaks.refresh();
            for p in [&peaks, &peer, &open()] {
                assert_eq!(p.expected("demo", "test", &margin(0)), Some(22), "{i}");
            }
        }
        pass(&mut peer, 11, 11_000, 2);
        assert_eq!(peer.expected("demo", "test", &margin(0)), Some(2));
    }

    /// r18 on #3152: the incoming builder loads the saved summaries first, and the
    /// build's end in one replaced the time its step had passed, so that a small pass
    /// overtook a later large one whose build was still running.
    #[test]
    fn a_saved_summary_never_replaces_the_time_a_step_passed() {
        let dir = tempfile::tempdir().unwrap();
        let (logs, file) = (dir.path().join("logs"), dir.path().join(".peaks"));
        let start = || {
            let mut peaks = Peaks::load(&logs);
            peaks.share(file.clone());
            peaks
        };
        let id = |n: usize| format!("20261201-0900{n:02}-aaaaaa");
        let pass = |peaks: &mut Peaks, n: usize, at, bytes| {
            let mut step = StepSummary::new("test", StepStatus::Pass);
            step.peak_bytes = Some(bytes);
            assert!(peaks.record("demo", &id(n), None, millis(at), &step));
            peaks.publish().unwrap();
        };
        let mut live = start();
        pass(&mut live, 1, 100, 2);
        pass(&mut live, 0, 900, 22);
        // The small pass's build ends within the same second, or a while after both.
        for ended in ["20261201T100000Z", "20261201T100030Z"] {
            let run: hgl_ai_proto::build::Summary = serde_json::from_value(serde_json::json!({
                "v":1, "id":id(1), "host":"h", "repo":"demo", "platform":"linux",
                "executor":"local", "status":"pass", "started_at":"20261201T090001Z",
                "ended_at":ended, "log_dir":"", "builder_job":true,
                "steps":[{"name":"test","status":"pass","selection":"full","peak_bytes":2}]
            }))
            .unwrap();
            crate::store::write_builder_final(&logs.join(&run.id), &run, 1).unwrap();
            let loaded = Peaks::load(&logs);
            assert_eq!(loaded.saved["demo"]["test"][&run.id].1, ended);
            assert_eq!(
                start().saved["demo"]["test"][&run.id].1,
                completed(millis(100))
            );
        }
        let mut incoming = start();
        for n in 2..=10 {
            // Its first pass publishes the history it loaded.
            pass(&mut incoming, n, n * 1000, 2);
            live.refresh();
            for peaks in [&live, &incoming, &start()] {
                assert_eq!(peaks.expected("demo", "test", &margin(0)), Some(22), "{n}");
            }
        }
        pass(&mut incoming, 11, 11_000, 2);
        live.refresh();
        for peaks in [&live, &incoming, &start()] {
            assert_eq!(peaks.expected("demo", "test", &margin(0)), Some(2));
        }
    }

    /// r18 on #3152: a retry's peak was only in its saved summary, its publish having
    /// failed, and a restart gave it the time of the interrupted attempt in the shared
    /// file, so ten small passes between the two pushed it out of the window.
    #[test]
    fn a_saved_retry_never_takes_the_time_of_its_interrupted_attempt() {
        // The retry ends well after the interrupted attempt, or within its second.
        for (between, ended) in [(1000, "20261201T100030Z"), (10, "20261201T100000Z")] {
            let dir = tempfile::tempdir().unwrap();
            let (logs, file) = (dir.path().join("logs"), dir.path().join(".peaks"));
            let start = || {
                let mut peaks = Peaks::load(&logs);
                peaks.share(file.clone());
                peaks
            };
            let id = |n: usize| format!("20261201-0900{n:02}-aaaaaa");
            let pass = |peaks: &mut Peaks, n: usize, at, bytes| {
                let mut step = StepSummary::new("test", StepStatus::Pass);
                step.peak_bytes = Some(bytes);
                assert!(peaks.record("demo", &id(n), Some(1), millis(at), &step));
                peaks.publish().unwrap();
            };
            let mut live = start();
            pass(&mut live, 0, 100, 2);
            for n in 1..=10 {
                pass(&mut live, n, 100 + n * between, 2);
            }
            let run: hgl_ai_proto::build::Summary = serde_json::from_value(serde_json::json!({
                "v":1, "id":id(0), "host":"h", "repo":"demo", "platform":"linux",
                "executor":"local", "status":"pass", "started_at":ended, "attempt":2,
                "ended_at":ended, "log_dir":"", "builder_job":true,
                "steps":[{"name":"test","status":"pass","selection":"full","peak_bytes":22}]
            }))
            .unwrap();
            crate::store::write_builder_final(&logs.join(&run.id), &run, 1).unwrap();
            let retried = (2, ended.to_string(), 22);
            let mut incoming = start();
            assert_eq!(incoming.saved["demo"]["test"][&run.id], retried);
            // Its next pass gives the live builder, which knows only the interrupted
            // attempt, the retry's time too.
            for n in 11..=19 {
                pass(&mut incoming, n, 30_000 + n * 1000, 2);
                live.refresh();
                for peaks in [&live, &incoming, &start()] {
                    assert_eq!(peaks.expected("demo", "test", &margin(0)), Some(22), "{n}");
                    assert_eq!(peaks.saved["demo"]["test"][&run.id], retried);
                }
            }
            pass(&mut incoming, 20, 50_000, 2);
            live.refresh();
            for peaks in [&live, &incoming, &start()] {
                assert_eq!(peaks.expected("demo", "test", &margin(0)), Some(2));
            }
        }
    }

    /// r5 on #3152: an interrupted build ran again under its id, and the first
    /// attempt's peak came back from the shared file over the retry's.
    #[test]
    fn a_run_measured_twice_keeps_its_higher_peak() {
        for (first, retry) in [(2, 22), (22, 2)] {
            let dir = tempfile::tempdir().unwrap();
            let open = || {
                let mut peaks = Peaks::default();
                peaks.share(dir.path().join(".peaks"));
                peaks
            };
            let (mut peaks, mut peer) = (open(), open());
            let pass = |peaks: &mut Peaks, id: &str, attempt, name: &str, ended, bytes| {
                let mut step = StepSummary::new(name, StepStatus::Pass);
                step.peak_bytes = Some(bytes);
                assert!(peaks.record("demo", id, Some(attempt), stamp(ended), &step));
                peaks.publish().unwrap();
            };
            pass(&mut peaks, "run-1", 1, "test", 1, first);
            // The peer rewrites the file while the retry runs.
            pass(&mut peer, "run-2", 1, "fmt", 2, 1);
            pass(&mut peaks, "run-1", 2, "test", 3, retry);
            assert_eq!(open().expected("demo", "test", &margin(0)), Some(22));
            let run = &peaks.saved["demo"]["test"]["run-1"];
            assert_eq!(run, &(2, completed(stamp(3)), 22));
        }
    }

    /// r5 on #3152: one failed read marked the peer's file as read, and the next
    /// pass wrote over peaks it had never merged.
    #[test]
    fn a_failed_read_is_tried_again_and_never_replaces_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".peaks");
        // Neither mode changes the file's version.
        let mode = |bits| {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(bits)).unwrap();
        };
        let mut step = StepSummary::new("compiler", StepStatus::Pass);
        step.peak_bytes = Some(22);
        let mut peer = Peaks::default();
        peer.share(file.clone());
        peer.record("demo", "run-1", None, stamp(1), &step);
        peer.publish().unwrap();
        mode(0);
        let mut peaks = Peaks::default();
        peaks.share(file.clone());
        step.name = "test".into();
        step.peak_bytes = Some(7);
        peaks.record("demo", "run-2", None, stamp(2), &step);
        // Root reads it all the same.
        if std::fs::read(&file).is_err() {
            assert!(peaks.publish().is_err());
            assert_eq!(peaks.expected("demo", "compiler", &margin(0)), None);
        }
        // Admission goes on from memory.
        assert_eq!(peaks.expected("demo", "test", &margin(0)), Some(7));
        mode(0o600);
        peaks.refresh();
        assert_eq!(peaks.expected("demo", "compiler", &margin(0)), Some(22));
        peaks.publish().unwrap();
        peer.refresh();
        assert_eq!(peer.expected("demo", "test", &margin(0)), Some(7));
    }

    /// hgl-ai#3149: the incoming builder had read its history before the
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
            assert!(peaks.record("demo", id, None, stamp(1), &step));
            peaks.publish().unwrap();
        };
        pass(&mut old, "run-1", "compiler", 22);
        assert_eq!(new.expected("demo", "compiler", &margin(0)), None);
        new.refresh();
        assert_eq!(new.expected("demo", "compiler", &margin(0)), Some(22));
        // Each writes what the other wrote before it.
        pass(&mut new, "run-2", "test", 7);
        pass(&mut old, "run-3", "fmt", 1);
        for step in ["compiler", "test", "fmt"] {
            assert!(
                open().expected("demo", step, &margin(0)).is_some(),
                "{step}"
            );
        }
        std::fs::write(&file, "{").unwrap();
        new.refresh();
        assert_eq!(new.expected("demo", "compiler", &margin(0)), Some(22));
        // The next pass writes a whole file again.
        pass(&mut new, "run-4", "compiler", 23);
        assert_eq!(open().expected("demo", "compiler", &margin(0)), Some(23));
    }
}
