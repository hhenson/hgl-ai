//! Expectations from the held peaks of a step's recent runs.
//!
//! Keys are opaque to this module: one key names one step in one scope. A run
//! recorded again keeps its highest peak and newest completion time. The file is
//! merged and replaced under a sidecar lock, so processes on one host can share it.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;

/// The figures in force when an expectation is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Figures {
    /// How many of the newest measured runs count. 0 ignores measurements.
    pub runs: usize,
    /// The history length to pass to [`Peaks::open`].
    pub kept: usize,
    /// The percentage margin above a measured peak.
    pub margin_percent: u32,
    /// The least margin above one, in bytes.
    pub margin_least: u64,
    /// What an unmeasured step without a per-job estimate expects, capped by its limit.
    pub unmeasured: u64,
}

impl Default for Figures {
    fn default() -> Self {
        Self {
            runs: 10,
            kept: 50,
            margin_percent: 10,
            margin_least: 256 * MIB,
            unmeasured: 32 * GIB,
        }
    }
}

/// What one execution of a run held at its peak.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Measured {
    /// Held memory, excluding page cache the kernel can reclaim.
    pub held_peak: u64,
    /// The jobs it had. 0 means not known.
    #[serde(default)]
    pub jobs: usize,
    /// When this execution ended, in microseconds of UTC.
    pub at_us: i64,
}

/// By key and run id. The id identifies repeated executions of one run.
type Saved = BTreeMap<String, BTreeMap<String, Measured>>;

/// A shared history of measured runs.
pub struct Peaks {
    file: PathBuf,
    kept: usize,
    saved: Saved,
}

impl Peaks {
    /// Read `file`, or start empty where it does not exist yet. Keep at most
    /// `kept` runs per key when recording. Opening does not shorten the history.
    pub fn open(file: &Path, kept: usize) -> io::Result<Peaks> {
        Ok(Peaks {
            file: file.to_owned(),
            kept,
            saved: read(file)?,
        })
    }

    /// Merge this measurement into the shared file and write it atomically.
    /// A zero peak is no measurement and changes nothing.
    pub fn record(&mut self, key: &str, run: &str, m: Measured) -> io::Result<()> {
        if m.held_peak == 0 {
            return Ok(());
        }
        let lock = sidecar(&self.file, "lock")?;
        if let Some(parent) = lock.parent() {
            fs::create_dir_all(parent)?;
        }
        let gate = fs::File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock)?;
        let _gate =
            crate::standby::lock::Lock::acquire(gate, true)?.expect("waiting for the peaks lock");

        let mut saved = match read(&self.file) {
            Ok(saved) => saved,
            Err(error) => {
                add(&mut self.saved, key, run, m);
                trim(&mut self.saved, self.kept);
                return Err(error);
            }
        };
        merge(&mut saved, std::mem::take(&mut self.saved));
        add(&mut saved, key, run, m);
        trim(&mut saved, self.kept);
        if let Err(error) = write(&self.file, &saved) {
            self.saved = saved;
            return Err(error);
        }
        self.saved = saved;
        Ok(())
    }

    /// What the next run expects to hold: the greatest adjusted expectation of
    /// its newest `figures.runs` runs, or the unmeasured estimate, never over `limit`.
    /// Jobs beyond those of a measured run add `per_job` each. Without a measurement,
    /// a per-job estimate applies to every job instead of `figures.unmeasured`.
    pub fn expect(&self, key: &str, limit: u64, jobs: usize, per_job: u64, f: &Figures) -> u64 {
        let Some(runs) = self.saved.get(key).filter(|_| f.runs > 0) else {
            return unmeasured(limit, jobs, per_job, f);
        };
        let mut newest: Vec<_> = runs.iter().filter(|(_, m)| m.held_peak > 0).collect();
        newest.sort_unstable_by_key(|(id, m)| std::cmp::Reverse((m.at_us, *id)));
        let wanted = newest.into_iter().take(f.runs).map(|(_, m)| {
            let share = m
                .held_peak
                .saturating_mul(f.margin_percent.into())
                .div_ceil(100);
            let peak = m.held_peak.saturating_add(share.max(f.margin_least));
            let extra = usize_to_u64(jobs.saturating_sub(m.jobs));
            peak.saturating_add(per_job.saturating_mul(extra))
        });
        wanted.max().map_or_else(
            || unmeasured(limit, jobs, per_job, f),
            |peak| peak.min(limit),
        )
    }
}

