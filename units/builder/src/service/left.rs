//! The places of finished tasks that stand here and that no end removes any more: how many,
//! how large, since when and why (hgl-ai#7349). This only tells. The operator's `tree-remove`
//! removes them.
use super::*;
use hgl_ai_kit::clock::{Time, parse_stamp};
use std::path::PathBuf;

/// By host: what the last look of its builder found.
pub(crate) const LEFT: &str = "doc.builder.left.";

const CHECK: &str = "left places";
const UNPUSHED: &str = "it has work that is not on the forge";
const DONE: &str = "the end of the task is done on record, and the place still stands";
const NO_END: &str = "no end of the task is on record for this host";

/// What State says of a task.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Task {
    Open,
    /// With the forge's time of it.
    Closed(Option<Time>),
    /// State has no such task.
    Unknown,
}

/// No end is proven by this: it only keeps the place of an open task off the list.
pub(crate) async fn task(h: &dyn Hub, repo: &str, issue: u64) -> Result<Task> {
    let token = hgl_ai_kit::hub::key_token(repo).map_err(anyhow::Error::msg)?;
    let name = format!("doc.state.task.{token}.{issue}");
    let Some(doc) = h.doc_get(&name).await? else {
        return Ok(Task::Unknown);
    };
    ensure!(
        doc.value["repo"] == repo && doc.value["issue"] == issue,
        "wrong task in {name}"
    );
    Ok(match doc.value["closed_at"].as_str() {
        Some(at) => Task::Closed(at.parse().ok()),
        None => Task::Open,
    })
}

/// A task's place in tree's list, with all of its trees.
#[derive(Default)]
struct Standing {
    dirs: Vec<PathBuf>,
    created_at: String,
    life: Value,
    in_use: bool,
}

/// The places of tasks on `host` in tree's list `rows`. The pool's are of no task.
fn standing(rows: &Value, host: &str) -> Result<BTreeMap<(String, u64), Standing>> {
    let mut places: BTreeMap<_, Standing> = BTreeMap::new();
    for row in rows.as_array().context("invalid tree list")? {
        let (Some(key), Some(repo), Some(issue)) = (
            row["key"].as_str(),
            row["task"]["repo"].as_str(),
            row["task"]["issue"].as_u64(),
        ) else {
            continue;
        };
        let place = format!("{host}={repo}={issue}");
        let rest = key.strip_prefix(&place);
        if issue >= crate::lane::FIRST_POOL_TREE
            || !rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
        {
            continue;
        }
        let found = places.entry((repo.to_owned(), issue)).or_default();
        found.dirs.extend(row["path"].as_str().map(PathBuf::from));
        let created = row["created_at"].as_str().unwrap_or_default();
        if found.created_at.is_empty() || created < found.created_at.as_str() {
            found.created_at = created.into();
        }
        if !row["life"].is_null() {
            found.life = row["life"].clone();
        }
        found.in_use |= !row["user"].is_null();
    }
    Ok(places)
}

/// The bytes of the files below `dirs`, each file once however many names it has. It follows no link. `None`: `stop` said so first.
fn room(dirs: &[PathBuf], stop: impl Fn() -> bool) -> Option<u64> {
    let mut seen = BTreeSet::new();
    let mut total = 0;
    let mut open: Vec<PathBuf> = dirs.to_vec();
    while let Some(dir) = open.pop() {
        if stop() {
            return None;
        }
        // What goes away meanwhile takes no room.
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                open.push(entry.path());
            } else {
                total += bytes(&meta, &mut seen);
            }
        }
    }
    Some(total)
}

/// The length of a file, as tree's own sizes have it. A further name of one counts nothing.
fn bytes(meta: &std::fs::Metadata, seen: &mut BTreeSet<(u64, u64)>) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    if meta.nlink() > 1 && !seen.insert((meta.dev(), meta.ino())) {
        return 0;
    }
    meta.len()
}

