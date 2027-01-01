//! The places of finished tasks that stand here and that no end removes any more: how many,
//! how large, since when and why (hgl-ai#7349). This only tells. The operator's `tree-remove`
//! removes them.
use super::*;
use hgl_ai_kit::clock::{Time, parse_stamp};
use std::path::PathBuf;

/// By host: what the last look of its builder found.
pub(crate) const LEFT: &str = "doc.builder.left.";

/// By the ID of the request: what a removal was to do, and tree's answer.
const SALVAGE: &str = "doc.builder.salvage.";
const CHECK: &str = "left places";
const UNPUSHED: &str = "it has work that is not on the forge";
const DONE: &str = "the end of the task is done on record, and the place still stands";
const NO_END: &str = "no end of the task is on record for this host";
const NOT_CLOSED: &str = "State does not have its task as closed";
/// How `ask` of a listed place begins, and with it the ID of each request for that place. See
/// [`Worker::check_left`] and [`request_id`].
const ASK: &str = "left-";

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
    /// The paths of the readers' own checkouts, which are in `dirs` too.
    readers: BTreeSet<String>,
    created_at: String,
    life: Value,
    /// The present one, where tree has it on record. It is the same on each row of a place.
    opening: Option<String>,
    in_use: bool,
    /// Each tree with the time at which it was made.
    trees: BTreeSet<String>,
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
        found.trees.insert(format!("{key} {created}"));
        if found.created_at.is_empty() || created < found.created_at.as_str() {
            found.created_at = created.into();
        }
        if !row["life"].is_null() {
            found.life = row["life"].clone();
        }
        if let Some(opening) = row["opening"].as_str() {
            found.opening = Some(opening.to_owned());
        }
        found.in_use |= !row["user"].is_null();
        for read in row["reads"].as_array().into_iter().flatten() {
            let path = read["path"].as_str().context("a reader without a path")?;
            found.dirs.push(path.into());
            found.readers.insert(path.to_owned());
            found.in_use |= !read["user"].is_null();
        }
    }
    Ok(places)
}