fn unmeasured(limit: u64, jobs: usize, per_job: u64, f: &Figures) -> u64 {
    if per_job > 0 {
        per_job.saturating_mul(usize_to_u64(jobs)).min(limit)
    } else {
        limit.min(f.unmeasured)
    }
}

fn usize_to_u64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

fn add(saved: &mut Saved, key: &str, run: &str, m: Measured) {
    let known = saved
        .entry(key.to_owned())
        .or_default()
        .entry(run.to_owned())
        .or_insert(m);
    known.at_us = known.at_us.max(m.at_us);
    if (m.held_peak, m.jobs) > (known.held_peak, known.jobs) {
        (known.held_peak, known.jobs) = (m.held_peak, m.jobs);
    }
}

fn merge(into: &mut Saved, from: Saved) {
    for (key, runs) in from {
        for (run, m) in runs {
            if m.held_peak > 0 {
                add(into, &key, &run, m);
            }
        }
    }
}

fn trim(saved: &mut Saved, kept: usize) {
    for runs in saved.values_mut() {
        while runs.len() > kept {
            let oldest = runs
                .iter()
                .map(|(id, m)| ((m.at_us, id), id.clone()))
                .min()
                .map(|(_, id)| id)
                .expect("a run over the history limit");
            runs.remove(&oldest);
        }
    }
    saved.retain(|_, runs| !runs.is_empty());
}

fn read(file: &Path) -> io::Result<Saved> {
    let data = match fs::read(file) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Saved::new()),
        result => result?,
    };
    let mut saved: Saved = serde_json::from_slice(&data).map_err(io::Error::other)?;
    for runs in saved.values_mut() {
        runs.retain(|_, m| m.held_peak > 0);
    }
    saved.retain(|_, runs| !runs.is_empty());
    Ok(saved)
}

fn sidecar(file: &Path, kind: &str) -> io::Result<PathBuf> {
    let name = file
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "peaks file has no name"))?;
    let mut sidecar = name.to_os_string();
    sidecar.push(format!(".{kind}"));
    Ok(file.with_file_name(sidecar))
}

