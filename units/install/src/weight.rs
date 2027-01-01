//! The one thing that an operator may add to a v3 service: its CPU weight.
use crate::{files, managed::Managed, refusal::Found};
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::Dir;
use std::{
    collections::BTreeMap,
    fs::File,
    path::{Path, PathBuf},
};

/// Far more than a weight and its comments need.
const LIMIT: u64 = 16 * 1024;

/// The drop-ins in the directory beside the service file `unit`. An error if one of them is
/// not a plain file that sets only a CPU weight, or if another user could change it.
pub fn drop_ins(managed: &Managed, unit: &Path) -> Result<Vec<PathBuf>> {
    let path = unit.with_extension("service.d");
    let found = read(managed, &path)?;
    Ok(found.keys().map(|name| path.join(name)).collect())
}

/// Refuse a drop-in that the user manager has for `unit` and that is not beside it, such as one
/// at run time or one for several services. `loaded` is its `DropInPaths`.
pub fn only_own(managed: &Managed, unit: &Path, loaded: &str) -> Result<()> {
    if loaded.is_empty() {
        return Ok(());
    }
    let own = drop_ins(managed, unit)?;
    // Their names have no space.
    let other = |path: &&str| own.iter().all(|p| p.as_os_str() != *path);
    if let Some(path) = loaded.split(' ').find(other) {
        bail!("unexpected override of {}: {path}", unit.display());
    }
    Ok(())
}

/// The slots of a pair take turns, so each must have the drop-ins of the first one: the same
/// names with the same text.
pub fn same(managed: &Managed, slots: &[PathBuf]) -> Result<()> {
    let mut first = None;
    for unit in slots {
        let path = unit.with_extension("service.d");
        let has = read(managed, &path)?;
        let (other, wanted) = first.get_or_insert_with(|| (path.clone(), has.clone()));
        ensure!(
            has == *wanted,
            "{} and {} differ: both slots of a pair need the same CPU weight files",
            other.display(),
            path.display()
        );
    }
    Ok(())
}

/// The text of each drop-in in the directory `path` by its name, if all of them pass.
fn read(managed: &Managed, path: &Path) -> Result<BTreeMap<String, String>> {
    let Some(dir) = managed.optional_dir(path)? else {
        return Ok(BTreeMap::new());
    };
    let mut found = BTreeMap::new();
    for entry in Dir::read_from(&dir)? {
        let entry = entry?;
        let name = entry.file_name().to_str().context("unreadable name")?;
        if matches!(name, "." | "..") {
            continue;
        }
        let text = check(&dir, name, managed.uid())
            .with_context(|| format!("cannot take {}", path.join(name).display()))?;
        found.insert(name.into(), text);
    }
    Ok(found)
}

fn check(dir: &File, name: &str, uid: u32) -> Result<String> {
    ensure!(
        plain_name(name),
        "its name must end in .conf and have only letters, digits, '.', '_' and '-'"
    );
    let file = files::open_at(dir, name.as_ref())?;
    let m = file.metadata()?;
    let found = Found::new(&m).file().owner(uid).closed().one_link();
    if let Some(wrong) = found.wrong() {
        bail!("it must be a plain file of this login that nobody else can write: {wrong}");
    }
    let bytes = files::read_bounded(file, LIMIT)?.context("it is too large")?;
    let text = String::from_utf8(bytes)?;
    ensure!(
        only_weight(&text),
        "it must set CPUWeight in [Service] and nothing else"
    );
    Ok(text)
}

