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

type Answer = oneshot::Receiver<(Time, Option<Volume>)>;

#[derive(Default)]
struct One {
    /// A look that has not answered yet.
    asked: Option<Answer>,
    last: Option<Volume>,
}

/// What a sample found.
#[derive(Default)]
pub struct Seen {
    /// The figures of each, by name.
    pub volumes: Vec<(String, Figures)>,
    /// Why others have none.
    pub missing: Vec<String>,
}

#[derive(Default)]
pub struct Volumes(BTreeMap<Named, One>);

impl Volumes {
    /// Look at each of `all`, for at most `wait_s` seconds together.
    pub async fn sample(
        &mut self,
        all: &[Named],
        machine: &Arc<dyn Machine>,
        clock: &Arc<dyn Clock>,
        wait_s: u32,
    ) -> Seen {
        self.0.retain(|named, _| all.contains(named));
        let until = clock.now() + chrono::Duration::seconds(wait_s.into());
        let mut new = Vec::new();
        for named in all {
            let one = self.0.entry(named.clone()).or_default();
            let away = one.asked.as_mut().map(Answer::try_recv);
            // An answer that came after its time is of then, not of now.
            if !matches!(away, Some(Err(TryRecvError::Empty))) {
                one.asked = Some(ask(machine.clone(), named.path.clone(), clock.clone()));
                new.push(named);
            }
        }
        let mut seen = Seen::default();
        let mut ids = Vec::new();
        for named in all {
            let one = self.0.get_mut(named).expect("it was put there above");
            // A timely answer can be queued while we wait for an earlier volume.
            let answer = match &mut one.asked {
                Some(asked) if new.contains(&named) => tokio::select! {
                    biased;
                    answer = asked => {
                        one.asked = None;
                        match answer {
                            Ok((at, volume)) if at < until => Some(volume),
                            Ok(_) => None,
                            Err(_) => Some(None),
                        }
                    },
                    () = clock.until(until) => None,
                },
                _ => None,
            };
            let Named { name, path } = named;
            let mut missing = |why: &str| {
                let path = path.display();
                seen.missing
                    .push(format!("the volume {name}: {path} {why}"));
            };
            match answer {
                None => missing(&format!("gave no answer in {wait_s} s")),
                Some(None) => {
                    missing("is not there or cannot be read");
                }
                Some(Some(is)) => {
                    // Of two paths on one volume, the first.
                    if !ids.contains(&is.id) {
                        ids.push(is.id.clone());
                        let was = one.last.as_ref().filter(|was| was.id == is.id);
                        seen.volumes.push((name.clone(), figures(was, &is)));
                    }
                    one.last = Some(is);
                }
            }
        }
        seen
    }
}

fn ask(machine: Arc<dyn Machine>, path: PathBuf, clock: Arc<dyn Clock>) -> Answer {
    let (answer, asked) = oneshot::channel();
    // Not on the runtime's threads: it ends only once each of those has.
    let look = move || {
        let volume = machine.volume(&path);
        drop(answer.send((clock.now(), volume)));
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