fn write(file: &Path, saved: &Saved) -> io::Result<()> {
    let data = serde_json::to_vec(saved).map_err(io::Error::other)?;
    let temporary = sidecar(file, &format!("{}.tmp", uuid::Uuid::new_v4().simple()))?;
    let result = fs::write(&temporary, data).and_then(|()| fs::rename(&temporary, file));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::hub_process::OwnedDir;

    fn figures() -> Figures {
        Figures {
            unmeasured: 8 * GIB,
            ..Figures::default()
        }
    }

    fn measured(at_us: i64, gib: u64) -> Measured {
        Measured {
            held_peak: gib * GIB,
            jobs: 0,
            at_us,
        }
    }

    fn record(peaks: &mut Peaks, key: &str, run: &str, m: Measured) {
        peaks.record(key, run, m).unwrap();
    }

    fn above(gib: u64) -> u64 {
        let peak = gib * GIB;
        peak + (peak.div_ceil(10)).max(256 * MIB)
    }

    #[test]
    fn an_unmeasured_step_expects_its_setting_or_its_per_job_estimate() {
        let dir = OwnedDir::new("kit-peaks").unwrap();
        let peaks = Peaks::open(&dir.path().join("peaks"), 50).unwrap();
        let f = figures();
        assert_eq!(peaks.expect("plain", 32 * GIB, 8, 0, &f), 8 * GIB);
        assert_eq!(peaks.expect("capped", 4 * GIB, 8, 0, &f), 4 * GIB);
        assert_eq!(peaks.expect("jobs", 32 * GIB, 16, GIB, &f), 16 * GIB);
        assert_eq!(peaks.expect("limited", 8 * GIB, 16, GIB, &f), 8 * GIB);
        assert_eq!(
            peaks.expect("disabled", 32 * GIB, 16, GIB, &Figures { runs: 0, ..f }),
            16 * GIB
        );
    }

    #[test]
    fn a_step_expects_its_highest_peak_and_margin_but_never_over_its_limit() {
        let dir = OwnedDir::new("kit-peaks").unwrap();
        let mut peaks = Peaks::open(&dir.path().join("peaks"), 50).unwrap();
        let f = figures();
        record(&mut peaks, "unit", "b01", measured(1, 1));
        record(&mut peaks, "other", "b02", measured(2, 20));
        assert_eq!(peaks.expect("unit", 32 * GIB, 8, 0, &f), above(1));
        record(&mut peaks, "unit", "b03", measured(3, 10));
        assert_eq!(peaks.expect("unit", 32 * GIB, 8, 0, &f), 11 * GIB);
        assert_eq!(peaks.expect("unit", 4 * GIB, 8, 0, &f), 4 * GIB);
        assert_eq!(peaks.expect("missing", 32 * GIB, 8, 0, &f), 8 * GIB);
    }

    #[test]
    fn a_small_peak_gets_the_least_margin_and_a_large_one_its_percentage() {
        let dir = OwnedDir::new("kit-peaks").unwrap();
        let mut peaks = Peaks::open(&dir.path().join("peaks"), 50).unwrap();
        let small = Measured {
            held_peak: 100 * MIB,
            jobs: 0,
            at_us: 1,
        };
        record(&mut peaks, "small", "b01", small);
        record(&mut peaks, "large", "b02", measured(2, 20));
        let f = figures();
        assert_eq!(peaks.expect("small", 32 * GIB, 8, 0, &f), 356 * MIB);
        assert_eq!(peaks.expect("large", 32 * GIB, 8, 0, &f), 22 * GIB);
        let f = Figures {
            margin_percent: 50,
            ..f
        };
        assert_eq!(peaks.expect("large", 32 * GIB, 8, 0, &f), 30 * GIB);
    }

    #[test]
    fn a_high_peak_drops_out_after_the_set_number_of_runs() {
        let dir = OwnedDir::new("kit-peaks").unwrap();
        let mut peaks = Peaks::open(&dir.path().join("peaks"), 50).unwrap();
        record(&mut peaks, "unit", "b01", measured(1, 20));
        let f = Figures {
            runs: 3,
            ..figures()
        };
        for (n, run) in [(2, "b02"), (3, "b03")] {
            record(&mut peaks, "unit", run, measured(n, 10));
            assert_eq!(peaks.expect("unit", 32 * GIB, 8, 0, &f), 22 * GIB);
        }
        record(&mut peaks, "unit", "b04", measured(4, 10));
        assert_eq!(peaks.expect("unit", 32 * GIB, 8, 0, &f), 11 * GIB);
        let more = Figures { runs: 4, ..f };
        assert_eq!(peaks.expect("unit", 32 * GIB, 8, 0, &more), 22 * GIB);
        let none = Figures { runs: 0, ..f };
        assert_eq!(peaks.expect("unit", 32 * GIB, 8, 0, &none), 8 * GIB);
    }

    #[test]
    fn jobs_beyond_a_measured_runs_add_their_estimate() {
        let dir = OwnedDir::new("kit-peaks").unwrap();
        let mut peaks = Peaks::open(&dir.path().join("peaks"), 50).unwrap();
        let mut m = measured(1, 2);
        m.jobs = 2;
        record(&mut peaks, "unit", "b01", m);
        let f = figures();
        let expected = above(2) + 14 * GIB;
        assert_eq!(peaks.expect("unit", 32 * GIB, 16, GIB, &f), expected);
        m = measured(2, 1);
        m.jobs = 16;
        record(&mut peaks, "unit", "b02", m);
        let last = Figures { runs: 1, ..f };
        assert_eq!(peaks.expect("unit", 32 * GIB, 16, GIB, &last), above(1));
        assert_eq!(peaks.expect("unit", 32 * GIB, 16, GIB, &f), expected);
        assert_eq!(peaks.expect("unit", 32 * GIB, 16, 0, &f), above(2));
    }

    #[test]
    fn a_run_measured_twice_keeps_its_highest_peak_and_newest_time() {
        let dir = OwnedDir::new("kit-peaks").unwrap();
        let mut peaks = Peaks::open(&dir.path().join("peaks"), 2).unwrap();
        for (first, retry) in [(2, 22), (22, 2)] {
            let key = format!("{first}-{retry}");
            record(&mut peaks, &key, "same", measured(1, first));
            record(&mut peaks, &key, "new", measured(2, 1));
            record(&mut peaks, &key, "same", measured(3, retry));
            assert_eq!(peaks.expect(&key, 32 * GIB, 8, 0, &figures()), above(22));
            record(&mut peaks, &key, "latest", measured(4, 1));
            let runs = &peaks.saved[&key];
            assert_eq!(runs.len(), 2);
            assert!(!runs.contains_key("new"));
            assert_eq!(runs["same"].at_us, 3);
            assert_eq!(runs["same"].held_peak, 22 * GIB);
        }
    }

    #[test]
    fn the_newest_completions_are_kept_not_the_lowest_run_ids() {
        let dir = OwnedDir::new("kit-peaks").unwrap();
        let file = dir.path().join("peaks");
        let mut peaks = Peaks::open(&file, 3).unwrap();
        for n in 1..=3 {
            record(&mut peaks, "unit", &format!("run-{n}"), measured(n, 2));
        }
        record(&mut peaks, "unit", "run-0", measured(4, 20));
        record(&mut peaks, "unit", "run-4", measured(5, 2));
        let f = Figures {
            runs: 3,
            ..figures()
        };
        assert_eq!(peaks.expect("unit", 32 * GIB, 8, 0, &f), 22 * GIB);
        for (n, run) in [(6, "run-5"), (7, "run-6")] {
            record(&mut peaks, "unit", run, measured(n, 2));
        }
        assert_eq!(peaks.expect("unit", 32 * GIB, 8, 0, &f), above(2));
        assert_eq!(peaks.saved["unit"].len(), 3);
    }

    #[test]
    fn opening_with_a_shorter_history_trims_only_at_the_next_record() {
        let dir = OwnedDir::new("kit-peaks").unwrap();
        let file = dir.path().join("peaks");
        let mut first = Peaks::open(&file, 3).unwrap();
        record(&mut first, "unit", "run-1", measured(1, 20));
        for n in 2..=3 {
            record(&mut first, "unit", &format!("run-{n}"), measured(n, 2));
        }
        let mut next = Peaks::open(&file, 1).unwrap();
        let f = Figures {
            runs: 3,
            ..figures()
        };
        assert_eq!(next.expect("unit", 32 * GIB, 8, 0, &f), 22 * GIB);
        record(&mut next, "unit", "run-4", measured(4, 2));
        let reopened = Peaks::open(&file, 5).unwrap();
        assert_eq!(reopened.saved["unit"].len(), 1);
        assert_eq!(reopened.expect("unit", 32 * GIB, 8, 0, &f), above(2));
    }

    #[test]
    fn processes_merge_their_records_and_reopen_the_same_bytes() {
        let dir = OwnedDir::new("kit-peaks").unwrap();
        let file = dir.path().join("peaks");
        let mut first = Peaks::open(&file, 50).unwrap();
        let mut second = Peaks::open(&file, 50).unwrap();
        record(&mut first, "compiler", "b01", measured(1, 22));
        record(&mut second, "test", "b02", measured(2, 7));
        record(&mut first, "fmt", "b03", measured(3, 1));
        let reopened = Peaks::open(&file, 50).unwrap();
        for (key, gib) in [("compiler", 22), ("test", 7), ("fmt", 1)] {
            assert_eq!(reopened.expect(key, 32 * GIB, 8, 0, &figures()), above(gib));
        }
        assert_eq!(
            fs::read(&file).unwrap(),
            serde_json::to_vec(&reopened.saved).unwrap()
        );
    }

    #[test]
    fn zero_peaks_and_empty_maps_on_disk_are_not_measurements() {
        let dir = OwnedDir::new("kit-peaks").unwrap();
        let file = dir.path().join("peaks");
        let saved = serde_json::json!({
            "zero": {"run": measured(1, 0)},
            "empty": {}
        });
        fs::write(&file, serde_json::to_vec(&saved).unwrap()).unwrap();
        let peaks = Peaks::open(&file, 50).unwrap();
        assert!(peaks.saved.is_empty());
        assert_eq!(peaks.expect("zero", 32 * GIB, 8, 0, &figures()), 8 * GIB);
        assert_eq!(
            peaks.expect("zero", 32 * GIB, 16, GIB, &figures()),
            16 * GIB
        );
    }

    #[test]
    fn zero_peaks_and_unreadable_files_are_not_measurements() {
        let dir = OwnedDir::new("kit-peaks").unwrap();
        let file = dir.path().join("peaks");
        let mut peaks = Peaks::open(&file, 50).unwrap();
        record(&mut peaks, "unit", "b00", measured(1, 0));
        assert!(!file.exists());
        fs::write(&file, "{").unwrap();
        assert!(Peaks::open(&file, 50).is_err());
        assert!(peaks.record("unit", "b01", measured(2, 1)).is_err());
        assert_eq!(peaks.expect("unit", 32 * GIB, 8, 0, &figures()), above(1));
        assert_eq!(fs::read(&file).unwrap(), b"{");
    }
}
