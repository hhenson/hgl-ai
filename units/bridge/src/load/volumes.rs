//! The volumes that the host file names (hgl-ai#4118). Each is read on a thread
//! of its own: one that does not answer holds up no other, nor a stop, and is not
//! asked again before it has answered.
use super::{Figures, figure, moved, system::*};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Clock, settings};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::oneshot::{self, error::TryRecvError};

const TABLE: &str = "load";

/// The most volumes that the contract takes.
const MOST: usize = 8;

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(deny_unknown_fields)]
pub struct Named {
    name: String,
    path: PathBuf,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    #[serde(default)]
    volumes: Vec<Named>,
}

/// `volumes` of `[load]` of the host file. None are named where it has no list.
pub fn read(file: &Path) -> Result<Vec<Named>> {
    let table: Table = settings::load_from(file, TABLE)?;
    let named = table.volumes.into_iter().map(|named| {
        let path = settings::expand(&named.path.to_string_lossy())?;
        Ok(Named { path, ..named })
    });
    let named = named.collect::<Result<Vec<_>>>()?;
    valid(&named).with_context(|| format!("[{TABLE}] of {}", file.display()))?;
    Ok(named)
}

fn valid(all: &[Named]) -> Result<()> {
    ensure!(all.len() <= MOST, "volumes has more than {MOST}");
    for (i, Named { name, path }) in all.iter().enumerate() {
        let plain = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
        let named = name.len() <= 32
            && name.bytes().next().is_some_and(plain)
            && name.bytes().all(|c| plain(c) || c == b'-');
        ensure!(
            named,
            "the volume name {name:?} is not 1 to 32 of a-z, 0-9 and -"
        );
        ensure!(
            path.is_absolute(),
            "the path of volume {name} is not absolute"
        );
        let again = all[..i].iter().any(|other| other.name == *name);
        ensure!(!again, "two volumes have the name {name}");
    }
    Ok(())
}

/// The names in force, for health.
pub fn shown(all: &[Named]) -> String {
    let one = |n: &Named| format!("{} ({})", n.name, n.path.display());
    all.iter().map(one).collect::<Vec<_>>().join(", ")
}

// Allow a full replacement of the list and work root while the old paths
// are blocked, but bound the threads even if every reload names new paths.
const MAX_PENDING: usize = 2 * (MOST + 1);

#[derive(Default)]
struct Reply {
    volume: Option<Volume>,
    work: Option<Work>,
}

type Answer = oneshot::Receiver<Reply>;

/// What a sample found.
#[derive(Default)]
pub struct Seen {
    pub work: Work,
    pub work_error: Option<String>,
    /// The figures of each, by name.
    pub volumes: Vec<(String, Figures)>,
    /// Why others have none.
    pub missing: Vec<String>,
}

#[derive(Default)]
pub struct Volumes {
    // A reload can forget a name, but cannot cancel a filesystem call.
    pending: BTreeMap<PathBuf, Answer>,
    last: BTreeMap<Named, Volume>,
}

impl Volumes {
    /// Look at each of `all`, for at most `wait_s` seconds together.
    pub async fn sample(
        &mut self,
        all: &[Named],
        work: Option<&Path>,
        machine: &Arc<dyn Machine>,
        clock: &dyn Clock,
        wait_s: u32,
    ) -> Seen {
        self.last.retain(|named, _| all.contains(named));
        // Discard late replies, including those for paths no longer configured.
        self.pending
            .retain(|_, asked| matches!(asked.try_recv(), Err(TryRecvError::Empty)));
        let until = clock.now() + chrono::Duration::seconds(wait_s.into());
        let mut new = Vec::new();
        let paths = all.iter().map(|n| n.path.as_path()).chain(work);
        for path in paths {
            if self.pending.contains_key(path) || self.pending.len() >= MAX_PENDING {
                continue;
            }
            let named = all.iter().any(|n| n.path == path);
            let asked = ask(machine.clone(), path.to_owned(), named, work == Some(path));
            self.pending.insert(path.to_owned(), asked);
            new.push(path);
        }
        let mut replies = BTreeMap::new();
        for path in new {
            let asked = self.pending.get_mut(path).expect("just asked");
            let answer = tokio::select! {
                biased;
                answer = asked => answer.unwrap_or_default(),
                () = clock.until(until) => continue,
            };
            self.pending.remove(path);
            replies.insert(path, answer);
        }

        let mut seen = Seen::default();
        let disk = work.and_then(|path| replies.get_mut(path)?.work.take());
        let why = |path: &Path| {
            if self.pending.contains_key(path) {
                format!("gave no answer in {wait_s} s")
            } else if replies.contains_key(path) {
                "is not there or cannot be read".into()
            } else {
                "could not be checked while too many reads are pending".into()
            }
        };
        if let Some(path) = work {
            match disk {
                Some(disk) => seen.work = disk,
                None => {
                    let reason = why(path);
                    seen.work_error = Some(format!("the work root {} {reason}", path.display()));
                }
            }
        }
        let mut ids = Vec::new();
        for named in all {
            let Named { name, path } = named;
            let Some(is) = replies.get(path.as_path()).and_then(|r| r.volume.as_ref()) else {
                let reason = why(path);
                let path = path.display();
                seen.missing
                    .push(format!("the volume {name}: {path} {reason}"));
                continue;
            };
            // Of two paths on one volume, the first.
            if !ids.contains(&is.id) {
                ids.push(is.id.clone());
                let was = self.last.get(named).filter(|was| was.id == is.id);
                seen.volumes.push((name.clone(), figures(was, is)));
            }
            self.last.insert(named.clone(), is.clone());
        }
        seen
    }
}

