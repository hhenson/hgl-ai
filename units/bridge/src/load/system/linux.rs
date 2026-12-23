//! Linux: `/proc`, and udev's records for the devices of a ZFS pool.
use super::{Device, Room, Ticks};
use std::{collections::BTreeMap, fs, os::unix::fs::MetadataExt, path::Path};

/// The unit of `/proc/diskstats`, whatever the device's own.
const SECTOR: u64 = 512;

fn stat() -> Option<String> {
    fs::read_to_string("/proc/stat").ok()
}

pub fn cpu() -> Option<Ticks> {
    ticks(&stat()?)
}

pub fn cores() -> Option<u64> {
    count(&stat()?)
}

pub fn memory() -> Option<Room> {
    room(&fs::read_to_string("/proc/meminfo").ok()?)
}

pub fn block(fs: &libc::statfs) -> u64 {
    // The unit of the block counts, which some file systems leave at 0.
    let unit = if fs.f_frsize > 0 {
        fs.f_frsize
    } else {
        fs.f_bsize
    };
    u64::try_from(unit).unwrap_or(0)
}

/// The volume's own device, or those of its ZFS pool. Another file system that
/// has no device of its own (btrfs, overlay, a network's) has none here.
pub fn devices(work: &Path) -> Option<BTreeMap<String, Device>> {
    let dev = work.metadata().ok()?.dev();
    let own = format!("{}:{}", libc::major(dev), libc::minor(dev));
    let stats = fs::read_to_string("/proc/diskstats").ok()?;
    let found = counters(&stats, std::slice::from_ref(&own));
    if !found.is_empty() {
        return Some(found);
    }
    let mounts = fs::read_to_string("/proc/self/mountinfo").ok()?;
    let pool = pool(&mounts, &own)?;
    let guid = fs::read_to_string(format!("/proc/spl/kstat/zfs/{pool}/guid")).ok()?;
    let members = members(Path::new("/run/udev/data"), guid.trim());
    Some(counters(&stats, &members))
}

/// Time in a guest is in `user` and `nice` too, so the two columns after
/// `steal` are not added.
fn ticks(stat: &str) -> Option<Ticks> {
    let line = stat.lines().find_map(|l| l.strip_prefix("cpu "))?;
    let all = line.split_whitespace().take(8).map(|n| n.parse().ok());
    let all: Vec<u64> = all.collect::<Option<_>>()?;
    let total = all.iter().sum();
    let idle = all.get(3)? + all.get(4)?;
    Some(Ticks {
        busy: total - idle,
        total,
    })
}

fn count(stat: &str) -> Option<u64> {
    let core = |l: &&str| {
        l.strip_prefix("cpu")
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
    };
    let cores = stat.lines().filter(core).count() as u64;
    (cores > 0).then_some(cores)
}

fn room(meminfo: &str) -> Option<Room> {
    let bytes = |key: &str| {
        let line = meminfo.lines().find_map(|l| l.strip_prefix(key))?;
        let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
        kib.checked_mul(1024)
    };
    let total = bytes("MemTotal:")?;
    Some(Room {
        used: total.checked_sub(bytes("MemAvailable:")?)?,
        total,
    })
}

/// The rows of the devices `wanted`, each as `major:minor`.
fn counters(diskstats: &str, wanted: &[String]) -> BTreeMap<String, Device> {
    let row = |line: &str| {
        let at: Vec<&str> = line.split_whitespace().collect();
        let number = |i: usize| at.get(i)?.parse::<u64>().ok();
        let id = format!("{}:{}", at.first()?, at.get(1)?);
        let device = Device {
            busy_ms: Some(number(12)?),
            bytes: (number(5)? + number(9)?) * SECTOR,
        };
        wanted.contains(&id).then(|| ((*at[2]).to_owned(), device))
    };
    diskstats.lines().filter_map(row).collect()
}

/// The ZFS pool of the file system that is mounted as the device `dev`.
fn pool<'a>(mountinfo: &'a str, dev: &str) -> Option<&'a str> {
    mountinfo.lines().find_map(|line| {
        let (mount, source) = line.split_once(" - ")?;
        if mount.split(' ').nth(2) != Some(dev) {
            return None;
        }
        let dataset = source.strip_prefix("zfs ")?.split(' ').next()?;
        dataset.split('/').next()
    })
}

