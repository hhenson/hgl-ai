//! The place of a run's scratch (hgl-ai#5453): the unpacked pack, the workspaces and the
//! `TMPDIR` of its steps. It can lie outside `root`, as on a disk in memory. The logs and
//! what a restart needs stay in the run's directory below `root`.
use super::{Settings, cleanup, digest};
use crate::cap::format_size;
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::Check;
use std::{
    fs,
    io::ErrorKind,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};

const FIX: &str = "see `scratch` in [tester] of the host file, the next run looks again";
/// A step that failed with less than this left may have failed for want of room.
const SPENT: u64 = 64 << 20;

pub(super) struct Scratch {
    /// As set.
    dir: PathBuf,
    /// The directory in it that is this tester's alone. Another `root` has another.
    own: String,
    /// What must be free when a run starts.
    least: u64,
    /// The log has said that runs use the default.
    told: AtomicBool,
}

/// What is there now.
enum Found {
    Good {
        dir: PathBuf,
        free: u64,
    },
    Full(u64),
    /// Why it cannot be used.
    Unusable(&'static str),
}

/// Where one run has its scratch, outside `root`.
pub struct Place {
    pub(super) dir: PathBuf,
    /// The tester's root, which no SDK may hold.
    pub(crate) root: PathBuf,
}

fn free(dir: &Path) -> std::io::Result<u64> {
    let fs = rustix::fs::statvfs(dir)?;
    Ok(fs.f_bavail.saturating_mul(fs.f_frsize))
}

/// `dir` as the system names it, also while it is missing itself.
pub(super) fn named(dir: &Path) -> Option<PathBuf> {
    let parent = || Some(dir.parent()?.canonicalize().ok()?.join(dir.file_name()?));
    dir.canonicalize().ok().or_else(parent)
}

impl Scratch {
    /// `root` is the tester's, as the system names it.
    pub fn new(cfg: &Settings, root: &Path) -> Option<Self> {
        Some(Self {
            dir: cfg.scratch.clone()?,
            own: format!("t-{:016x}", digest(root.as_os_str().as_bytes())),
            least: u64::from(cfg.scratch_free_gib) << 30,
            told: AtomicBool::new(false),
        })
    }

    fn look(&self) -> Found {
        let Ok(dir) = self.dir.canonicalize() else {
            return Found::Unusable("is missing");
        };
        if !dir.is_dir() {
            return Found::Unusable("is no directory");
        }
        let Ok(free) = free(&dir) else {
            return Found::Unusable("cannot be read");
        };
        if free < self.least {
            return Found::Full(free);
        }
        match tempfile::tempfile_in(&dir) {
            Ok(_) => Found::Good { dir, free },
            Err(e) if e.kind() == ErrorKind::StorageFull => Found::Full(0),
            Err(_) => Found::Unusable("cannot be written to"),
        }
    }

    fn full(&self, free: u64) -> String {
        format!(
            "the scratch directory has no room: {} free, and a run needs {} \
             (tester.scratch_free_gib)",
            format_size(free),
            format_size(self.least)
        )
    }

    /// For those who ask the running service. It names no path.
    pub fn check(&self) -> Check {
        const NAME: &str = "scratch";
        match self.look() {
            Found::Good { free, .. } => Check::ok(
                NAME,
                format!("in the directory that is set, {} free", format_size(free)),
            ),
            Found::Full(free) => Check::warn(NAME, self.full(free), FIX),
            Found::Unusable(why) => {
                let why = format!("the directory that is set {why}: runs use the default");
                Check::warn(NAME, why, FIX)
            }
        }
    }

