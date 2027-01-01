//! What each step was measured to use in its last runs: from the hub's records of this
//! host's builds at the start, then from one file its processes on this host share, so a
//! handover loses no peak (hgl-ai#3154). Reused runs did not measure a new peak.
use crate::build::{StepStatus, StepSummary};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

/// A run's peak, and when it was measured, in microseconds of UTC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Measured {
    /// Whether `at` is the step's own time. The record of an older builder has
    /// only the end of the whole build, which can be long after it.
    own: bool,
    at: i64,
    peak: u64,
    /// `peak` is what the step held that the kernel cannot take back. Without that sample,
    /// as in a build's record, it is the cgroup's peak with the page cache in it.
    #[serde(default)]
    held: bool,
    /// The jobs it had. 0: not known, as an older builder leaves them out.
    #[serde(default)]
    jobs: usize,
}

impl Measured {
    /// The step's end tells its executions apart.
    fn when(&self) -> (bool, i64) {
        (self.own, self.at)
    }
}

/// What a step used in one build. An interrupted build runs again under its id, so it can
/// have more than one execution.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Run {
    /// The newest, in the fields of a builder that knows no others.
    #[serde(flatten)]
    last: Measured,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier: Vec<Measured>,
}

impl Run {
    fn all(&self) -> impl Iterator<Item = Measured> {
        self.earlier.iter().copied().chain([self.last])
    }

    /// Of one execution, a peak without the page cache replaces the one with it, which the
    /// build's record has. Another execution's never does (hgl-ai#3068).
    fn add(&mut self, new: Measured) {
        let mut all: Vec<_> = self.all().collect();
        let size = |m: Measured| (m.held, m.peak, m.jobs);
        match all.iter_mut().find(|m| m.when() == new.when()) {
            Some(known) if size(*known) < size(new) => *known = new,
            Some(_) => {}
            None => all.push(new),
        }
        all.sort_unstable_by_key(Measured::when);
        if let Some(last) = all.pop() {
            (self.last, self.earlier) = (last, all);
        }
    }

    /// The highest peak of its executions, and the jobs of that one.
    fn highest(&self) -> (u64, usize) {
        let peaks = self.all().map(|m| (m.peak, m.jobs));
        peaks.max().unwrap_or_default()
    }
}

/// Peaks by scope, step and build id. The id only recognises a run already
/// known: it holds the time of submission, and a long run ends after later short
/// ones. The completion says which runs are the newest.
type Saved = BTreeMap<String, BTreeMap<String, BTreeMap<String, Run>>>;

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
    /// A measured run is not in the shared file yet.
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

/// The builds that `build` is measured with. This host builds for one platform, so it is
/// not named.
pub(crate) fn scope(build: &Value) -> String {
    json!([build["repo"], build["unit"], build["purpose"]]).to_string()
}

/// A step that failed used its memory too. One that was stopped did not show its peak.
/// A running step is credited without its page cache, so its peak is taken without it too
/// where that was sampled: the cache would count as growth that never comes (hgl-ai#3068).
fn measured(step: &StepSummary, own: bool, at: i64) -> Option<Measured> {
    let ended = matches!(step.status, StepStatus::Pass | StepStatus::Fail);
    let peak = step.peak_bytes.filter(|n| *n > 0 && ended)?;
    let held = step.held_bytes.filter(|n| *n > 0);
    Some(Measured {
        own,
        at,
        peak: held.unwrap_or(peak),
        held: held.is_some(),
        jobs: step.jobs.unwrap_or(0),
    })
}