/// The document of `host` for `places`, the oldest first.
fn told(host: &str, owner: i64, at: Time, mut places: Vec<Value>) -> Value {
    places.sort_by(|a, b| {
        let of = |v: &Value| (v["since"].to_string(), v["place"].to_string());
        of(a).cmp(&of(b))
    });
    let sizes = places.iter().map(|p| p["size_bytes"].as_u64());
    let unmeasured = sizes.clone().filter(Option::is_none).count();
    let mut reasons: BTreeMap<&str, u64> = BTreeMap::new();
    for place in &places {
        *reasons
            .entry(place["reason"].as_str().unwrap_or_default())
            .or_default() += 1;
    }
    json!({"host":host,"owner":owner,"looked_at":utc_stamp(at),"count":places.len(),
        "size_bytes":sizes.flatten().sum::<u64>(),"unmeasured":unmeasured,
        "oldest":places.first().map(|p| p["since"].clone()),"reasons":reasons,"places":places})
}

/// The command that removes all of them on `host`.
pub(crate) fn way_out(host: &str) -> String {
    format!("hgl-ai build override tree-remove --left {host} --reason TEXT")
}

fn check_of(found: &Value) -> hgl_ai_kit::Check {
    use hgl_ai_kit::Check;
    let count = found["count"].as_u64().unwrap_or(0);
    if count == 0 {
        return Check::ok(CHECK, "none");
    }
    let host = found["host"].as_str().unwrap_or_default();
    Check::warn(
        CHECK,
        format!(
            "{count} of finished tasks hold {}, the oldest since {}",
            crate::render::left_size(found),
            found["oldest"].as_str().unwrap_or("-")
        ),
        format!(
            "`hgl-ai build left {host}` lists them, `{}` removes them",
            way_out(host)
        ),
    )
}

impl Worker {
    /// Look again soon: a place was left, or one was removed.
    pub(super) fn left_changed(&self) {
        self.left_look.notify_one();
    }

    /// What the last look found. It asks nothing of the hub.
    pub(super) fn left_check(&self) -> Option<hgl_ai_kit::Check> {
        self.left_seen.borrow().clone()
    }

    /// Look once the first look at the checkouts is over, then after each change and every
    /// `waits.left_look`.
    pub(super) async fn follow_left(&self, h: &dyn Hub) {
        self.left_look.notified().await;
        loop {
            if let Err(error) = self.look_at_left(h).await {
                tracing::warn!(%error, "listing the left places needs retry");
            }
            let clock = h.clock();
            tokio::select! {
                () = self.left_look.notified() => {}
                () = self.lane.cfg.waits.pause(clock.as_ref(), |w| w.left_look) => {}
            }
        }
    }

    /// Tell the left places of this host. The list comes before the sizes that are not known
    /// yet, as their walk can take minutes. A place keeps the size that it was found with.
    pub(super) async fn look_at_left(&self, h: &dyn Hub) -> Result<()> {
        let name = format!("{LEFT}{}", self.lane.cfg.host);
        let last = h.doc_get(&name).await?.map(|d| d.value);
        let found = self.left_places(h).await?;
        let mut rows = Vec::new();
        let mut unknown = Vec::new();
        for (mut row, dirs) in found {
            let known = last.iter().flat_map(|d| d["places"].as_array()).flatten();
            let known = known.filter(|old| {
                ["place", "created_at", "life"]
                    .iter()
                    .all(|k| old[*k] == row[*k])
            });
            row["size_bytes"] = known
                .map(|old| old["size_bytes"].clone())
                .next()
                .unwrap_or_default();
            // The paths of a remote executor are not of this host.
            if row["size_bytes"].is_null() && self.lane.cfg.remote.is_none() {
                unknown.push((rows.len(), dirs));
            }
            rows.push(row);
        }
        self.tell_left(h, &name, rows.clone()).await?;
        if unknown.is_empty() {
            return Ok(());
        }
        let (closing, shutdown) = (self.closing.clone(), self.shutdown.clone());
        let sizes = tokio::task::spawn_blocking(move || {
            let stop = || closing.is_cancelled() || shutdown.is_cancelled();
            let sizes = unknown.into_iter().map(|(n, dirs)| (n, room(&dirs, stop)));
            sizes.collect::<Vec<_>>()
        });
        for (n, size) in sizes.await? {
            rows[n]["size_bytes"] = json!(size);
        }
        self.tell_left(h, &name, rows).await
    }

