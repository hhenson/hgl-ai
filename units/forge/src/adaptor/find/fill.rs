//! How the copy is filled and kept. A full read lists every issue and pull request and reads
//! those that differ from the copy; then it asks for the comments that were edited since the
//! last full read, which the list does not show. Between full reads each delivery of the
//! forge has its item read again. Whether a repository is public is asked on its own, often.
//! One worker makes all requests, each a while after the last.
use super::{
    Held, Seen, Target, Texts,
    files::{Comment, Entry, Files, Item, Mark, Text},
};
use crate::{Error, ForgejoForge, MAX_JSON, MAX_LIST, PAGE_LIMIT, Result, http, not_found, resp};
use chrono::{DateTime, Duration, Utc};
use hgl_ai_kit::{
    Clock, Time,
    clock::{parse_stamp, utc_stamp},
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const COMMENTS: &str = "comments of the copy";

/// An item to read again.
pub(super) struct Due {
    /// When the first of what is not in the copy was heard of.
    pub heard: Time,
    /// None: it is read now, and nothing came since.
    at: Option<Time>,
    pub trouble: Option<String>,
}

/// What the copy lacks of a row of a list.
enum Lack {
    Nothing,
    /// The row is newer.
    Row,
    /// The row differs and is of the same second, so either can be the newer one. Or the item
    /// was removed from the copy since the list was asked for.
    Unsure,
}

fn id(row: &Value, field: &str) -> Result<u64> {
    let id = row[field].as_u64().filter(|n| *n > 0);
    id.ok_or_else(|| resp("the copy of the issues", "a row has no number"))
}

fn ids(rows: &[Value]) -> Result<Vec<u64>> {
    rows.iter().map(|row| id(row, "id")).collect()
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn stamp(row: &Value, field: &str) -> Option<String> {
    let at = DateTime::parse_from_rfc3339(row[field].as_str()?).ok()?;
    Some(utc_stamp(at.with_timezone(&Utc)))
}

fn time(row: &Value, field: &str) -> Result<String> {
    stamp(row, field).ok_or_else(|| resp("the copy of the issues", "a row has no time"))
}

fn written(row: &Value) -> Text {
    let by = row["user"]["login"].as_str().filter(|by| !by.is_empty());
    Text {
        body: text(&row["body"]),
        by: by.map(str::to_owned),
        at: stamp(row, "created_at"),
    }
}

/// Its labels in the order of their names, whatever order the forge gives them in.
fn labels(row: &Value) -> Vec<String> {
    let all = row["labels"].as_array().into_iter().flatten();
    let names = all.map(|label| text(&label["name"]));
    let mut names: Vec<String> = names.filter(|name| !name.is_empty()).collect();
    names.sort();
    names
}

/// The issue or pull request that a comment of the repository's list is on.
fn commented(row: &Value) -> Option<u64> {
    let urls = ["issue_url", "pull_request_url"].into_iter();
    urls.filter_map(|field| row[field].as_str())
        .find_map(|url| url.rsplit('/').next()?.parse().ok())
}

/// Whether the forge shows the repository to everybody. One of a `limited` or `private`
/// owner is hidden, though the forge calls it neither private nor internal. What is not
/// said counts as hidden.
fn public(shown: &Value) -> bool {
    shown["private"] == false
        && shown["internal"] == false
        && shown["owner"]["visibility"] == "public"
}

impl Texts {
    /// A delivery says that the repository is private. Only [`Self::look`] says that one is
    /// not.
    pub fn hide(&self, repo: &str) {
        if self.files.contains_key(repo) {
            let mut held = self.held();
            let seen = &mut held.entry(repo.to_owned()).or_default().seen;
            seen.private = Some(true);
            seen.told += 1;
        }
    }

    /// Something of this item changed on the forge.
    pub fn hear(&self, repo: &str, number: u64, now: Time) {
        if !self.files.contains_key(repo) {
            return;
        }
        let target = (repo.to_owned(), number);
        let mut due = self.due();
        let entry = due.entry(target).or_insert(Due {
            heard: now,
            at: None,
            trouble: None,
        });
        entry.at = Some(now);
        drop(due);
        self.wake.notify_one();
    }

    /// This label of the repository has another name now, which changes no issue's time.
    /// What is being read meanwhile is read again by [`Self::refresh`].
    pub fn hear_label(&self, repo: &str, label: &str, now: Time) {
        if !self.files.contains_key(repo) {
            return;
        }
        let on: Vec<u64> = {
            let mut held = self.held();
            let held = held.entry(repo.to_owned()).or_default();
            held.renames += 1;
            let has = |e: &Entry| e.labels.iter().any(|l| l.eq_ignore_ascii_case(label));
            let items = held.items.iter().filter(|(_, e)| has(e));
            items.map(|(n, _)| *n).collect()
        };
        for number in on {
            self.hear(repo, number, now);
        }
    }

    fn renames(&self, repo: &str) -> u64 {
        self.held().get(repo).map_or(0, |h| h.renames)
    }

    fn take(&self, now: Time) -> Option<Target> {
        let mut due = self.due();
        let there = due
            .iter_mut()
            .filter(|(_, d)| d.at.is_some_and(|at| at <= now));
        let (target, entry) = there.min_by_key(|(_, d)| d.at)?;
        entry.at = None;
        Some(target.clone())
    }

    fn settle(&self, target: &Target, outcome: Result<()>, now: Time) {
        let retry = self.figures.now().0.retry_s;
        let mut due = self.due();
        let Some(entry) = due.get_mut(target) else {
            return;
        };
        match outcome {
            Ok(()) if entry.at.is_none() => {
                due.remove(target);
            }
            // Something came meanwhile, and is due already.
            Ok(()) => entry.trouble = None,
            Err(e) => {
                let why = e.to_string();
                if entry.trouble.as_ref() != Some(&why) {
                    tracing::warn!(repo=%target.0, number=target.1, %why, "an issue is not copied");
                }
                entry.trouble = Some(why);
                entry
                    .at
                    .get_or_insert(now + Duration::seconds(retry.into()));
            }
        }
    }

    /// Wait for the copy's next turn to ask the forge.
    async fn pace(&self, clock: &dyn Clock) {
        let last = *self.last.lock().unwrap();
        if let Some(last) = last {
            let pace = self.figures.now().0.pace_ms;
            clock
                .until(last + Duration::milliseconds(pace.into()))
                .await;
        }
        *self.last.lock().unwrap() = Some(clock.now());
    }

    /// Ask of each repository that is due whether it is public. It goes before all else.
    async fn look(&self, clock: &dyn Clock) {
        for repo in &self.repos {
            let name = &repo.repo;
            let next = self.held().get(name).and_then(|h| h.seen.next);
            if !self.files.contains_key(name) || next.is_some_and(|at| at > clock.now()) {
                continue;
            }
            self.pace(clock).await;
            let at = clock.now();
            let told = self.held().entry(name.clone()).or_default().seen.told;
            let shown = match repo.repo_api(name) {
                Ok(api) => repo.get("repository of the copy", &api, MAX_JSON).await,
                Err(e) => Err(e),
            };
            let every = self.figures.now().0.visibility_s;
            let mut held = self.held();
            let seen = &mut held.entry(name.clone()).or_default().seen;
            seen.next = Some(clock.now() + Duration::seconds(every.into()));
            let (private, trouble) = match shown {
                // This answer can be older than what a delivery said meanwhile.
                Ok(_) if seen.told != told => (Some(true), None),
                Ok(shown) => (Some(!public(&shown)), None),
                Err(e) => (None, Some(e.to_string())),
            };
            if let Some(why) = &trouble
                && seen.trouble != trouble
            {
                tracing::warn!(repo=%name, %why, "whether the repository is public is not known");
            }
            *seen = Seen {
                private,
                at: Some(at),
                trouble,
                ..*seen
            };
        }
    }

    /// One page of a list, and how many rows the list has.
    async fn page(
        &self,
        clock: &dyn Clock,
        repo: &ForgejoForge,
        what: &str,
        path: &str,
        page: usize,
    ) -> Result<(Vec<Value>, usize)> {
        if page > http::MAX_PAGES {
            return Err(Error::PageLimit(what.into()));
        }
        self.look(clock).await;
        self.pace(clock).await;
        let sep = if path.contains('?') { '&' } else { '?' };
        let url = repo.url(&format!("{path}{sep}limit={PAGE_LIMIT}&page={page}"));
        let reply = repo.fetch(&url, http::JSON, MAX_LIST, what).await?;
        let reply = reply.ok_or_else(|| not_found(what))?;
        let count = reply
            .header("x-total-count")
            .and_then(|n| n.trim().parse().ok())
            .ok_or_else(|| resp(what, "no X-Total-Count"))?;
        match serde_json::from_str(&reply.body) {
            Ok(Value::Array(rows)) => Ok((rows, count)),
            Ok(Value::Null) => Ok((Vec::new(), count)),
            _ => Err(resp(what, "page is not a JSON array")),
        }
    }

    /// All comments of a list, by their IDs. One that gets shorter meanwhile is begun again,
    /// since a comment can have moved to a page that was read before. One that gets longer
    /// only repeats some. The count does not show a deletion where another comment came, so
    /// the pages before the last are read once more: a deletion on them changes them.
    async fn comments(
        &self,
        clock: &dyn Clock,
        repo: &ForgejoForge,
        path: &str,
    ) -> Result<BTreeMap<u64, Value>> {
        let tries = self.figures.now().0.comment_tries;
        'tries: for _ in 0..tries {
            let (mut found, mut total) = (BTreeMap::new(), None);
            let mut pages = Vec::new();
            for page in 1.. {
                let (rows, count) = self.page(clock, repo, COMMENTS, path, page).await?;
                let before = found.len();
                pages.push(ids(&rows)?);
                for row in rows {
                    found.insert(id(&row, "id")?, row);
                }
                if total.replace(count).is_some_and(|t| count < t) {
                    continue 'tries;
                }
                if found.len() >= count {
                    pages.pop();
                    for (n, first) in pages.iter().enumerate() {
                        let (again, _) = self.page(clock, repo, COMMENTS, path, n + 1).await?;
                        if ids(&again)? != *first {
                            continue 'tries;
                        }
                    }
                    return Ok(found);
                }
                if found.len() == before {
                    continue 'tries;
                }
            }
        }
        Err(Error::ListingChanged(COMMENTS.into()))
    }

    /// Whether the copy lacks what this row of a list shows. A row that is older than the
    /// copy shows nothing. The forge's times are in whole seconds.
    fn lacks(&self, repo: &str, number: u64, row: &Value) -> Result<Lack> {
        let at = time(row, "updated_at")?;
        let held = self.held();
        let held = held.get(repo);
        if held.is_some_and(|h| h.removed.contains(&number)) {
            return Ok(Lack::Unsure);
        }
        let entry = held.and_then(|h| h.items.get(&number));
        let Some(e) = entry.filter(|e| at <= e.updated_at) else {
            return Ok(Lack::Row);
        };
        let differs = row["comments"].as_u64().unwrap_or_default() != e.count
            || row["state"] != e.state.as_str()
            || row["title"] != e.title.as_str()
            || labels(row) != e.labels;
        Ok(match at == e.updated_at && differs {
            true => Lack::Unsure,
            false => Lack::Nothing,
        })
    }

    /// Read an item into the copy. `row`: it is this one, from a list just read, with the
    /// [`Self::renames`] from before that list.
    async fn refresh(
        &self,
        clock: &dyn Clock,
        repo: &ForgejoForge,
        number: u64,
        row: Option<(&Value, u64)>,
    ) -> Result<()> {
        let name = &repo.repo;
        let files = self.files.get(name).ok_or_else(|| not_found(name))?;
        let path = format!("{}/issues/{number}", repo.repo_api(name)?);
        let read;
        let (row, renames) = match row {
            Some(row) => row,
            None => {
                let renames = self.renames(name);
                self.pace(clock).await;
                match repo.get_opt("issue of the copy", &path, MAX_JSON).await? {
                    Some(row) => {
                        read = row;
                        (&read, renames)
                    }
                    None => {
                        files.remove(number)?;
                        if let Some(held) = self.held().get_mut(name) {
                            held.items.remove(&number);
                            held.removed.insert(number);
                        }
                        return Ok(());
                    }
                }
            }
        };
        let state = text(&row["state"]);
        if id(row, "number")? != number || !matches!(state.as_str(), "open" | "closed") {
            return Err(resp("issue of the copy", "the forge gave another record"));
        }
        let count = row["comments"].as_u64().unwrap_or_default();
        let comments = match count {
            0 => Vec::new(),
            _ => {
                let path = format!("{path}/comments");
                let all = self.comments(clock, repo, &path).await?.into_iter();
                let all = all.map(|(id, row)| Comment {
                    id,
                    text: written(&row),
                });
                all.collect()
            }
        };
        let item = Item {
            number,
            title: text(&row["title"]),
            text: written(row),
            state,
            labels: labels(row),
            pull: !row["pull_request"].is_null(),
            created_at: time(row, "created_at")?,
            updated_at: time(row, "updated_at")?,
            count,
            comments,
        };
        files.keep(&item)?;
        let renamed = self.held().get_mut(name).is_some_and(|held| {
            held.items.insert(number, Arc::new(Entry::new(&item)));
            held.renames != renames
        });
        if renamed {
            self.hear(name, number, clock.now());
        }
        Ok(())
    }

    /// Read what the forge told of. It goes before the next request of a full read.
    async fn catch_up(&self, clock: &dyn Clock) {
        loop {
            self.look(clock).await;
            let Some(target) = self.take(clock.now()) else {
                return;
            };
            let repo = self.repos.iter().find(|r| r.repo == target.0);
            let outcome = match repo {
                Some(repo) => self.refresh(clock, repo, target.1, None).await,
                None => Ok(()),
            };
            self.settle(&target, outcome, clock.now());
        }
    }

    /// A full read. What of it fails for one item alone is left to that item.
    async fn walk(&self, clock: &dyn Clock, repo: &ForgejoForge, files: &Files) -> Result<()> {
        let name = &repo.repo;
        let api = repo.repo_api(name)?;
        let begun = clock.now();
        let before = self.held().get(name).and_then(|h| h.mark.clone());
        if before.is_none() {
            let mark = Mark {
                since: utc_stamp(begun),
                complete: false,
            };
            files.set_mark(&mark)?;
            self.held().entry(name.clone()).or_default().mark = Some(mark);
        }
        let mut seen = BTreeSet::new();
        let (mut page, mut total) = (1, None);
        loop {
            self.catch_up(clock).await;
            let path = format!("{api}/issues?state=all");
            let what = "issues of the copy";
            let renames = self.renames(name);
            if let Some(held) = self.held().get_mut(name) {
                held.removed.clear();
            }
            let (rows, count) = self.page(clock, repo, what, &path, page).await?;
            let fewer = total.replace(count).is_some_and(|t| count < t);
            for row in &rows {
                let number = id(row, "number")?;
                seen.insert(number);
                // An event can have come since the list was read. The copy is newer then.
                self.catch_up(clock).await;
                let row = match self.lacks(name, number, row)? {
                    Lack::Nothing => continue,
                    Lack::Row => Some((row, renames)),
                    Lack::Unsure => None,
                };
                if let Err(e) = self.refresh(clock, repo, number, row).await {
                    self.hear(name, number, clock.now());
                    let target = (name.clone(), number);
                    if let Some(due) = self.due().get_mut(&target) {
                        due.at = None;
                    }
                    self.settle(&target, Err(e), clock.now());
                }
            }
            // The newest stand first, so a new one only repeats rows. One that was deleted
            // moves the others to the page before.
            if fewer && page > 1 {
                page -= 1;
            } else if rows.is_empty() {
                break;
            } else {
                page += 1;
            }
        }
        let gone: Vec<u64> = {
            let held = self.held();
            let items = held.get(name).into_iter().flat_map(|h| h.items.keys());
            items.filter(|n| !seen.contains(n)).copied().collect()
        };
        for number in gone {
            self.hear(name, number, clock.now());
        }
        if let Some(since) = before.and_then(|mark| parse_stamp(&mark.since)) {
            self.edited(clock, repo, files, since).await?;
        }
        self.catch_up(clock).await;
        self.held().entry(name.clone()).or_default().listed = Some(begun);
        Ok(())
    }

    /// Hear of each item with a comment that was changed since then and that the copy does
    /// not have so.
    async fn edited(
        &self,
        clock: &dyn Clock,
        repo: &ForgejoForge,
        files: &Files,
        since: Time,
    ) -> Result<()> {
        let skew = Duration::seconds(self.figures.now().0.skew_s.into());
        let since = (since - skew).format("%Y-%m-%dT%H:%M:%SZ");
        let path = format!(
            "{}/issues/comments?since={since}",
            repo.repo_api(&repo.repo)?
        );
        let mut found: BTreeMap<u64, Vec<(u64, String)>> = BTreeMap::new();
        for (id, row) in self.comments(clock, repo, &path).await? {
            if let Some(number) = commented(&row) {
                let body = text(&row["body"]);
                found.entry(number).or_default().push((id, body));
            }
        }
        for (number, comments) in found {
            let item = files.item(number);
            let same = item.is_some_and(|i| {
                let has = |(id, body): &(u64, String)| {
                    let mut own = i.comments.iter();
                    own.any(|c| c.id == *id && c.text.body == *body)
                };
                comments.iter().all(has)
            });
            if !same {
                self.hear(&repo.repo, number, clock.now());
            }
        }
        Ok(())
    }

    /// The copy on the disk is deleted, so it is filled again.
    fn deleted(&self, repo: &str, files: &Files) -> bool {
        let mut held = self.held();
        let Some(held) = held.get_mut(repo) else {
            return false;
        };
        if held.mark.is_none() || files.mark().is_some() {
            return false;
        }
        tracing::warn!(repo, "the copy of the issues is gone, and is filled again");
        *held = Held {
            loaded: true,
            seen: std::mem::take(&mut held.seen),
            ..Held::default()
        };
        true
    }

    /// Once all that a full read found is in the copy, the copy goes up to that read.
    fn finish(&self, repo: &str, files: &Files) {
        if self.due().keys().any(|(name, _)| name == repo) || self.deleted(repo, files) {
            return;
        }
        let mut held = self.held();
        let Some(held) = held.get_mut(repo) else {
            return;
        };
        let Some(begun) = held.listed else { return };
        let mark = Mark {
            since: utc_stamp(begun),
            complete: true,
        };
        match files.set_mark(&mark) {
            Ok(()) => {
                held.mark = Some(mark);
                held.listed = None;
                held.fresh = true;
            }
            Err(e) => held.trouble = Some(e.to_string()),
        }
    }

    /// Read the copy from the disk, once.
    async fn load(&self) {
        let left: Vec<_> = {
            let held = self.held();
            let left = self.files.iter();
            let left = left.filter(|(name, _)| !held.get(*name).is_some_and(|h| h.loaded));
            left.map(|(name, files)| (name.clone(), files.clone()))
                .collect()
        };
        for (name, files) in left {
            let read = tokio::task::spawn_blocking(move || {
                let mark = files.mark();
                // Without the mark nothing says since when a comment can have changed.
                let items = mark.as_ref().map(|_| files.items()).unwrap_or_default();
                let items = items.iter().map(|i| (i.number, Arc::new(Entry::new(i))));
                (mark, items.collect::<BTreeMap<_, _>>())
            });
            let (mark, items) = read.await.unwrap_or_default();
            let mut held = self.held();
            let held = held.entry(name).or_default();
            held.loaded = true;
            held.mark = mark;
            held.items = items;
        }
    }

    /// Do all that is due by now.
    pub async fn once(&self, clock: &dyn Clock) {
        self.load().await;
        // It looks at every repository first, so that none waits for the full read of another.
        self.catch_up(clock).await;
        for repo in &self.repos {
            let name = &repo.repo;
            let Some(files) = self.files.get(name) else {
                continue;
            };
            self.deleted(name, files);
            let next = self.held().get(name).and_then(|h| h.next);
            if next.is_none_or(|at| at <= clock.now()) {
                let outcome = self.walk(clock, repo, files).await;
                let figures = self.figures.now().0;
                let (after, trouble) = match outcome {
                    Ok(()) => (figures.every_s, None),
                    Err(e) => (figures.retry_s, Some(e.to_string())),
                };
                let mut held = self.held();
                let held = held.entry(name.clone()).or_default();
                if let Some(why) = &trouble
                    && held.trouble != trouble
                {
                    tracing::warn!(repo=%name, %why, "the issues could not be read whole");
                }
                held.trouble = trouble;
                held.next = Some(clock.now() + Duration::seconds(after.into()));
            }
            self.finish(name, files);
        }
        self.catch_up(clock).await;
        for (name, files) in &self.files {
            self.finish(name, files);
        }
    }

    /// When there is something to do again. None: once something comes.
    fn next(&self, now: Time) -> Option<Time> {
        let due: Vec<Time> = self.due().values().filter_map(|d| d.at).collect();
        let held = self.held();
        let walks = self.files.keys().flat_map(|name| {
            let held = held.get(name);
            let next = [held.and_then(|h| h.next), held.and_then(|h| h.seen.next)];
            next.map(|at| at.unwrap_or(now))
        });
        walks.chain(due).min()
    }

    pub async fn work(&self, clock: &dyn Clock) {
        loop {
            self.once(clock).await;
            let until = self.next(clock.now());
            let sleep = async {
                match until {
                    Some(at) => clock.until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = self.wake.notified() => (),
                () = sleep => (),
            }
        }
    }
}