fn ask(machine: Arc<dyn Machine>, path: PathBuf, named: bool, work: bool) -> Answer {
    let (answer, asked) = oneshot::channel();
    // Not on the runtime's threads: it ends only once each of those has.
    let look = move || {
        let reply = Reply {
            volume: named.then(|| machine.volume(&path)).flatten(),
            work: work.then(|| machine.work(&path)),
        };
        drop(answer.send(reply));
    };
    if let Err(error) = std::thread::Builder::new()
        .name("volume".into())
        .spawn(look)
    {
        tracing::warn!("no thread to look at a volume: {error}");
    }
    asked
}

fn figures(was: Option<&Volume>, is: &Volume) -> Figures {
    let mut all = Figures::new();
    all.insert("used_bytes".into(), json!(is.room.used));
    all.insert("total_bytes".into(), json!(is.room.total));
    if let Some(was) = was {
        let seconds = is.taken.saturating_sub(was.taken).as_secs_f64();
        for (name, value) in moved(seconds, &was.devices, &is.devices) {
            all.insert(name.into(), figure(name, value));
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn new_paths_wait_for_capacity_until_old_reads_end() {
        let mut volumes = Volumes::default();
        let mut held = Vec::new();
        for n in 0..MAX_PENDING {
            let (send, recv) = oneshot::channel();
            volumes.pending.insert(format!("/old-{n}").into(), recv);
            held.push(send);
        }
        let clock = hgl_ai_kit::ScriptedClock::at_epoch();
        let machine: Arc<dyn Machine> = Arc::new(super::super::tests::Play::default());
        let work = Some(Path::new("/new"));
        let seen = volumes.sample(&[], work, &machine, &clock, 5).await;
        assert!(seen.work_error.unwrap().contains("too many reads"));
        assert_eq!(volumes.pending.len(), MAX_PENDING);

        drop(held);
        let seen = volumes.sample(&[], work, &machine, &clock, 5).await;
        assert!(seen.work_error.is_none());
        assert_eq!(seen.work.disk.unwrap().used, 70);
        assert!(volumes.pending.is_empty());
    }

    #[test]
    fn a_list_that_is_not_whole_and_valid_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let read = |text: &str| {
            std::fs::write(&file, text).unwrap();
            read(&file)
        };
        assert_eq!(read("[tree]\nwork_root='/work'\n").unwrap(), []);
        let one = |name: &str, path: &str| format!("{{name='{name}',path='{path}'}}");
        let list = |all: &[String]| format!("[load]\nvolumes=[{}]\n", all.join(","));
        let good = read(&list(&[one("system", "/"), one("builds-2", "/b")])).unwrap();
        assert_eq!(shown(&good), "system (/), builds-2 (/b)");
        let many = |n: usize| {
            (0..n)
                .map(|i| one(&format!("v{i}"), "/"))
                .collect::<Vec<_>>()
        };
        assert_eq!(read(&list(&many(MOST))).unwrap().len(), MOST);
        for bad in [
            list(&many(MOST + 1)),
            list(&[one("a", "/"), one("a", "/b")]),
            list(&[one("a", "b")]),
            list(&[one("", "/")]),
            list(&[one("-a", "/")]),
            list(&[one("build disk", "/")]),
            list(&[one(&"a".repeat(33), "/")]),
            "[load]\nvolumes=[{name='a'}]\n".into(),
            "[load]\nvolumes=[{name='a',path='/',size=1}]\n".into(),
            "[load]\nvolumes='/'\n".into(),
            "[load]\nvolume=[]\n".into(),
        ] {
            assert!(read(&bad).is_err(), "{bad}");
        }
    }
}
