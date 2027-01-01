//! The volumes that the host file names (hgl-ai#4118). Each is read on a thread
//! of its own: one that does not answer holds up no other, nor a stop, and is not
//! asked again before it has answered.
use super::{Figures, Time, figure, moved, system::*};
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

/// `volumes` of `[load]` of the host file, at most `most`. None are named where it has no list.
pub fn read(file: &Path, most: u32) -> Result<Vec<Named>> {
    let table: Table = settings::load_from(file, TABLE)?;
    let named = table.volumes.into_iter().map(|named| {
        let path = settings::expand(&named.path.to_string_lossy())?;
        Ok(Named { path, ..named })
    });
    let named = named.collect::<Result<Vec<_>>>()?;
    valid(&named, most).with_context(|| format!("[{TABLE}] of {}", file.display()))?;
    Ok(named)
}

fn valid(all: &[Named], most: u32) -> Result<()> {
    ensure!(
        all.len() <= most as usize,
        "volumes has more than {most}, by load_volumes of [bridge.tuning]"
    );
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

/// The most reads at once, for lists of at most `most` volumes. It allows a full
/// replacement of the list and work root while the old paths are blocked, but bounds
/// the threads even if every reload names new paths.
fn max_pending(most: u32) -> usize {
    2 * (most as usize + 1)
}

// A whole pool and a work directory can have different space figures and
// block on different filesystem calls, even when their paths are identical.
#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
enum Probe {
    Volume(PathBuf),
    Work(PathBuf),
}

enum Reply {
    Volume(Volume),
    Work(Work),
    Missing,
    Late,
}

type Answer = oneshot::Receiver<(Time, Reply)>;

/// What a sample found.
#[derive(Default)]
pub struct Seen {
    pub work: Work,
    pub work_error: Option<String>,
    /// The figures of each, by name.
    pub volumes: Vec<(String, Figures)>,
    /// Why others have none.
    pub missing: Vec<(Named, String)>,
}

#[derive(Default)]
pub struct Volumes {
    // A reload can forget a name, but cannot cancel a filesystem call.
    pending: BTreeMap<Probe, Answer>,
    last: BTreeMap<Named, Volume>,
}

impl Volumes {
    /// Look at each of `all`, for at most `wait_s` seconds together. A list has at most
    /// `most` volumes.
    pub async fn sample(
        &mut self,
        all: &[Named],
        work: Option<&Path>,
        machine: &Arc<dyn Machine>,
        clock: &Arc<dyn Clock>,
        wait_s: u32,
        most: u32,
    ) -> Seen {
        let max_pending = max_pending(most);
        self.last.retain(|named, _| all.contains(named));
        // Discard late replies, including those for paths no longer configured.
        self.pending
            .retain(|_, asked| matches!(asked.try_recv(), Err(TryRecvError::Empty)));
        let until = clock.now() + chrono::Duration::seconds(wait_s.into());
        let mut queue = Vec::new();
        let disk = work.map(|path| Probe::Work(path.to_owned()));
        let probes = all
            .iter()
            .map(|n| Probe::Volume(n.path.clone()))
            .chain(disk.clone());
        for probe in probes {
            if !self.pending.contains_key(&probe) && !queue.contains(&probe) {
                queue.push(probe);
            }
        }
        let mut queue = queue.into_iter();
        let mut active = Vec::new();
        let mut replies = BTreeMap::new();
        // Reuse a slot as soon as any new read finishes. Reads from previous
        // samples still count toward the bound but never hold up this sample.
        loop {
            while self.pending.len() + active.len() < max_pending && clock.now() < until {
                let Some(probe) = queue.next() else { break };
                let asked = ask(machine.clone(), probe.clone(), clock.clone());
                active.push((probe, asked));
            }
            if active.is_empty() {
                break;
            }
            let next = futures::future::select_all(active.iter_mut().map(|(_, asked)| asked));
            let (answer, index, _) = tokio::select! {
                biased;
                answer = next => answer,
                () = clock.until(until) => break,
            };
            let (probe, _) = active.swap_remove(index);
            // A queued reply can have finished on either side of the deadline.
            let reply = match answer {
                Ok((at, reply)) if at < until => reply,
                Ok(_) => Reply::Late,
                Err(_) => Reply::Missing,
            };
            replies.insert(probe, reply);
        }
        self.pending.extend(active);

        let mut seen = Seen::default();
        let why = |probe: &Probe, reply: Option<&Reply>| {
            if self.pending.contains_key(probe) || matches!(reply, Some(Reply::Late)) {
                format!("gave no answer in {wait_s} s")
            } else if reply.is_some() {
                "is not there or cannot be read".into()
            } else if self.pending.len() >= max_pending {
                "could not be checked while too many reads are pending".into()
            } else {
                format!("was not checked before the {wait_s} s deadline")
            }
        };
        if let (Some(path), Some(probe)) = (work, disk) {
            match replies.remove(&probe) {
                Some(Reply::Work(disk)) => seen.work = disk,
                other => {
                    let reason = why(&probe, other.as_ref());
                    seen.work_error = Some(format!("the work root {} {reason}", path.display()));
                }
            }
        }
        let mut ids = Vec::new();
        for named in all {
            let Named { name, path } = named;
            let probe = Probe::Volume(path.clone());
            let Some(Reply::Volume(is)) = replies.get(&probe) else {
                self.last.remove(named);
                let reason = why(&probe, replies.get(&probe));
                let path = path.display();
                seen.missing
                    .push((named.clone(), format!("the volume {name}: {path} {reason}")));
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

fn ask(machine: Arc<dyn Machine>, probe: Probe, clock: Arc<dyn Clock>) -> Answer {
    let (answer, asked) = oneshot::channel();
    // Not on the runtime's threads: it ends only once each of those has.
    let look = move || {
        let reply = match probe {
            Probe::Volume(path) => machine.volume(&path).map_or(Reply::Missing, Reply::Volume),
            Probe::Work(path) => Reply::Work(machine.work(&path)),
        };
        drop(answer.send((clock.now(), reply)));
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

    const MOST: u32 = 8;

    #[tokio::test(start_paused = true)]
    async fn the_deadline_can_pass_before_dispatch_with_slots_free() {
        // Set the deadline at 5 s, dispatch the named read at 3 s and
        // reach the work directory no earlier than 6 s.
        struct Steps(hgl_ai_kit::ScriptedClock);

        #[async_trait::async_trait]
        impl Clock for Steps {
            fn now(&self) -> hgl_ai_kit::Time {
                let at = self.0.now();
                self.0.advance(chrono::Duration::seconds(3));
                at
            }

            async fn until(&self, time: hgl_ai_kit::Time) {
                self.0.until(time).await;
            }
        }

        let clock: Arc<dyn Clock> = Arc::new(Steps(hgl_ai_kit::ScriptedClock::at_epoch()));
        let machine: Arc<dyn Machine> = Arc::new(super::super::tests::Play::default());
        let named = [Named {
            name: "system".into(),
            path: "/".into(),
        }];
        let mut volumes = Volumes::default();
        let work = Some(Path::new("/work"));
        let seen = volumes
            .sample(&named, work, &machine, &clock, 5, MOST)
            .await;
        assert!(volumes.pending.len() < max_pending(MOST));
        assert_eq!(
            seen.work_error.as_deref(),
            Some("the work root /work was not checked before the 5 s deadline")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn new_paths_wait_for_capacity_until_old_reads_end() {
        let mut volumes = Volumes::default();
        let mut held = Vec::new();
        for n in 0..max_pending(MOST) {
            let (send, recv) = oneshot::channel();
            volumes
                .pending
                .insert(Probe::Volume(format!("/old-{n}").into()), recv);
            held.push(send);
        }
        let scripted = hgl_ai_kit::ScriptedClock::at_epoch();
        let clock: Arc<dyn Clock> = Arc::new(scripted.clone());
        let play = Arc::new(super::super::tests::Play::default());
        play.has("/", "system", 100);
        let machine: Arc<dyn Machine> = play;
        let work = Some(Path::new("/work"));
        let seen = volumes.sample(&[], work, &machine, &clock, 5, MOST).await;
        assert!(seen.work_error.unwrap().contains("too many reads"));
        assert_eq!(volumes.pending.len(), max_pending(MOST));

        // With only one slot free, both healthy probes must run each time.
        drop(held.pop());
        let named = [Named {
            name: "system".into(),
            path: "/".into(),
        }];
        for _ in 0..2 {
            let seen = volumes
                .sample(&named, work, &machine, &clock, 5, MOST)
                .await;
            assert!(seen.missing.is_empty());
            assert_eq!(seen.volumes[0].1["used_bytes"], 100);
            assert!(seen.work_error.is_none());
            assert_eq!(seen.work.disk.unwrap().used, 70);
            assert_eq!(volumes.pending.len(), max_pending(MOST) - 1);
            scripted.advance(chrono::Duration::seconds(30));
        }

        drop(held);
        let seen = volumes.sample(&[], work, &machine, &clock, 5, MOST).await;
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
            read(&file, MOST)
        };
        assert_eq!(read("[tree]\nwork_root='/work'\n").unwrap(), []);
        let one = |name: &str, path: &str| format!("{{name='{name}',path='{path}'}}");
        let list = |all: &[String]| format!("[load]\nvolumes=[{}]\n", all.join(","));
        let good = read(&list(&[one("system", "/"), one("builds-2", "/b")])).unwrap();
        assert_eq!(shown(&good), "system (/), builds-2 (/b)");
        let many = |n: u32| {
            (0..n)
                .map(|i| one(&format!("v{i}"), "/"))
                .collect::<Vec<_>>()
        };
        let most = read(&list(&many(MOST))).unwrap();
        assert_eq!(most.len(), MOST as usize);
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