impl Peaks {
    /// Take the peaks in the records of the builds that `host` made. A step that this
    /// version cannot read counts for nothing.
    pub fn learn<'a>(&mut self, builds: impl IntoIterator<Item = &'a Value>, host: &str) {
        for build in builds {
            let Some(id) = build["id"].as_str() else {
                continue;
            };
            if build["host"] != host || !build["reused"].is_null() {
                continue;
            }
            let scope = scope(build);
            let ended = build["ended_at"].as_str().and_then(crate::parse_stamp);
            let ended = ended.map_or(0, |t| t.timestamp_micros());
            for row in build["steps"].as_array().into_iter().flatten() {
                let Ok(step) = serde_json::from_value::<StepSummary>(row.clone()) else {
                    continue;
                };
                let own = step.peak_at_us.is_some();
                let at = step.peak_at_us.unwrap_or(ended);
                if let Some(run) = measured(&step, own, at) {
                    self.add(&scope, &step.name, id, run);
                }
            }
        }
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
    fn add(&mut self, scope: &str, step: &str, id: &str, run: Measured) {
        let steps = self.saved.entry(scope.into()).or_default();
        let recent = steps.entry(step.into()).or_default();
        let new = || Run {
            last: run,
            earlier: Vec::new(),
        };
        recent.entry(id.into()).or_insert_with(new).add(run);
    }

    /// Keep the newest `kept` runs of each step.
    fn trim(&mut self) {
        for recent in self.saved.values_mut().flat_map(BTreeMap::values_mut) {
            let excess = recent.len().saturating_sub(self.kept);
            if excess > 0 {
                let mut oldest: Vec<_> = recent.iter().map(|(id, run)| (run.last.at, id)).collect();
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
                for (scope, steps) in saved {
                    for (step, recent) in steps {
                        for (id, run) in recent {
                            for one in run.all().filter(|m| m.peak > 0) {
                                self.add(&scope, &step, &id, one);
                            }
                        }
                    }
                }
            }
            Err(e) => tracing::warn!("step peaks {}: {e}", file.display()),
        }
        Ok(())
    }

    /// Whether the step measured a new peak. It is unshared until it is published.
    pub fn record(&mut self, scope: &str, id: &str, step: &StepSummary) -> bool {
        let run = step.peak_at_us.and_then(|at| measured(step, true, at));
        let Some(run) = run else {
            return false;
        };
        self.add(scope, &step.name, id, run);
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

    /// The step's last `runs` measured runs, newest first: the peak and the jobs of each.
    pub fn recent(&self, scope: &str, step: &str, runs: usize) -> Vec<(u64, usize)> {
        let known = self.saved.get(scope).and_then(|steps| steps.get(step));
        let mut newest = Vec::new();
        if let Some(known) = known.filter(|m| !m.is_empty()) {
            newest.extend(known);
        } else {
            // Scopes are compact JSON arrays. Bound the search to the same
            // repository and unit, then take one recent window across purposes.
            let Ok([repo, unit, _]) = serde_json::from_str::<[Value; 3]>(scope) else {
                return Vec::new();
            };
            let prefix = format!("[{repo},{unit},");
            newest.extend(
                self.saved
                    .range(prefix.clone()..)
                    .take_while(|(key, _)| key.starts_with(&prefix))
                    .filter_map(|(_, steps)| steps.get(step))
                    .flatten(),
            );
        }
        newest.sort_unstable_by_key(|&(id, run)| std::cmp::Reverse((run.last.at, id)));
        newest
            .into_iter()
            .take(runs)
            .map(|(_, run)| run.highest())
            .collect()
    }

    #[cfg(test)]
    pub fn highest(&self, scope: &str, step: &str, runs: usize) -> Option<u64> {
        let recent = self.recent(scope, step, runs);
        recent.iter().map(|(peak, _)| *peak).max()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(id: &str, ended: &str, peak: u64) -> Value {
        json!({"id":id,"host":"h","repo":"demo","unit":"common","purpose":"gate",
            "status":"pass","ended_at":ended,"steps":[
                {"name":"test","status":"pass","selection":"full","peak_bytes":peak},
                {"name":"night","status":"skipped"}]})
    }

    #[test]
    fn a_start_learns_what_the_records_of_this_hosts_builds_measured() {
        let first = build("20261201-100000-aaaaaa", "20261201T100005Z", 50);
        let other = |n: u32, change: &dyn Fn(&mut Value)| {
            let mut b = build(
                &format!("20261201-20000{n}-bbbbbb"),
                "20261201T200005Z",
                100,
            );
            change(&mut b);
            b
        };
        let mut builds = vec![
            first.clone(),
            other(1, &|b| {
                b["reused"] = json!({"from":"20261201-100000-aaaaaa"})
            }),
            other(2, &|b| b["host"] = "other".into()),
            other(3, &|b| b["steps"][0]["status"] = "stopped".into()),
            other(4, &|b| b["steps"][0]["status"] = "later".into()),
            other(5, &|b| b["purpose"] = "ready".into()),
            other(6, &|b| b["unit"] = "else".into()),
        ];
        let asks = |builds: &[Value], of: &Value, step| {
            let mut peaks = Peaks::default();
            peaks.learn(builds, "h");
            peaks.highest(&scope(of), step, 10)
        };
        assert_eq!(asks(&builds, &first, "test"), Some(50));
        assert_eq!(asks(&builds, &builds[5], "test"), Some(100));
        assert_eq!(asks(&builds, &first, "night"), None);
        // A build without a result still measured the steps that ended.
        builds.push(other(7, &|b| b["status"] = "not-run".into()));
        assert_eq!(asks(&builds, &first, "test"), Some(100));
        // The records are in no order.
        for i in (1..=10).rev() {
            let id = format!("20261202-1100{i:02}-aaaaaa");
            builds.push(build(&id, &format!("20261202T1100{i:02}Z"), i));
        }
        assert_eq!(asks(&builds, &first, "test"), Some(10));
    }

    #[test]
    fn only_the_last_measured_runs_of_this_scope_and_step_count() {
        let mut peaks = Peaks::default();
        let mut step = StepSummary::new("test", StepStatus::Pass);
        for (i, bytes) in [90, 10, 11, 12, 13, 14, 15, 16, 17, 18].iter().enumerate() {
            step.peak_bytes = Some(*bytes);
            step.peak_at_us = Some(i as i64);
            assert!(peaks.record("demo", &format!("run-{i:02}"), &step));
        }
        step.status = StepStatus::Stopped;
        step.peak_bytes = Some(500);
        step.peak_at_us = Some(10);
        assert!(!peaks.record("demo", "run-10", &step));
        assert_eq!(peaks.highest("demo", "test", 10), Some(90));
        assert_eq!(peaks.highest("other", "test", 10), None);
        assert_eq!(peaks.highest("demo", "fmt", 10), None);
        // One that failed used its memory too.
        step.status = StepStatus::Fail;
        step.peak_bytes = Some(20);
        step.peak_at_us = Some(11);
        assert!(peaks.record("demo", "run-11", &step));
        assert_eq!(peaks.highest("demo", "test", 10), Some(20));
        // Other counts of runs: the last two, more than there were, and none.
        assert_eq!(peaks.highest("demo", "test", 2), Some(20));
        assert_eq!(peaks.highest("demo", "test", 30), Some(90));
        assert_eq!(peaks.highest("demo", "test", 0), None);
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
            let asks = |p: &Peaks| p.highest("demo", "test", 10);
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
        let asks = |p: &Peaks| p.highest("demo", "test", 60);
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

    /// As in v2's #3152: the end of a build, which is all that an older builder recorded, can
    /// be long after its step ended. It must not move a run whose own time is known.
    #[test]
    fn a_record_never_replaces_the_time_a_step_ended() {
        let dir = tempfile::tempdir().unwrap();
        let id = |n: i64| format!("20261201-0900{n:02}-aaaaaa");
        for own in [None, Some(0)] {
            let mut run = build(&id(0), "20261201T100000Z", 22);
            run["steps"][0]["peak_at_us"] = json!(own);
            let scope = scope(&run);
            let asks = |p: &Peaks| p.highest(&scope, "test", 10);
            let learn = |peaks: &mut Peaks| peaks.learn(std::slice::from_ref(&run), "h");
            let ends = |peaks: &mut Peaks, n: i64, bytes| {
                let mut step = StepSummary::new("test", StepStatus::Pass);
                (step.peak_bytes, step.peak_at_us) = (Some(bytes), Some(n));
                assert!(peaks.record(&scope, &id(n), &step));
            };
            let small = |peaks: &mut Peaks| (1..=10).for_each(|n| ends(peaks, n, 2));
            // The own time comes before the recorded one, or after it.
            let mut live = Peaks::default();
            ends(&mut live, 0, 22);
            small(&mut live);
            assert_eq!(asks(&live), Some(2));
            let file = dir.path().join(format!("peaks-{own:?}"));
            live.share(file.clone());
            live.publish().unwrap();
            let mut incoming = Peaks::default();
            learn(&mut incoming);
            assert_eq!(asks(&incoming), Some(22));
            incoming.share(file);
            let mut last = Peaks::default();
            learn(&mut last);
            ends(&mut last, 0, 22);
            small(&mut last);
            assert_eq!((asks(&incoming), asks(&last)), (Some(2), Some(2)));
            // Once the live history has dropped the run, only its record tells the time.
            let mut later = Peaks::default();
            learn(&mut later);
            small(&mut later);
            assert_eq!(asks(&later), own.map_or(Some(22), |_| Some(2)));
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
            assert_eq!(open(&dir).highest("demo", "test", 10), Some(22));
            let run = &peaks.saved["demo"]["test"]["run-1"];
            assert_eq!((run.last.when(), run.highest()), ((true, 3), (22, 0)));
        }
    }

    /// hgl-ai#3068: the build's record has only the peak with the page cache in it.
    #[test]
    fn a_peak_without_the_page_cache_outlasts_the_record_and_the_shared_file() {
        let dir = tempfile::tempdir().unwrap();
        let id = "20261201-100000-aaaaaa";
        let mut run = build(id, "20261201T100005Z", 90);
        run["steps"][0]["peak_at_us"] = json!(1);
        let scope = scope(&run);
        let mut step = StepSummary::new("test", StepStatus::Pass);
        (step.peak_bytes, step.held_bytes) = (Some(90), Some(7));
        step.peak_at_us = Some(1);
        let asks = |p: &Peaks| p.highest(&scope, "test", 10);
        let mut peaks = open(&dir);
        assert!(peaks.record(&scope, id, &step));
        peaks.publish().unwrap();
        assert_eq!(asks(&peaks), Some(7));
        // The record is read before the shared file, or after it.
        let mut next = open(&dir);
        next.learn(std::slice::from_ref(&run), "h");
        assert_eq!(asks(&next), Some(7));
        let mut first = Peaks::default();
        first.learn(std::slice::from_ref(&run), "h");
        assert_eq!(asks(&first), Some(90), "the record alone");
        first.share(dir.path().join(".peaks"));
        assert_eq!(asks(&first), Some(7));
    }

    /// hgl-ai#3068: a sampled execution was interrupted, and the next one under the same id
    /// ended at its memory limit. No order of what is learned hides the higher peak.
    #[test]
    fn a_sample_replaces_only_the_peak_of_its_own_execution() {
        let one = |at, peak, held, jobs| Measured {
            own: true,
            at,
            peak,
            held,
            jobs,
        };
        let sampled = one(1, 600, true, 2);
        let limited = one(3, 3000, false, 8);
        let learned = [one(1, 5000, false, 2), sampled, limited];
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut peaks = open(&dir);
            for i in order {
                peaks.add("demo", "test", "run-1", learned[i]);
            }
            peaks.publish().unwrap();
            for peaks in [&peaks, &open(&dir)] {
                let run = &peaks.saved["demo"]["test"]["run-1"];
                assert_eq!((run.last, &run.earlier[..]), (limited, &[sampled][..]));
                assert_eq!(peaks.recent("demo", "test", 10), [(3000, 8)]);
            }
        }
        // A file of an older builder has neither field.
        let old = r#"{"own":true,"at":1,"peak":7,"jobs":2}"#;
        let old: Run = serde_json::from_str(old).unwrap();
        assert_eq!((old.last, old.earlier.len()), (one(1, 7, false, 2), 0));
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
            assert_eq!(peaks.highest("demo", "compiler", 10), None);
        }
        // Admission goes on from memory.
        assert_eq!(peaks.highest("demo", "test", 10), Some(7));
        mode(0o600);
        peaks.refresh();
        assert_eq!(peaks.highest("demo", "compiler", 10), Some(22));
        peaks.publish().unwrap();
        peer.refresh();
        assert_eq!(peer.highest("demo", "test", 10), Some(7));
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
        assert_eq!(new.highest("demo", "compiler", 10), None);
        new.refresh();
        assert_eq!(new.highest("demo", "compiler", 10), Some(22));
        // Each writes what the other wrote before it.
        pass(&mut new, "run-2", "test", 7);
        pass(&mut old, "run-3", "fmt", 1);
        for step in ["compiler", "test", "fmt"] {
            assert!(open(&dir).highest("demo", step, 10).is_some(), "{step}");
        }
        std::fs::write(&file, "{").unwrap();
        new.refresh();
        assert_eq!(new.highest("demo", "compiler", 10), Some(22));
        // The next pass writes a whole file again.
        pass(&mut new, "run-4", "compiler", 23);
        assert_eq!(open(&dir).highest("demo", "compiler", 10), Some(23));
    }
}
