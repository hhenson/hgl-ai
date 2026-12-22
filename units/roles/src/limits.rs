//! The waits that roles acts on: `[roles]` of the host file (owner, 2026-12-22). They are
//! read again whenever one is about to act, so a change needs no restart. A bad table is
//! refused whole and the last good one stays in force. Every turn is a process of its own,
//! so that one is kept beside the task locks.
use crate::Env;
use hgl_ai_kit::settings::{self, ConfigError};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io::{self, Read as _, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    time::Duration,
};

const KEPT: &str = "settings.json";
const LOCK: &str = "settings.lock";

/// One wait, in seconds.
pub struct Wait {
    name: &'static str,
    default: u64,
    least: u64,
    most: u64,
}

/// Between TERM and KILL for a run that outlived its role. Cap needs up to 10 s of it to
/// end its own tree.
pub const RUN_GRACE: Wait = Wait {
    name: "run_grace",
    default: 15,
    least: 11,
    most: 300,
};
/// For that run to be gone after KILL.
pub const RUN_KILL_WAIT: Wait = Wait {
    name: "run_kill_wait",
    default: 5,
    least: 1,
    most: 60,
};
/// The longest that one git command may wait on the forge. A round end stops at the first
/// that does.
pub const FORGE_ANSWER: Wait = Wait {
    name: "forge_answer",
    default: 600,
    least: 10,
    most: 3600,
};
/// Between TERM and KILL for a command that is ended. TERM lets git remove its lock files,
/// which would block the next try.
pub const CHILD_GRACE: Wait = Wait {
    name: "child_grace",
    default: 5,
    least: 1,
    most: 60,
};
/// For that command's process group to be gone after KILL.
pub const CHILD_KILL_WAIT: Wait = Wait {
    name: "child_kill_wait",
    default: 5,
    least: 1,
    most: 60,
};
/// For the bridge's reply to `prepared`. Without one the turn does nothing.
pub const BRIDGE_ANSWER: Wait = Wait {
    name: "bridge_answer",
    default: 60,
    least: 5,
    most: 600,
};
const ALL: [&Wait; 6] = [
    &RUN_GRACE,
    &RUN_KILL_WAIT,
    &FORGE_ANSWER,
    &CHILD_GRACE,
    &CHILD_KILL_WAIT,
    &BRIDGE_ANSWER,
];

type Seconds = BTreeMap<String, u64>;

/// The waits in force now.
#[derive(Debug, Default)]
pub struct Limits {
    set: Seconds,
    refused: Option<String>,
}

impl Limits {
    pub fn read(env: &Env) -> Self {
        let kept = crate::turn::state_dir(env)
            .map_err(io::Error::other)
            .and_then(Kept::open)
            .inspect_err(|e| tracing::warn!("the last good [roles] settings: {e}"))
            .ok();
        match host_table(env).and_then(|t| of(&t)) {
            Ok(set) => {
                if let Some(kept) = kept
                    && let Err(e) = kept.keep(&set)
                {
                    tracing::warn!("keeping the [roles] settings: {e}");
                }
                Self { set, refused: None }
            }
            Err(why) => {
                tracing::warn!("[roles] is refused: {why}");
                Self {
                    set: kept.and_then(|k| k.last()).unwrap_or_default(),
                    refused: Some(why),
                }
            }
        }
    }

    pub fn get(&self, wait: &Wait) -> Duration {
        Duration::from_secs(self.set.get(wait.name).copied().unwrap_or(wait.default))
    }

    /// The value in force, for the message of what it ended.
    pub fn shown(&self, wait: &Wait) -> String {
        let mut text = format!("[roles] {} is {}s", wait.name, self.get(wait).as_secs());
        if let Some(why) = &self.refused {
            text += &format!(", the last good value; the host file is refused: {why}");
        }
        text
    }
}

fn host_table(env: &Env) -> Result<BTreeMap<String, Value>, String> {
    let Ok(path) = settings::host_file_from(|key| env.get(OsStr::new(key)).cloned()) else {
        return Ok(BTreeMap::new());
    };
    let table = match read_file(&path) {
        Ok(text) => settings::parse_at(&text, &path, "roles"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(source) => Err(ConfigError::Read { path, source }),
    };
    // Only the first line: the rest of a parse error quotes the file.
    table.map_err(|e| {
        let text = e.to_string();
        text.lines().next().unwrap_or_default().to_owned()
    })
}

/// Nothing at the path may hold a turn up: a FIFO without a writer would.
fn read_file(path: &Path) -> io::Result<String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut text = String::new();
    file.take(1 << 20).read_to_string(&mut text)?;
    Ok(text)
}