    /// Make the place of the run `id`. `None`: the directory cannot be used, and the run
    /// has the default.
    pub fn place(&self, id: &str, root: &Path) -> Result<Option<Place>> {
        let dir = match self.look() {
            Found::Good { dir, .. } => dir,
            Found::Full(free) => bail!(self.full(free)),
            Found::Unusable(why) => {
                if !self.told.swap(true, Ordering::Relaxed) {
                    tracing::warn!("the scratch directory {why}: runs use the default");
                }
                return Ok(None);
            }
        };
        if self.told.swap(false, Ordering::Relaxed) {
            tracing::info!("the scratch directory is there again");
        }
        let own = dir.join(&self.own);
        fs::create_dir_all(&own).context("cannot make the scratch directory")?;
        let real = own.symlink_metadata()?.is_dir();
        ensure!(real, "invalid scratch directory");
        let dir = own.join(id);
        fs::create_dir(&dir).context("cannot make the scratch directory of the run")?;
        Ok(Some(Place {
            dir,
            root: root.to_owned(),
        }))
    }

    /// Remove what the run `id` has there, or with `None` what every run left. Only for
    /// runs whose commands have ended.
    pub fn clear(&self, id: Option<&str>) {
        let Ok(dir) = self.dir.canonicalize() else {
            return;
        };
        let own = dir.join(&self.own);
        let gone = match id {
            // The directory above it is there only once a run had its place in it.
            Some(_) if !own.is_dir() => return,
            Some(id) => own.join(id),
            None => own,
        };
        if let Err(e) = cleanup::task(&gone) {
            tracing::warn!(%e, "scratch is left for the next start");
        }
    }
}

impl Place {
    /// Why a failure of a step with the output `log` shows nothing about the change.
    pub(crate) fn spoiled(&self, log: &[u8]) -> Option<String> {
        // What the system says for ENOSPC on Linux and macOS. A test that failed can have
        // removed its files by now.
        static SAID: LazyLock<regex::bytes::Regex> =
            LazyLock::new(|| regex::bytes::Regex::new("No space left on device").unwrap());
        if !self.dir.is_dir() {
            return Some("the scratch directory went away while the step ran".into());
        }
        let spent = free(&self.dir).is_ok_and(|free| free < SPENT);
        (spent || SAID.is_match(log))
            .then(|| "the scratch directory ran out of room (tester.scratch)".into())
    }
}

#[cfg(test)]
mod tests {
    use super::super::Lane;
    use super::*;
    use serde_json::{Value, json};

    const ID: &str = "20261218-172233-9c04ee";

    fn lane(root: &Path, more: Value) -> Result<Lane> {
        let mut cfg = json!({"host":"test-a","root":root});
        for (name, value) in more.as_object().unwrap() {
            cfg[name] = value.clone();
        }
        Lane::with_method(serde_json::from_value(cfg)?, crate::cap::Method::Rlimit)
    }

    fn entries(dir: &Path) -> usize {
        fs::read_dir(dir).unwrap().count()
    }

    #[test]
    fn without_the_setting_a_run_has_its_scratch_below_root() {
        let root = tempfile::tempdir().unwrap();
        let lane = lane(root.path(), json!({})).unwrap();
        assert!(lane.scratch_check().is_none());
        assert!(lane.place(ID).unwrap().is_none());
        lane.clear_scratch(Some(ID));
        lane.clear_scratch(None);
    }