/// The user manager lists its drop-ins in one line with a space between them, so a name
/// that needs quotes there is refused.
fn plain_name(name: &str) -> bool {
    name.ends_with(".conf")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// Whether systemd finds a CPU weight of a service in `text`, and nothing else. What it
/// could read in another way than this does is refused: a continued line, and a control
/// character, since a carriage return or a NUL also ends a line for it.
fn only_weight(text: &str) -> bool {
    if text.contains(|c: char| c.is_control() && !matches!(c, '\n' | '\t')) {
        return false;
    }
    let blank = [' ', '\t'];
    let (mut service, mut set) = (false, false);
    let only = text.split('\n').all(|line| {
        let line = line.trim_matches(blank);
        if line.ends_with('\\') {
            return false;
        }
        if line.is_empty() || line.starts_with(['#', ';']) {
            return true;
        }
        if line == "[Service]" {
            service = true;
            return true;
        }
        set = true;
        service
            && line.split_once('=').is_some_and(|(key, value)| {
                key.trim_end_matches(blank) == "CPUWeight"
                    && weight(value.trim_start_matches(blank))
            })
    });
    only && set
}

/// systemd.resource-control: 1 to 10000, `idle`, or nothing for the default.
fn weight(value: &str) -> bool {
    let number = || {
        value.bytes().all(|b| b.is_ascii_digit())
            && value
                .parse::<u32>()
                .is_ok_and(|n| (1..=10_000).contains(&n))
    };
    matches!(value, "" | "idle") || number()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    pub const WEIGHT: &str = "[Service]\nCPUWeight=200\n";

    /// A service file with the drop-in `weight.conf`, which has `text`.
    pub fn weighted(text: &str) -> (OwnedDir, PathBuf, PathBuf) {
        let dir = OwnedDir::new("weight").unwrap();
        mode(dir.path(), 0o700);
        let unit = dir.path().join("hgl-v3-nats.service");
        fs::write(&unit, "").unwrap();
        let own = unit.with_extension("service.d");
        fs::create_dir(&own).unwrap();
        mode(&own, 0o755);
        let file = own.join("weight.conf");
        put(&file, text);
        (dir, unit, file)
    }

    pub fn put(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
        mode(path, 0o644);
    }

    fn mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn only_a_cpu_weight_passes() {
        for text in [
            WEIGHT,
            "# why\n\n[Service]\n; more\n\tCPUWeight = 1 \nCPUWeight=10000",
            "[Service]\nCPUWeight=\nCPUWeight=idle\n",
            "[Service]\nCPUWeight=\n",
        ] {
            assert!(only_weight(text), "{text:?}");
        }
        for text in [
            "",
            "# CPUWeight=200\n",
            "[Service]\n",
            "CPUWeight=200\n",
            "[Unit]\nCPUWeight=200\n",
            "[Service]\nCPUWeight=200\nExecStart=/bin/true\n",
            "[Service]\nCPUWeight=200\nCPUQuota=5%\n",
            "[Service]\nCPUWeight=200\n[Unit]\nAfter=x.service\n",
            "[Service]\nStartupCPUWeight=200\n",
            "[Service]\ncpuweight=200\n",
            "[Service]\nCPUWeight\n",
            "[Service]\nCPUWeight=0\n",
            "[Service]\nCPUWeight=10001\n",
            "[Service]\nCPUWeight=+5\n",
            "[Service]\nCPUWeight=200 # why\n",
            "[Service]\nCPUWeight=2\\\n00\n",
            "[Service]\n# why \\\nCPUWeight=200\n",
            "[Service]\n# why\rExecStart=/bin/true\n",
            "[Service]\n# why\0ExecStart=/bin/true\n",
            "[Service]\r\nCPUWeight=200\r\n",
            "\u{feff}[Service]\nCPUWeight=200\n",
        ] {
            assert!(!only_weight(text), "{text:?}");
        }
    }

    #[test]
    fn each_drop_in_must_pass_and_be_the_users_own() {
        let (dir, unit, file) = weighted(WEIGHT);
        let uid = std::os::unix::fs::MetadataExt::uid(&dir.path().metadata().unwrap());
        let managed = Managed::new(dir.path(), uid);
        let drop_ins = |unit: &Path| super::drop_ins(&managed, unit);
        assert_eq!(drop_ins(&unit).unwrap(), std::slice::from_ref(&file));
        let bare = dir.path().join("none.service");
        assert!(drop_ins(&bare).unwrap().is_empty());

        mode(&file, 0o664);
        let err = format!("{:#}", drop_ins(&unit).unwrap_err());
        let at = file.display().to_string();
        assert!(
            err.contains(&at) && err.contains(": its mode 0664 lets"),
            "{err}"
        );
        mode(&file, 0o600);
        let own = file.parent().unwrap();
        mode(own, 0o775);
        assert!(drop_ins(&unit).is_err());
        mode(own, 0o755);
        assert_eq!(drop_ins(&unit).unwrap().len(), 1);

        let second = own.join("second.conf");
        put(&second, "[Service]\nNice=5\n");
        assert!(drop_ins(&unit).is_err());
        put(&second, WEIGHT);
        assert_eq!(drop_ins(&unit).unwrap().len(), 2);
        fs::remove_file(&second).unwrap();

        let outside = dir.path().join("outside.conf");
        fs::hard_link(&file, &outside).unwrap();
        let err = drop_ins(&unit).unwrap_err();
        assert!(format!("{err:#}").contains("it has 2 hard links"));
        fs::remove_file(&outside).unwrap();
        put(&outside, WEIGHT);
        symlink(&outside, &second).unwrap();
        assert!(drop_ins(&unit).is_err());
        fs::remove_file(&second).unwrap();

        for name in ["weight.txt", "cpu weight.conf", "a\\b.conf"] {
            let odd = own.join(name);
            put(&odd, WEIGHT);
            assert!(drop_ins(&unit).is_err(), "{name}");
            fs::remove_file(odd).unwrap();
        }
        put(&file, &format!("{WEIGHT}{}", "#\n".repeat(LIMIT as usize)));
        assert!(drop_ins(&unit).is_err());
        put(&file, WEIGHT);
        assert_eq!(drop_ins(&unit).unwrap().len(), 1);

        // Nor is the directory followed through a link.
        let moved = dir.path().join("moved");
        fs::rename(own, &moved).unwrap();
        symlink(&moved, own).unwrap();
        assert!(drop_ins(&unit).is_err());
    }
}