/// Its refusals name a key that it knows and never a value.
fn of(table: &BTreeMap<String, Value>) -> Result<Seconds, String> {
    let mut set = Seconds::new();
    for (key, value) in table {
        let wait = ALL
            .iter()
            .find(|w| w.name == key)
            .ok_or("it has a key that is not known")?;
        let seconds = value
            .as_str()
            .and_then(settings::parse_duration)
            .ok_or_else(|| format!("{key} is not a duration such as 30s or 2m"))?
            .as_secs();
        if !(wait.least..=wait.most).contains(&seconds) {
            let (least, most) = (wait.least, wait.most);
            return Err(format!("{key} is not from {least}s to {most}s"));
        }
        set.insert(key.clone(), seconds);
    }
    Ok(set)
}

/// The last good table. Its lock is taken before the host file is read, so an older value
/// never replaces a newer one.
struct Kept {
    dir: PathBuf,
    _lock: std::fs::File,
}

impl Kept {
    fn open(dir: PathBuf) -> io::Result<Self> {
        let lock = crate::turn::open_lock(&dir.join(LOCK)).map_err(io::Error::other)?;
        lock.lock()?;
        Ok(Self { dir, _lock: lock })
    }
    fn last(&self) -> Option<Seconds> {
        let set: Seconds = serde_json::from_str(&read_file(&self.dir.join(KEPT)).ok()?).ok()?;
        let fits = |(key, seconds): (&String, &u64)| {
            ALL.iter()
                .any(|w| w.name == key && (w.least..=w.most).contains(seconds))
        };
        set.iter().all(fits).then_some(set)
    }
    fn keep(&self, set: &Seconds) -> io::Result<()> {
        // No kept file reads as the defaults.
        if self.last().unwrap_or_default() == *set {
            return Ok(());
        }
        let mut tmp = tempfile::NamedTempFile::new_in(&self.dir)?;
        tmp.write_all(&serde_json::to_vec(set)?)?;
        tmp.persist(self.dir.join(KEPT))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_table_holds_at_the_next_read_and_a_bad_one_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let env: Env = [
            ("HGL_AI_HOST_FILE".into(), file.clone().into()),
            ("XDG_STATE_HOME".into(), dir.path().into()),
        ]
        .into();
        let grace = |l: &Limits| l.get(&RUN_GRACE).as_secs();
        // No file and no `[roles]` are the defaults.
        assert_eq!(grace(&Limits::read(&env)), 15);
        std::fs::write(&file, "[bridge]\n").unwrap();
        assert_eq!(grace(&Limits::read(&env)), 15);
        std::fs::write(&file, "[roles]\nrun_grace = \"2m\"\n").unwrap();
        let shown = "[roles] run_grace is 120s";
        assert_eq!(Limits::read(&env).shown(&RUN_GRACE), shown);
        for bad in [
            "run_grace = \"s3cret\"",
            "run_grace = 30",
            "run_grace = \"10s\"",
            "run_grace = \"1h\"",
            "run_grace = \"30s\"\ns3cret = \"1s\"",
            "run_grace = [\"s3cret",
        ] {
            std::fs::write(&file, format!("[roles]\n{bad}\n")).unwrap();
            // Each read is a new turn's: the kept file alone carries the value over.
            let text = Limits::read(&env).shown(&RUN_GRACE);
            let refused = format!("{shown}, the last good value; the host file is refused: ");
            assert!(text.starts_with(&refused), "{text}");
            assert!(!text.contains('\n') && !text.contains("s3cret"), "{text}");
        }
        std::fs::remove_file(&file).unwrap();
        assert_eq!(
            Limits::read(&env).shown(&RUN_GRACE),
            "[roles] run_grace is 15s"
        );
        std::fs::write(&file, "roles = 1\n").unwrap();
        assert_eq!(grace(&Limits::read(&env)), 15);
    }
}