/// The bytes of the files below `dirs`, each file once however many names it has. It follows
/// no link. `None`: `stop` said so first, or a directory cannot be read.
fn room(dirs: &[PathBuf], stop: impl Fn() -> bool) -> Option<u64> {
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let mut seen = BTreeSet::new();
    let mut total = 0;
    let mut open: Vec<_> = dirs.iter().map(|dir| (dir.clone(), true)).collect();
    while let Some((dir, top)) = open.pop() {
        if stop() {
            return None;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            // What goes away meanwhile takes no room, but a tree itself has to be there.
            Err(e) if gone(&e) && !top => continue,
            Err(_) => return None,
        };
        for entry in entries {
            let entry = entry.ok()?;
            match entry.metadata() {
                Ok(meta) if meta.is_dir() => open.push((entry.path(), false)),
                Ok(meta) => total += bytes(&meta, &mut seen),
                Err(e) if gone(&e) => {}
                Err(_) => return None,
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

/// The first `len` hex digits of the hash of `of`.
fn digest(of: &Value, len: usize) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = hex::encode(Sha256::digest(of.to_string()));
    hash.truncate(len);
    hash
}

/// The ID under which to send the override `body` for a listed place with this `ask`. It is of
/// the whole body, as the kit binds an ID to that. It stays the same until the kit has a
/// refusal on record for it, its own of a late request too: so asking again goes on with a
/// request that had no answer, and never repeats a spent one. Whether another request has begun
/// on the place is for its builder to say, which knows them all.
pub(crate) async fn request_id(h: &dyn Hub, ask: &str, body: &Value) -> Result<String> {
    let body = digest(body, 16);
    for n in 0.. {
        let id = format!("{ask}-{body}-{n}");
        let record = h.doc_get(&format!("doc.builder.override.{id}")).await?;
        if record.is_none_or(|record| record.value["outcome"] != "refused") {
            return Ok(id);
        }
    }
    unreachable!("the numbers do not end")
}

/// Whether the removal `plan` may have reached tree for the place `key` as it stands, in this
/// life and opening, with no answer on record. What is not known of either tells nothing apart.
fn begun(plan: &Value, key: &str, life: &Value, opening: Option<&str>) -> bool {
    let other_life = !plan["life"].is_null() && !life.is_null() && plan["life"] != *life;
    let was = plan["opening"].as_str();
    let other_opening = was.is_some() && opening.is_some() && was != opening;
    plan["key"] == key
        && plan["answer"].is_null()
        && plan["refused"].is_null()
        && !other_life
        && !other_opening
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

    /// Tell the left places of this host. The list comes before the sizes that are due, as
    /// their walk can take minutes. An idle place keeps its size for `waits.left_measure`, as
    /// long as it has the same checkouts.
    pub(super) async fn look_at_left(&self, h: &dyn Hub) -> Result<()> {
        let name = format!("{LEFT}{}", self.lane.cfg.host);
        let last = h.doc_get(&name).await?.map(|d| d.value);
        let now = h.clock().now();
        let fresh = self.lane.cfg.waits.get().left_measure;
        let mut rows = Vec::new();
        let mut due = Vec::new();
        for (mut row, dirs) in self.left_places(h, None).await? {
            let mut known = last.iter().flat_map(|d| d["places"].as_array()).flatten();
            let same = |old: &&Value| {
                ["place", "life", "trees", "readers"]
                    .iter()
                    .all(|k| old[*k] == row[*k])
            };
            let old = known.find(same).cloned().unwrap_or_default();
            for k in ["size_bytes", "measured_at"] {
                row[k] = old[k].clone();
            }
            let at = old["measured_at"].as_str().and_then(parse_stamp);
            let holds = !old["size_bytes"].is_null()
                && old["in_use"] == false
                && row["in_use"] == false
                && at.is_some_and(|at| (now - at).to_std().is_ok_and(|age| age < fresh));
            // The paths of a remote executor are not of this host.
            if !holds && self.lane.cfg.remote.is_none() {
                due.push((rows.len(), dirs));
            }
            rows.push(row);
        }
        self.tell_left(h, &name, rows.clone()).await?;
        if due.is_empty() {
            return Ok(());
        }
        let (closing, shutdown) = (self.closing.clone(), self.shutdown.clone());
        let stop = move || closing.is_cancelled() || shutdown.is_cancelled();
        let stopped = stop.clone();
        let sizes = tokio::task::spawn_blocking(move || {
            let sizes = due.into_iter().map(|(n, dirs)| (n, room(&dirs, &stop)));
            sizes.collect::<Vec<_>>()
        });
        let sizes = sizes.await?;
        if stopped() {
            return Ok(());
        }
        for (n, size) in sizes {
            rows[n]["size_bytes"] = json!(size);
            rows[n]["measured_at"] = utc_stamp(now).into();
        }
        self.tell_left(h, &name, rows).await
    }

    /// The row of `place` as it is now, for the request `id` if that came from the list.
    /// Refused if the place is not as it was listed. The caller holds the cleanup lock and the
    /// fence of the place, which keeps the builds of this host away. Others can still change
    /// it, so the caller has tree remove just the life or the opening of this row.
    pub(super) async fn check_left(
        &self,
        h: &dyn Hub,
        place: &str,
        id: &str,
    ) -> Result<Option<Value>> {
        if !id.starts_with(ASK) {
            return Ok(None);
        }
        let found = self.left_places(h, Some(place)).await?;
        let row = found.into_iter().map(|(row, _)| row).next();
        if let Some(why) = row.as_ref().and_then(|row| row["hold"].as_str()) {
            bail!("{place} stays: {why}");
        }
        let row = row.filter(|row| {
            let rest = row["ask"].as_str().and_then(|ask| id.strip_prefix(ask));
            rest.is_some_and(|rest| rest.starts_with('-'))
        });
        let row = row.with_context(|| {
            format!(
                "{place} is no longer as it was listed: its task was opened again, a build is \
                 to use it, or it changed. Look at `hgl-ai build left {}`",
                self.lane.cfg.host
            )
        })?;
        Ok(Some(row))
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
    ///
    /// `only`: that place alone.
    async fn left_places(
        &self,
        h: &dyn Hub,
        only: Option<&str>,
    ) -> Result<Vec<(Value, Vec<PathBuf>)>> {
        let host = self.lane.cfg.host.as_str();
        let lane = self.lane.clone();
        let list = tokio::task::spawn_blocking(move || lane.listed()).await??;
        let history = self.history(h).await?;
        // Whether a build of the task had the place here, and whether one is to end yet.
        let mut builds: BTreeMap<(String, u64), bool> = BTreeMap::new();
        // The last opening of the place that a build has on record.
        let mut openings: BTreeMap<(String, u64), Value> = BTreeMap::new();
        for doc in history.values() {
            let r = &doc.value;
            let here = r["host"] == host;
            if let (Some(repo), Some(issue)) = (r["repo"].as_str(), task_issue(r))
                && (here || had(r, host) || r["openings"][host].is_object())
            {
                let of = (repo.to_owned(), issue);
                *builds.entry(of.clone()).or_default() |= here && pending(r);
                let opening = &r["openings"][host];
                let last = openings.entry(of).or_default();
                if opening["id"].is_string()
                    && (last.is_null() || landing::opened(last) < landing::opened(opening))
                {
                    *last = opening.clone();
                }
            }
        }
        drop(history);
        let salvages = || h.doc_hold(SALVAGE);
        let salvages = self.salvages.get_or_try_init(salvages).await?;
        let salvages = salvages.newest().await?;
        let mut left = Vec::new();
        for (of, place) in standing(&list, host)? {
            let (repo, issue) = (&of.0, of.1);
            let key = format!("{host}={repo}={issue}");
            // A build that is to end yet can be of a later life than any end on record.
            if only.is_some_and(|only| only != key) || builds.get(&of) == Some(&true) {
                continue;
            }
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
                || !builds.contains_key(&of)
                || row["ended"] == true && !landing::settled(&row)
            {
                continue;
            } else if row["done"] == true {
                DONE
            } else {
                NO_END
            };
            let closed_now = matches!(task, Task::Closed(_));
            let closed = match task {
                Task::Closed(at) => at,
                _ => None,
            };
            let ended = row["ended_at"].as_str().and_then(|at| at.parse().ok());
            let since = ended.or(closed).or_else(|| parse_stamp(&place.created_at));
            // The end tried each opening on record, and the place stands in none of them.
            let recorded = match reason == landing::UNOPENED {
                true => None,
                false => openings.get(&of).and_then(|o| o["id"].as_str()),
            };
            // That of a build can be an earlier one than the place has now.
            let opening = place.opening.as_deref().or(recorded);
            // What the operator is shown and asks for: another life, opening,
            // tree or end is another.
            // Under whatever ID and reason it was asked: another request could remove it twice.
            let mut plans = salvages.iter();
            let begun = plans.find(|(_, d)| begun(&d.value, &key, &place.life, opening));
            let hold = match begun {
                _ if !closed_now => Some(NOT_CLOSED.to_owned()),
                Some((name, _)) => Some(format!(
                    "request {} has begun on it and has no recorded answer from tree. Ask for \
                     that one again by its --id, or check the place by hand",
                    name.strip_prefix(SALVAGE).unwrap_or(name)
                )),
                None => None,
            };
            let ask = hold.is_none().then(|| {
                // Tree's own word of the opening too: one that it lists only later is a change,
                // also where a build has the same one on record.
                let of = json!([
                    key,
                    place.life,
                    place.opening,
                    opening,
                    place.trees,
                    closed,
                    row["ended_by"],
                    row["left_by"],
                    reason
                ]);
                format!("{ASK}{}", digest(&of, 32))
            });
            // Only the builder reads this, to tell whether a size is of the same checkouts.
            let readers = (!place.readers.is_empty()).then(|| digest(&json!(place.readers), 16));
            left.push((
                json!({"place":key,"repo":repo,"issue":issue,"reason":reason,
                    "since":since.map(utc_stamp),"created_at":place.created_at,"life":place.life,
                    "opening":opening,"trees":place.trees,"readers":readers,
                    "in_use":place.in_use,"ask":ask,"hold":hold}),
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
        // A tree that is not there, or that is no directory, has no size: not one of zero.
        assert_eq!(room(&[root.path().join("gone")], || false), None);
        assert_eq!(room(&[place.join("two")], || false), None);
    }
}