    async fn tell_left(&self, h: &dyn Hub, name: &str, rows: Vec<Value>) -> Result<()> {
        let owner = self.shows.borrow().unwrap_or_default();
        let found = told(&self.lane.cfg.host, owner, h.clock().now(), rows);
        self.left_seen.send_replace(Some(check_of(&found)));
        owner::post_own(h, name, owner, found).await
    }

    /// Each left place of this host, with the directories of its trees. A place whose removal
    /// is still owed is none, nor is that of an open task, nor one without a decision that
    /// ended its task and without a build here: such a one is the bridge's to clear.
    async fn left_places(&self, h: &dyn Hub) -> Result<Vec<(Value, Vec<PathBuf>)>> {
        let host = self.lane.cfg.host.as_str();
        let lane = self.lane.clone();
        let list = tokio::task::spawn_blocking(move || lane.listed()).await??;
        let history = self.history(h).await?;
        // Whether a build of the task had the place here, and whether one is to end yet.
        let mut builds: BTreeMap<(String, u64), bool> = BTreeMap::new();
        for doc in history.values() {
            let r = &doc.value;
            let here = r["host"] == host;
            if let (Some(repo), Some(issue)) = (r["repo"].as_str(), task_issue(r))
                && (here || had(r, host) || r["openings"][host].is_object())
            {
                *builds.entry((repo.to_owned(), issue)).or_default() |= here && pending(r);
            }
        }
        drop(history);
        let mut left = Vec::new();
        for (of, place) in standing(&list, host)? {
            let (repo, issue) = (&of.0, of.1);
            let row = h.doc_get(&landing::landing(h, repo, issue)).await?;
            let row = row.map(|d| d.value).unwrap_or_default();
            let task = task(h, repo, issue).await?;
            let reason = if task == Task::Open {
                continue;
            } else if let Some(why) = row["left"].as_str() {
                why
            } else if row["waiting_for_salvage"] == true {
                UNPUSHED
            } else if task == Task::Unknown
                || builds.get(&of) != Some(&false)
                || row["ended"] == true && !landing::settled(&row)
            {
                continue;
            } else if row["done"] == true {
                DONE
            } else {
                NO_END
            };
            let closed = match task {
                Task::Closed(at) => at,
                _ => None,
            };
            let ended = row["ended_at"].as_str().and_then(|at| at.parse().ok());
            let since = ended.or(closed).or_else(|| parse_stamp(&place.created_at));
            left.push((
                json!({"place":format!("{host}={repo}={issue}"),"repo":repo,"issue":issue,
                    "reason":reason,"since":since.map(utc_stamp),"created_at":place.created_at,
                    "life":place.life,"in_use":place.in_use}),
                place.dirs,
            ));
        }
        Ok(left)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_with_two_names_counts_once_and_no_link_is_followed() {
        let root = tempfile::tempdir().unwrap();
        let (place, other) = (root.path().join("place"), root.path().join("other"));
        for dir in [&place.join("build"), &other] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let write = |path: &std::path::Path| std::fs::write(path, vec![1; 1 << 20]).unwrap();
        write(&place.join("build/one"));
        write(&other.join("large"));
        let dirs = [place.clone()];
        let one = room(&dirs, || false).unwrap();
        assert_eq!(one, 1 << 20);
        std::fs::hard_link(place.join("build/one"), place.join("two")).unwrap();
        std::os::unix::fs::symlink(&other, place.join("link")).unwrap();
        let with_links = room(&dirs, || false).unwrap();
        assert!(with_links < 2 << 20, "{with_links}");
        assert_eq!(room(&dirs, || true), None);
        assert_eq!(room(&[root.path().join("gone")], || false), Some(0));
    }
}
