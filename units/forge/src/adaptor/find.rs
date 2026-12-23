//! `req.forge.find`: a search in the text of the issues and pull requests, their titles,
//! texts and comments, in a copy that the adaptor keeps on its disk ([`files`], [`fill`]).
//! The words are compared in memory, all of them in a plain scan; the sentence of a hit is
//! read from the disk.
//!
//! **`next`** names the last row given. An issue that changes after that goes to the front,
//! so the pages after it do not have it.
use super::figures::Source;
use crate::{
    ForgejoForge,
    http::Transport,
    schema,
    text::{places, terms},
};
use hgl_ai_kit::{Check, Clock, Message, Reply, Time, clock::utc_stamp};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    cmp::Reverse,
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::sync::Notify;

mod figures;
mod files;
mod fill;
mod yielding;
pub use figures::Figures;
use files::{Entry, Files, Item, Mark};
pub(super) use yielding::{Counted, Others, Yielding};

pub(super) const REQUEST: &str = "req.forge.find";
/// The one who may read every repository. A bridge asks for a role, and no rule says yet
/// which role may read a private one.
const OPERATOR: &str = "operator";
/// Bytes of an answer, encoded: well under what the hub takes.
const MAX_ANSWER: usize = 256 << 10;
/// The copy is complete to no time while it is filled the first time.
const NEVER: &str = "19700101T000000Z";

/// The repository's bare name and the number.
type Target = (String, u64);

/// The longest hit in characters: a text can repeat the words without an end.
const MAX_HIT: usize = 1000;
/// What the forge said of a repository holds for so many of `visibility_s`.
const LOOKS: i64 = 3;

/// Whether a repository is public, as far as is known.
#[derive(Default)]
struct Seen {
    /// None: not known, which counts as private.
    private: Option<bool>,
    /// When the forge was asked.
    at: Option<Time>,
    /// When it is asked again. None: now.
    next: Option<Time>,
    /// How often a delivery said that it is private.
    told: u64,
    trouble: Option<String>,
}

impl Seen {
    fn public(&self, now: Time, figures: &Figures) -> bool {
        let holds = chrono::Duration::seconds(LOOKS * i64::from(figures.visibility_s));
        self.private == Some(false) && self.at.is_some_and(|at| now - at < holds)
    }
}

/// What is held of one repository.
#[derive(Default)]
struct Held {
    /// The disk was read.
    loaded: bool,
    seen: Seen,
    items: BTreeMap<u64, Arc<Entry>>,
    mark: Option<Mark>,
    /// The start of a full read of which something is still to be copied.
    listed: Option<Time>,
    /// A full read has ended since the start of the adaptor, and events follow it.
    fresh: bool,
    /// The next full read. None: now.
    next: Option<Time>,
    trouble: Option<String>,
}

/// The copy.
pub(super) struct Texts {
    /// Their requests give way ([`Yielding`]).
    repos: Vec<ForgejoForge>,
    /// By repository. Empty where there is no place for them.
    files: BTreeMap<String, Files>,
    figures: Source<Figures>,
    held: Mutex<BTreeMap<String, Held>>,
    due: Mutex<BTreeMap<Target, fill::Due>>,
    /// When the copy last asked the forge.
    last: Mutex<Option<Time>>,
    /// The slowest search since the last check, in milliseconds.
    slowest: Mutex<Option<i64>>,
    wake: Notify,
}

