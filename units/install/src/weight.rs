//! The one thing that an operator may add to a v3 service: its CPU weight.
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

/// Far more than a weight and its comments need.
const LIMIT: u64 = 16 * 1024;

/// The drop-ins in the directory beside the service file `unit`. An error if one of them is
/// not a plain file that sets only a CPU weight, or if another user could change it.
pub fn drop_ins(unit: &Path) -> Result<Vec<PathBuf>> {
    let dir = unit.with_extension("service.d");
    let m = match dir.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        m.is_dir() && private(&m),
        "unsafe directory {}",
        dir.display()
    );
    let mut found = vec![];
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        let text = read(&path).with_context(|| format!("cannot take {}", path.display()))?;
        ensure!(
            path.extension().is_some_and(|e| e == "conf") && only_weight(&text),
            "{} must be a .conf file that sets only CPUWeight in [Service]",
            path.display()
        );
        found.push(path);
    }
    Ok(found)
}

/// This user's, and nobody else can write to it.
fn private(m: &fs::Metadata) -> bool {
    m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o022 == 0
}

fn read(path: &Path) -> Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    ensure!(m.is_file() && private(&m), "unsafe drop-in");
    let mut text = String::new();
    file.take(LIMIT + 1).read_to_string(&mut text)?;
    ensure!(text.len() as u64 <= LIMIT, "oversized drop-in");
    Ok(text)
}

/// Whether systemd finds nothing in `text` but CPU weights of a service. What it could read
/// in another way than this does is refused: a continued line, and a control character, since
/// a carriage return or a NUL also ends a line for it.
fn only_weight(text: &str) -> bool {
    if text.contains(|c: char| c.is_control() && !matches!(c, '\n' | '\t')) {
        return false;
    }
    let blank = [' ', '\t'];
    let mut service = false;
    text.split('\n').all(|line| {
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
        service
            && line.split_once('=').is_some_and(|(key, value)| {
                key.trim_end_matches(blank) == "CPUWeight"
                    && weight(value.trim_start_matches(blank))
            })
    })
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
    use std::os::unix::fs::{PermissionsExt, symlink};

    pub const WEIGHT: &str = "[Service]\nCPUWeight=200\n";

    /// A service file with the drop-in `weight.conf`, which has `text`.
    pub fn weighted(text: &str) -> (OwnedDir, PathBuf, PathBuf) {
        let dir = OwnedDir::new("weight").unwrap();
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
        ] {
            assert!(only_weight(text), "{text:?}");
        }
        for text in [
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
        assert_eq!(drop_ins(&unit).unwrap(), std::slice::from_ref(&file));
        let bare = dir.path().join("none.service");
        assert!(drop_ins(&bare).unwrap().is_empty());

        mode(&file, 0o664);
        assert!(drop_ins(&unit).is_err());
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
        put(&outside, WEIGHT);
        symlink(&outside, &second).unwrap();
        assert!(drop_ins(&unit).is_err());
        fs::remove_file(&second).unwrap();

        put(&own.join("weight.txt"), WEIGHT);
        assert!(drop_ins(&unit).is_err());
    }
}