/// The block devices that udev found to be of the pool `guid`: a record is
/// named `b<major>:<minor>`.
fn members(records: &Path, guid: &str) -> Vec<String> {
    let id = format!("E:ID_FS_UUID={guid}");
    let member = |entry: fs::DirEntry| {
        let name = entry.file_name().into_string().ok()?;
        let dev = name.strip_prefix('b')?.to_owned();
        let record = fs::read_to_string(entry.path()).ok()?;
        let has = |wanted: &str| record.lines().any(|l| l == wanted);
        (has("E:ID_FS_TYPE=zfs_member") && has(&id)).then_some(dev)
    };
    let Ok(records) = fs::read_dir(records) else {
        return Vec::new();
    };
    records.flatten().filter_map(member).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAT: &str = "cpu  100 10 50 800 40 0 5 3 60 6\n\
        cpu0 50 5 25 400 20 0 3 1 30 3\ncpu1 50 5 25 400 20 0 2 2 30 3\nintr 5\n";

    #[test]
    fn busy_is_all_but_idle_and_waiting_and_counts_a_guest_once() {
        let ticks = ticks(STAT).unwrap();
        assert_eq!((ticks.busy, ticks.total), (168, 1008));
        assert_eq!(count(STAT), Some(2));
        assert_eq!(super::ticks("cpu  1 2 x 4 5\n"), None);
        assert_eq!(super::ticks("cpu  1 2 3\n"), None);
        assert_eq!(count("intr 5\n"), None);
    }

    #[test]
    fn memory_used_is_the_total_less_what_is_available() {
        let all = "MemTotal:  100 kB\nMemFree:  10 kB\nMemAvailable:   40 kB\n";
        let found = room(all).unwrap();
        assert_eq!((found.used, found.total), (60 << 10, 100 << 10));
        // An old kernel does not state it, and free memory is not the same.
        assert_eq!(room("MemTotal:  100 kB\nMemFree:  10 kB\n"), None);
    }

    const DISKS: &str = " 259 10 nvme0n1 9 0 9 9 9 0 9 9 0 9 9 0 0 0 0 0 0\n \
         259 11 nvme0n1p1 7 1 100 5 8 2 300 6 0 4500 11 0 0 0 0 0 0\n \
         259 14 nvme2n1p1 7 1 10 5 8 2 30 6 0 70 11\n 8 1 sda1 1 2\n";

    #[test]
    fn a_devices_counters_are_its_own_row() {
        let one = |id: &str| counters(DISKS, &[id.to_owned()]);
        let device = Device {
            busy_ms: Some(4500),
            bytes: 400 * 512,
        };
        assert_eq!(one("259:11"), [("nvme0n1p1".to_owned(), device)].into());
        assert!(one("259:1").is_empty());
        assert!(one("8:1").is_empty(), "a row that is cut short");
    }

    #[test]
    fn a_zfs_volume_has_the_devices_of_its_pool() {
        let mounts = "64 1 0:28 / / rw - zfs rpool/ROOT rw\n\
            139 64 0:55 / /work rw,noatime shared:151 - zfs fast/work/a rw,xattr\n\
            140 64 0:56 / /b rw - btrfs /dev/sda1 rw\n";
        assert_eq!(pool(mounts, "0:55"), Some("fast"));
        assert_eq!(pool(mounts, "0:56"), None);
        assert_eq!(pool(mounts, "0:5"), None);

        let dir = tempfile::tempdir().unwrap();
        let record = |name: &str, kind: &str, id: &str| {
            let text = format!("S:disk\nE:ID_FS_UUID={id}\nE:ID_FS_TYPE={kind}\n");
            fs::write(dir.path().join(name), text).unwrap();
        };
        record("b259:11", "zfs_member", "39265");
        record("b259:14", "zfs_member", "39265");
        record("b259:4", "zfs_member", "3926");
        record("b259:5", "ext4", "39265");
        record("c259:6", "zfs_member", "39265");
        let mut found = members(dir.path(), "39265");
        found.sort();
        assert_eq!(found, ["259:11", "259:14"]);
        assert_eq!(counters(DISKS, &found).len(), 2);
        assert!(members(&dir.path().join("none"), "39265").is_empty());
    }
}