    #[test]
    fn a_set_directory_holds_a_run_until_its_end_or_the_next_start() {
        let (root, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let scratch = tempfile::tempdir().unwrap();
        let set = json!({"scratch":scratch.path(),"scratch_free_gib":0});
        let first = lane(root.path(), set.clone()).unwrap();
        let second = lane(other.path(), set.clone()).unwrap();
        // Before any run there is nothing to remove.
        first.clear_scratch(Some(ID));
        first.clear_scratch(None);
        assert_eq!(entries(scratch.path()), 0);

        let line = first.scratch_check().unwrap().line();
        assert!(line.starts_with("ok"), "{line}");
        assert!(!line.contains(scratch.path().to_str().unwrap()), "{line}");
        let place = first.place(ID).unwrap().unwrap();
        let beside = second.place(ID).unwrap().unwrap();
        let real = scratch.path().canonicalize().unwrap();
        assert!(place.dir.starts_with(real));
        assert_ne!(place.dir, beside.dir);
        fs::write(place.dir.join("file"), b"x").unwrap();
        // Who reads a reason elsewhere gets no path of it.
        let text = format!("{}: denied", place.dir.display());
        let told = crate::redact::shared(&text, &first.roots(), 200);
        assert!(
            told.starts_with("[path]") && !told.contains("tmp"),
            "{told}"
        );

        first.clear_scratch(Some(ID));
        assert!(!place.dir.exists() && beside.dir.exists());
        // After a kill the next start of the same tester removes it.
        first.place(ID).unwrap().unwrap();
        lane(root.path(), set).unwrap().clear_scratch(None);
        assert!(!place.dir.exists() && beside.dir.exists());
    }

    #[test]
    fn a_missing_directory_leaves_the_default_until_it_is_there() {
        let (root, at) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let scratch = at.path().join("memory");
        let lane = lane(root.path(), json!({"scratch":scratch,"scratch_free_gib":0})).unwrap();
        let warned = |lane: &Lane, why: &str| {
            let line = lane.scratch_check().unwrap().line();
            assert!(!line.starts_with("ok") && line.contains(why), "{line}");
            assert!(!line.contains(at.path().to_str().unwrap()), "{line}");
        };
        warned(&lane, "is missing: runs use the default");
        assert!(lane.place(ID).unwrap().is_none());
        assert!(!scratch.exists(), "the tester does not make it");
        fs::write(&scratch, b"").unwrap();
        warned(&lane, "is no directory");
        assert!(lane.place(ID).unwrap().is_none());
        fs::remove_file(&scratch).unwrap();
        fs::create_dir(&scratch).unwrap();
        assert!(lane.scratch_check().unwrap().line().starts_with("ok"));
        assert!(lane.place(ID).unwrap().is_some());
    }

    #[test]
    fn a_directory_without_room_takes_no_run() {
        let (root, scratch) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let set = json!({"scratch":scratch.path(),"scratch_free_gib":u32::MAX});
        let lane = lane(root.path(), set).unwrap();
        let why = lane.place(ID).err().unwrap().to_string();
        assert!(why.contains("has no room"), "{why}");
        assert_eq!(entries(scratch.path()), 0);
        let line = lane.scratch_check().unwrap().line();
        assert!(!line.starts_with("ok") && line.contains("has no room"));
    }

    #[test]
    fn a_failure_for_want_of_room_is_not_the_changes() {
        let dir = tempfile::tempdir().unwrap();
        let place = Place {
            dir: dir.path().join(ID),
            root: dir.path().into(),
        };
        let gone = place.spoiled(b"").unwrap();
        assert!(gone.contains("went away"), "{gone}");
        fs::create_dir(&place.dir).unwrap();
        let full = place.spoiled(b"write: No space left on device (os error 28)\n");
        assert!(full.unwrap().contains("ran out of room"));
        // Where the machine of this test has room, other output is the change's.
        if free(&place.dir).unwrap() > 2 * SPENT {
            assert_eq!(place.spoiled(b"assertion failed\n"), None);
        }
    }

    #[test]
    fn scratch_in_memory_is_taken_off_the_pool() {
        let (root, scratch) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let gib = 1u64 << 30;
        let pool = |more: Value| {
            let mut set = json!({"resources":{"concurrency":1,"step_pool_gib":2,
                "step_reserve_gib":0}});
            for (name, value) in more.as_object().unwrap() {
                set[name] = value.clone();
            }
            lane(root.path(), set).map(|lane| lane.step_figures().1.unwrap())
        };
        let ram = crate::driver::admission::physical_memory().unwrap();
        let whole = ram.min(2 * gib);
        assert_eq!(pool(json!({})).unwrap(), whole);
        let with = |memory| json!({"scratch":scratch.path(),"scratch_memory_gib":memory});
        assert_eq!(pool(with(0)).unwrap(), whole);
        assert_eq!(pool(with(1)).unwrap(), whole - gib);
        // Without the directory the figure counts for nothing.
        assert_eq!(pool(json!({"scratch_memory_gib":1})).unwrap(), whole);
        let why = pool(with(2)).unwrap_err().to_string();
        assert!(why.starts_with("scratch_memory_gib"), "{why}");
        let why = pool(json!({"scratch":"memory"})).unwrap_err().to_string();
        assert!(why.contains("not an absolute path"), "{why}");
    }
}