/// `repo` as the copy reads it.
pub(super) fn yielding(
    repo: &ForgejoForge,
    inner: Arc<dyn Transport>,
    others: &Others,
) -> ForgejoForge {
    let others = others.clone();
    ForgejoForge {
        transport: Arc::new(Yielding { inner, others }),
        ..repo.clone()
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Query {
    words: String,
    repos: Vec<String>,
    state: Option<String>,
    from: Option<String>,
    to: Option<String>,
    limit: Option<u64>,
    after: Option<String>,
}

/// The order of the rows: the newest first.
type Rank = (Reverse<String>, Reverse<u64>, String);

/// A search as it goes to a thread of its own.
struct Search {
    query: Query,
    words: Vec<String>,
    /// What is searched for, whichever page of it is asked.
    fields: String,
    after: Option<Rank>,
    rows: Vec<(String, u64, Arc<Entry>)>,
    files: BTreeMap<String, Files>,
    figures: Figures,
}

struct Page {
    issues: Vec<Value>,
    next: Option<String>,
    /// Their files are gone.
    lost: Vec<Target>,
}

/// `<fields>-<time>-<number>-<repository>`, of the last row given.
fn written(fields: &str, (Reverse(at), Reverse(number), repo): &Rank) -> String {
    format!("{fields}-{at}-{number}-{repo}")
}

fn read_next(next: &str) -> Option<(&str, Rank)> {
    let mut parts = next.splitn(4, '-');
    let (fields, at) = (parts.next()?, parts.next()?);
    let number = parts.next()?.parse().ok()?;
    let rank = (Reverse(at.into()), Reverse(number), parts.next()?.into());
    Some((fields, rank))
}

fn fields(body: &Value) -> String {
    let mut body = body.clone();
    if let Some(fields) = body.as_object_mut() {
        fields.remove("after");
        fields.remove("limit");
    }
    hex::encode(&Sha256::digest(body.to_string())[..4])
}

/// The places of the words, in the order of the text. Where there are too many, those with
/// the most words, and of those the first.
fn hits(item: &Item, words: &[String], figures: &Figures) -> Vec<Value> {
    let side = figures.side_chars as usize;
    let own = places(&item.body, words, side).into_iter();
    let own = own.map(|found| (None, found));
    let said = item.comments.iter().flat_map(|c| {
        let found = places(&c.body, words, side).into_iter();
        found.map(move |found| (Some(c.id), found))
    });
    let mut all: Vec<_> = own.chain(said).enumerate().collect();
    all.sort_by_key(|(n, (_, found))| (Reverse(found.terms), *n));
    all.truncate(figures.hits as usize);
    all.sort_by_key(|(n, _)| *n);
    let shown = all.into_iter().map(|(_, (comment, found))| {
        let (mut hit, mut after) = (found.hit, found.after);
        if let Some((end, _)) = hit.char_indices().nth(MAX_HIT) {
            hit.truncate(end);
            after = "\u{2026}".into();
        }
        let mut hit = json!({ "hit": hit });
        if let Some(id) = comment {
            hit["comment"] = json!(id);
        }
        for (field, text) in [("before", found.before), ("after", after)] {
            if !text.is_empty() {
                hit[field] = json!(text);
            }
        }
        hit
    });
    shown.collect()
}

impl Search {
    fn run(self) -> Page {
        let Self {
            query,
            words,
            fields,
            after,
            rows,
            files,
            figures,
        } = self;
        let wanted = |e: &Entry| {
            query.state.as_ref().is_none_or(|state| *state == e.state)
                && query.from.as_ref().is_none_or(|from| e.updated_at >= *from)
                && query.to.as_ref().is_none_or(|to| e.updated_at < *to)
                && words.iter().all(|w| e.folded.contains(w.as_str()))
        };
        let rows = rows.into_iter().filter(|(_, _, e)| wanted(e));
        let mut rows: Vec<(Rank, Arc<Entry>)> = rows
            .map(|(repo, n, e)| ((Reverse(e.updated_at.clone()), Reverse(n), repo), e))
            .filter(|(rank, _)| after.as_ref().is_none_or(|after| rank > after))
            .collect();
        rows.sort_by(|(a, _), (b, _)| a.cmp(b));
        let most = figures.rows as usize;
        let limit = query.limit.and_then(|n| usize::try_from(n).ok());
        let limit = limit.map_or(most, |n| n.min(most));
        let (mut issues, mut lost, mut size) = (Vec::new(), Vec::new(), 0);
        let mut last = None;
        for (rank, entry) in rows.iter().take(limit) {
            let (Reverse(at), Reverse(number), repo) = rank;
            let mut row = json!({ "repo": repo, "issue": number, "title": entry.title,
                "state": entry.state, "updated_at": at });
            match files.get(repo).and_then(|f| f.item(*number)) {
                Some(item) => {
                    let mut hits = hits(&item, &words, &figures);
                    // Whatever the settings allow, one row fits in an answer.
                    while json!(hits).to_string().len() > MAX_ANSWER / 2 {
                        hits.pop();
                    }
                    if !hits.is_empty() {
                        row["hits"] = json!(hits);
                    }
                }
                None => lost.push((repo.clone(), *number)),
            }
            size += row.to_string().len() + 1;
            // One row is always given, so that a search goes on.
            if size > MAX_ANSWER && !issues.is_empty() {
                break;
            }
            issues.push(row);
            last = Some(rank);
        }
        let more = issues.len() < rows.len();
        let next = last.filter(|_| more).map(|rank| written(&fields, rank));
        Page { issues, next, lost }
    }
}

impl Texts {
    /// `dir`: where the copy is. `repos` are [`yielding`].
    pub fn new(
        repos: Vec<ForgejoForge>,
        dir: Option<PathBuf>,
        figures: Figures,
        file: Option<PathBuf>,
    ) -> Self {
        let files = dir.map(|dir| {
            let all = repos.iter().map(|r| {
                let of = r.url(&format!("repos/{}", r.full(&r.repo)));
                (r.repo.clone(), Files::new(dir.join(&r.repo), of))
            });
            all.collect()
        });
        Self {
            repos,
            files: files.unwrap_or_default(),
            figures: Source::new(figures, file, |cfg| cfg.find.clone().valid()),
            held: Mutex::default(),
            due: Mutex::default(),
            last: Mutex::default(),
            slowest: Mutex::default(),
            wake: Notify::new(),
        }
    }

    /// As if every repository were public for ever.
    #[cfg(test)]
    pub fn public(self) -> Self {
        for repo in &self.repos {
            self.held().entry(repo.repo.clone()).or_default().seen = Seen {
                private: Some(false),
                at: Some(Time::MAX_UTC),
                ..Seen::default()
            };
        }
        self
    }

    fn held(&self) -> MutexGuard<'_, BTreeMap<String, Held>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn due(&self) -> MutexGuard<'_, BTreeMap<Target, fill::Due>> {
        self.due.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The repositories to search for this asker, and those that are left out since they
    /// are private or not known to be public.
    fn allowed(
        &self,
        asker: &str,
        asked: &[String],
        now: Time,
    ) -> Result<[Vec<String>; 2], String> {
        let served = |name: &String| {
            let repo = self
                .repos
                .iter()
                .find(|r| r.repo.eq_ignore_ascii_case(name));
            repo.map(|r| r.repo.clone())
                .ok_or_else(|| format!("{name} is not a repository of the forge adaptor"))
        };
        let mut names: Vec<String> = match asked {
            [] => self.repos.iter().map(|r| r.repo.clone()).collect(),
            asked => asked.iter().map(served).collect::<Result<_, _>>()?,
        };
        names.sort();
        names.dedup();
        let figures = self.figures.now().0;
        let held = self.held();
        let public = |name: &String| {
            let held = held.get(name);
            held.is_some_and(|h| h.seen.public(now, &figures))
        };
        let (open, closed): (Vec<_>, Vec<_>) = names
            .into_iter()
            .partition(|name| asker == OPERATOR || public(name));
        if open.is_empty() || !asked.is_empty() && !closed.is_empty() {
            return Err(format!(
                "private, or not known to be public: {}. No rule says yet which role may read \
                 the text of a private repository, so only the operator gets it",
                closed.join(", ")
            ));
        }
        Ok([open, closed])
    }

    /// The time to which the copy of these is complete, and whether one is still filled.
    fn as_of(&self, repos: &[String], now: Time) -> (String, bool) {
        let mut as_of = utc_stamp(now);
        let held = self.held();
        for name in repos {
            let held = held.get(name);
            match held.and_then(|h| h.mark.as_ref()).filter(|m| m.complete) {
                None => return (NEVER.into(), true),
                // What came while the adaptor was down is found by its first full read.
                Some(mark) if !held.is_some_and(|h| h.fresh) => {
                    as_of = as_of.min(mark.since.clone());
                }
                Some(_) => (),
            }
        }
        drop(held);
        let due = self.due();
        let heard = due.iter().filter(|((name, _), _)| repos.contains(name));
        let first = heard.map(|(_, d)| utc_stamp(d.heard)).min();
        (first.map_or(as_of.clone(), |first| first.min(as_of)), false)
    }

    pub async fn answer(&self, clock: &dyn Clock, msg: &Message) -> Reply {
        match self.search(clock, msg).await {
            Ok(value) => Reply::value(value),
            Err(why) => Reply::refused(why),
        }
    }

    async fn search(&self, clock: &dyn Clock, msg: &Message) -> Result<Value, String> {
        if msg.env.v != 1 || !schema::accepts("req.forge.find.v1", &msg.body) {
            return Err("not a req.forge.find.v1".into());
        }
        let query = Query::deserialize(&msg.body).map_err(|e| e.to_string())?;
        let words = terms(&query.words);
        if words.is_empty() {
            return Err("there is no word to look for".into());
        }
        let fields = fields(&msg.body);
        let after = match query.after.as_deref().map(read_next) {
            None => None,
            Some(Some((of, rank))) if of == fields => Some(rank),
            Some(_) => return Err("`after` is not the `next` of this search".into()),
        };
        if self.files.is_empty() {
            return Err("there is no copy of the issues: see the health check `issues`".into());
        }
        let begun = clock.now();
        let [repos, withheld] = self.allowed(&msg.env.sender, &query.repos, begun)?;
        let (as_of, filling) = self.as_of(&repos, begun);
        let rows = {
            let held = self.held();
            let all = repos
                .iter()
                .filter_map(|name| Some((name, held.get(name)?)));
            all.flat_map(|(name, h)| {
                let items = h.items.iter();
                items.map(move |(n, e)| (name.clone(), *n, e.clone()))
            })
            .collect()
        };
        let search = Search {
            query,
            words,
            fields,
            after,
            rows,
            files: self.files.clone(),
            figures: self.figures.now().0,
        };
        // Deliveries are taken while it runs.
        let page = tokio::task::spawn_blocking(move || search.run()).await;
        let page = page.map_err(|_| "the search failed")?;
        let took = (clock.now() - begun).num_milliseconds();
        let mut slowest = self.slowest.lock().unwrap_or_else(PoisonError::into_inner);
        *slowest = (*slowest).max(Some(took));
        drop(slowest);
        for (repo, number) in page.lost {
            self.hear(&repo, number, clock.now());
        }
        let mut value = json!({ "issues": page.issues, "as_of": as_of });
        if let Some(next) = page.next {
            value["next"] = json!(next);
        }
        if filling {
            value["filling"] = json!(true);
        }
        if !withheld.is_empty() {
            value["withheld"] = json!(withheld);
        }
        Ok(value)
    }

    pub fn check(&self) -> Check {
        const NAME: &str = "issues";
        let (figures, wrong) = self.figures.now();
        let slowest = self
            .slowest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if self.files.is_empty() {
            return Check::warn(
                NAME,
                "there is no place for the copy of the issues, so they are not searched",
                "set dir in [forge.find] of the host file and start the adaptor again",
            );
        }
        let held = self.held();
        let repos = self.files.keys().map(|name| {
            let Some(h) = held.get(name) else {
                return format!("{name}: not read yet");
            };
            let filled = match h.mark.as_ref().is_some_and(|m| m.complete) {
                true => "",
                false => ", still being filled",
            };
            let private = match h.seen.private {
                Some(false) => "",
                _ => ", for the operator only",
            };
            format!("{name}: {} copied{filled}{private}", h.items.len())
        });
        let said = format!("{}; {figures}", repos.collect::<Vec<_>>().join("; "));
        let walks = held.iter();
        let walks = walks.filter_map(|(name, h)| Some(format!("{name}: {}", h.trouble.as_ref()?)));
        let looks = held.iter();
        let looks = looks.filter_map(|(name, h)| {
            let why = h.seen.trouble.as_ref()?;
            Some(format!("{name}: not known to be public: {why}"))
        });
        let mut troubles: Vec<String> = walks.chain(looks).collect();
        drop(held);
        let due = self.due();
        let items = due.iter();
        let items = items.filter_map(|((name, n), d)| Some((name, n, d.trouble.as_ref()?)));
        troubles.extend(items.map(|(name, n, why)| format!("{name}#{n}: {why}")));
        drop(due);
        if let Some(why) = wrong {
            return Check::warn(
                NAME,
                format!("{said}, as last read: {why}"),
                "correct [forge.find] in the host file",
            );
        }
        if let Some(first) = troubles.first() {
            let more = troubles.len() - 1;
            return Check::warn(
                NAME,
                format!("{said}; not read: {first}; {more} more"),
                "repair the forge or the directory of the copy; it is tried again by itself",
            );
        }
        match slowest.filter(|ms| *ms >= figures.slow_ms.into()) {
            Some(ms) => Check::warn(
                NAME,
                format!("{said}; a search took {ms} ms"),
                "report a search that stays slow, or raise slow_ms in [forge.find]",
            ),
            None => Check::ok(NAME, said),
        }
    }
}
