//! What the system states of its load. Each figure is read by itself: one that
//! is not stated is left out, and holds up no other.
use std::{
    collections::BTreeMap,
    ffi::CString,
    os::unix::ffi::OsStrExt,
    path::Path,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
use linux as host;
#[cfg(target_os = "macos")]
use macos as host;

/// One look at the machine. The counters grow from the system's start: two
/// looks give a share or a rate.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    /// When, on a clock that no one sets.
    pub taken: Duration,
    pub cpu: Option<Ticks>,
    pub cores: Option<u64>,
    pub load: Option<[f64; 3]>,
    pub memory: Option<Room>,
    pub disk: Option<Room>,
    /// The devices of the volume, by name. None where the system names none.
    pub devices: BTreeMap<String, Device>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ticks {
    pub busy: u64,
    pub total: u64,
}

/// In bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Room {
    pub used: u64,
    pub total: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Device {
    /// How long it had work, where the system states it.
    pub busy_ms: Option<u64>,
    /// Read and written.
    pub bytes: u64,
}

/// Work-root figures use the directory's own space, even on a pooled volume.
#[derive(Default)]
pub struct Work {
    pub taken: Duration,
    pub disk: Option<Room>,
    pub devices: BTreeMap<String, Device>,
}

impl Reading {
    pub fn with_work(mut self, work: Work) -> Self {
        self.taken = work.taken;
        self.disk = work.disk;
        self.devices = work.devices;
        self
    }
}

/// One look at a volume.
#[derive(Clone, Debug, PartialEq)]
pub struct Volume {
    /// The same for each path on it.
    pub id: String,
    /// When, on the clock of `Reading::taken`.
    pub taken: Duration,
    pub room: Room,
    pub devices: BTreeMap<String, Device>,
}

pub trait Machine: Send + Sync {
    /// Host counters independent of the work filesystem.
    fn read(&self) -> Reading;
    fn work(&self, path: &Path) -> Work;
    /// The volume of `path`. None where nothing is there.
    fn volume(&self, path: &Path) -> Option<Volume>;
}

/// The machine that this process runs on.
pub struct Here(Instant);

impl Here {
    pub fn new() -> Self {
        Self(Instant::now())
    }
}

impl Machine for Here {
    fn read(&self) -> Reading {
        Reading {
            cpu: host::cpu(),
            cores: host::cores(),
            load: load(),
            memory: host::memory(),
            ..Reading::default()
        }
    }

    fn work(&self, path: &Path) -> Work {
        let work = made(path);
        Work {
            disk: work.and_then(volume),
            devices: work.and_then(host::devices).unwrap_or_default(),
            // Beside the counters that a rate divides by it.
            taken: self.0.elapsed(),
        }
    }

    fn volume(&self, path: &Path) -> Option<Volume> {
        Some(Volume {
            id: host::id(path)?,
            room: host::whole(path)?,
            devices: host::devices(path).unwrap_or_default(),
            taken: self.0.elapsed(),
        })
    }
}

/// A work root that is not made yet will be on the volume of the directory that
/// holds it.
fn made(work: &Path) -> Option<&Path> {
    work.ancestors().find(|p| p.exists())
}

/// The bytes of the work root's volume that a user who is not root can still fill.
pub fn free(work: &Path) -> Option<u64> {
    let fs = statfs(made(work)?)?;
    fs.f_bavail.checked_mul(host::block(&fs))
}

fn load() -> Option<[f64; 3]> {
    let mut load = [0.0; 3];
    // SAFETY: the buffer has room for the three values asked for.
    let n = unsafe { libc::getloadavg(load.as_mut_ptr(), 3) };
    (n == 3).then_some(load)
}

/// statfs(2), since statvfs(3) counts blocks in 32 bits on macOS.
fn statfs(path: &Path) -> Option<libc::statfs> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the path is a C string and `fs` has room for one result, which a
    // call that returns 0 has filled in.
    unsafe { (libc::statfs(path.as_ptr(), fs.as_mut_ptr()) == 0).then(|| fs.assume_init()) }
}

fn volume(path: &Path) -> Option<Room> {
    let fs = statfs(path)?;
    let block = host::block(&fs);
    Some(Room {
        used: fs.f_blocks.checked_sub(fs.f_bfree)?.checked_mul(block)?,
        total: fs.f_blocks.checked_mul(block)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_machine_states_its_figures() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("not/made/yet");
        let here = Here::new();
        let read = here.read().with_work(here.work(&work));
        let cpu = read.cpu.unwrap();
        assert!(cpu.busy > 0 && cpu.busy <= cpu.total, "{read:?}");
        assert!(read.cores.unwrap() > 0, "{read:?}");
        assert!(read.load.unwrap().iter().all(|l| *l >= 0.0), "{read:?}");
        for room in [read.memory.unwrap(), read.disk.unwrap()] {
            assert!(room.total > 0 && room.used <= room.total, "{read:?}");
        }
        assert!(free(&work).unwrap() <= read.disk.unwrap().total, "{read:?}");
        // Linux names none for a volume that is not on a device of its own.
        #[cfg(target_os = "macos")]
        assert!(read.devices.values().any(|d| d.bytes > 0), "{read:?}");
    }

    #[test]
    fn two_paths_on_one_volume_are_the_same_one() {
        let dir = tempfile::tempdir().unwrap();
        let below = dir.path().join("below");
        std::fs::create_dir(&below).unwrap();
        let here = Here::new();
        let [one, two] = [dir.path(), &below].map(|p| here.volume(p).unwrap());
        assert_eq!(one.id, two.id);
        assert!(
            one.room.total > 0 && one.room.used <= one.room.total,
            "{one:?}"
        );
        assert_eq!(here.volume(&below.join("none")), None);
    }

    #[test]
    fn a_machine_with_no_work_root_states_no_disk() {
        let read = Here::new().read();
        assert!(read.disk.is_none() && read.devices.is_empty(), "{read:?}");
        assert!(read.memory.is_some(), "{read:?}");
    }
}
