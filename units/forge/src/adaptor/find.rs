//! `req.forge.find`: a search in the text of the issues and pull requests, their titles,
//! texts and comments, in a copy that the adaptor keeps on its disk ([`files`], [`fill`]).
//! The words are compared in memory, all of them in a plain scan; the sentence of a hit is
//! read from the disk.
//!
//! In version 2 also a list by repository, state and labels, and one issue whole
//! ([`whole`]).
//!
//! **`next`** names the last row given. In a search an issue that changes after that goes to
//! the front, so the pages after it do not have it. A list is in the order of the numbers,
//! so it passes over none.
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
mod whole;
mod yielding;
pub use figures::Figures;
use files::{Entry, Files, Item, Mark};
pub(super) use yielding::{Counted, Others, Yielding};

pub(super) const REQUEST: &str = "req.forge.find";
/// The one who may read every repository. A bridge asks for a role, and no rule says yet
/// which role may read a private one.
const OPERATOR: &str = "operator";
/// The copy is complete to no time while it is filled the first time.
const NEVER: &str = "19700101T000000Z";

/// The repository's bare name and the number.
type Target = (String, u64);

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
        let looks = i64::from(figures.visibility_looks);
        let secs = looks.saturating_mul(i64::from(figures.visibility_s));
        let holds = chrono::Duration::try_seconds(secs).unwrap_or(chrono::Duration::MAX);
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
    /// How often a label got another name: what was read before one can have the old name.
    renames: u64,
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
    /// None: a list.
    words: Option<String>,
    repos: Vec<String>,
    state: Option<String>,
    labels: Vec<String>,
    without_labels: Vec<String>,
    from: Option<String>,
    to: Option<String>,
    limit: Option<u64>,
    after: Option<String>,
    issue: Option<Asked>,
}

/// The one issue that is asked for.
#[derive(Deserialize)]
struct Asked {
    repo: String,
    number: u64,
}

/// The order of the rows.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    /// In a search the newest first: the time, the number and the repository.
    Newest(Reverse<String>, Reverse<u64>, String),
    /// In a list by the place of the repository in the request, and the number.
    Listed(usize, u64),
}

/// A row of the copy: the place of its repository among those asked for, that one's name,
/// and the number.
type Row = (usize, String, u64, Arc<Entry>);

/// A search or a list as it goes to a thread of its own.
struct Search {
    query: Query,
    /// The rows have what version 1 does not.
    labelled: bool,
    /// None: a list.
    words: Option<Vec<String>>,
    /// What is searched for, whichever page of it is asked.
    fields: String,
    after: Option<Rank>,
    rows: Vec<Row>,
    files: BTreeMap<String, Files>,
    figures: Figures,
    as_of: String,
    filling: bool,
    withheld: Vec<String>,
}

struct Page {
    value: Result<Value, String>,
    /// Their files are gone.
    lost: Vec<Target>,
}

/// `<fields>-<time>-<number>-<repository>` of the last row given, in a list
/// `<fields>-<place>-<number>`.
fn written(fields: &str, rank: &Rank) -> String {
    match rank {
        Rank::Newest(Reverse(at), Reverse(number), repo) => {
            format!("{fields}-{at}-{number}-{repo}")
        }
        Rank::Listed(place, number) => format!("{fields}-{place}-{number}"),
    }
}

fn read_next(next: &str, list: bool) -> Option<(&str, Rank)> {
    let mut parts = next.splitn(4, '-');
    let (fields, first) = (parts.next()?, parts.next()?);
    let number = parts.next()?.parse().ok()?;
    let rank = match list {
        true => Rank::Listed(first.parse().ok()?, number),
        false => Rank::Newest(Reverse(first.into()), Reverse(number), parts.next()?.into()),
    };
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
    let own = places(&item.text.body, words, side).into_iter();
    let own = own.map(|found| (None, found));
    let said = item.comments.iter().flat_map(|c| {
        let found = places(&c.text.body, words, side).into_iter();
        found.map(move |found| (Some(c.id), found))
    });
    let mut all: Vec<_> = own.chain(said).enumerate().collect();
    all.sort_by_key(|(n, (_, found))| (Reverse(found.terms), *n));
    all.truncate(figures.hits as usize);
    all.sort_by_key(|(n, _)| *n);
    let shown = all.into_iter().map(|(_, (comment, found))| {
        let (mut hit, mut after) = (found.hit, found.after);
        if let Some((end, _)) = hit.char_indices().nth(figures.hit_chars as usize) {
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

fn json_char_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if c < ' ' => 6,
        c => c.len_utf8(),
    }
}

fn trim_left(s: &str, room: usize) -> String {
    const ELLIPSIS: &str = "\u{2026}";
    let el = ELLIPSIS.len();
    if room <= el {
        return String::new();
    }
    let mut used = el;
    let mut start = s.len();
    for (at, c) in s.char_indices().rev() {
        let len = json_char_len(c);
        if used + len > room {
            break;
        }
        used += len;
        start = at;
    }
    if start == s.len() {
        String::new()
    } else {
        format!("{ELLIPSIS}{}", &s[start..])
    }
}

fn trim_right(s: &str, room: usize) -> String {
    const ELLIPSIS: &str = "\u{2026}";
    let el = ELLIPSIS.len();
    if room <= el {
        return String::new();
    }
    let mut used = el;
    let mut end = 0;
    for (at, c) in s.char_indices() {
        let len = json_char_len(c);
        if used + len > room {
            break;
        }
        used += len;
        end = at + c.len_utf8();
    }
    if end == 0 {
        String::new()
    } else {
        format!("{}{ELLIPSIS}", &s[..end])
    }
}

/// Fit non-empty match `hits` (encoded as `,"hits":[...]`) within `budget` bytes by dropping
/// secondary hits, then trimming context, then truncating the hit text. Never returns an empty
/// hit list for a body match.
fn fit_hits(hits: &mut Vec<Value>, budget: usize) -> bool {
    const FIELD: usize = r#","hits":"#.len();
    let fits = |hits: &[Value]| FIELD + json!(hits).to_string().len() <= budget;
    if hits.is_empty() {
        return true;
    }
    while hits.len() > 1 && !fits(hits) {
        hits.pop();
    }
    if fits(hits) {
        return true;
    }
    let Some(obj) = hits[0].as_object_mut() else {
        return false;
    };
    let before = obj
        .remove("before")
        .and_then(|v| v.as_str().map(str::to_owned));
    let after = obj
        .remove("after")
        .and_then(|v| v.as_str().map(str::to_owned));
    let core_len = FIELD + json!(hits).to_string().len();
    if core_len <= budget {
        let mut rem = budget - core_len;
        let count = usize::from(before.is_some()) + usize::from(after.is_some());
        let share = if count == 2 { rem / 2 } else { rem };
        if let Some(before) = before {
            let full = r#","before":"#.len() + json!(&before).to_string().len();
            let chosen = if full <= share {
                Some((before, full))
            } else {
                let overhead = r#","before":"#.len() + 2;
                let trimmed = trim_left(&before, share.saturating_sub(overhead));
                if trimmed.is_empty() {
                    None
                } else {
                    let cost = r#","before":"#.len() + json!(&trimmed).to_string().len();
                    (cost <= rem).then_some((trimmed, cost))
                }
            };
            if let Some((text, cost)) = chosen {
                hits[0]["before"] = json!(text);
                rem -= cost;
            }
        }
        if let Some(after) = after {
            let full = r#","after":"#.len() + json!(&after).to_string().len();
            let chosen = if full <= rem {
                Some(after)
            } else {
                let overhead = r#","after":"#.len() + 2;
                let trimmed = trim_right(&after, rem.saturating_sub(overhead));
                if trimmed.is_empty() {
                    None
                } else {
                    let cost = r#","after":"#.len() + json!(&trimmed).to_string().len();
                    (cost <= rem).then_some(trimmed)
                }
            };
            if let Some(text) = chosen {
                hits[0]["after"] = json!(text);
            }
        }
        return fits(hits);
    }
    let Some(text) = hits[0]["hit"].as_str().map(str::to_owned) else {
        return false;
    };
    hits[0]["hit"] = json!("");
    let empty_len = FIELD + json!(hits).to_string().len();
    if empty_len >= budget {
        return false;
    }
    let room = budget - empty_len;
    let ellipsis_field = r#","after":"#.len() + 2 + "\u{2026}".len();
    if room > ellipsis_field {
        let cut = whole::fitting(&text, room - ellipsis_field);
        if cut > 0 {
            hits[0]["hit"] = json!(&text[..cut]);
            hits[0]["after"] = json!("\u{2026}");
            return fits(hits);
        }
    }
    let cut = whole::fitting(&text, room);
    if cut == 0 {
        return false;
    }
    hits[0]["hit"] = json!(&text[..cut]);
    fits(hits)
}

impl Search {
    fn run(self) -> Page {
        const TOO_SMALL: &str =
            "the answer does not fit in [forge.find] answer_bytes: raise answer_bytes";
        let Self {
            query,
            labelled,
            words,
            fields,
            after,
            rows,
            files,
            figures,
            as_of,
            filling,
            withheld,
        } = self;
        let has = |e: &Entry, label: &String| e.labels.contains(label);
        let wanted = |e: &Entry| {
            query.state.as_ref().is_none_or(|state| *state == e.state)
                && query.from.as_ref().is_none_or(|from| e.updated_at >= *from)
                && query.to.as_ref().is_none_or(|to| e.updated_at < *to)
                && query.labels.iter().all(|label| has(e, label))
                && !query.without_labels.iter().any(|label| has(e, label))
                && match &words {
                    Some(words) => words.iter().all(|w| e.folded.contains(w.as_str())),
                    None => !e.pull,
                }
        };
        let rows = rows.into_iter().filter(|(_, _, _, e)| wanted(e));
        let rows = rows.map(|(place, repo, n, e)| {
            let rank = match words {
                Some(_) => Rank::Newest(Reverse(e.updated_at.clone()), Reverse(n), repo.clone()),
                None => Rank::Listed(place, n),
            };
            (rank, repo, n, e)
        });
        let mut rows: Vec<_> = rows
            .filter(|(rank, ..)| after.as_ref().is_none_or(|after| rank > after))
            .collect();
        rows.sort_by(|(a, ..), (b, ..)| a.cmp(b));
        let most = figures.rows as usize;
        let limit = query.limit.and_then(|n| usize::try_from(n).ok());
        let limit = limit.map_or(most, |n| n.min(most));
        let mut value = json!({ "issues": [], "as_of": as_of });
        if filling {
            value["filling"] = json!(true);
        }
        if !withheld.is_empty() {
            value["withheld"] = json!(withheld);
        }
        let base_len = value.to_string().len();
        if base_len > figures.answer_bytes {
            return Page {
                value: Err(TOO_SMALL.into()),
                lost: Vec::new(),
            };
        }
        let (mut issues, mut lost, mut used) = (Vec::new(), Vec::new(), 0);
        let mut last = None;
        let mut failed = false;
        for (i, (rank, repo, number, entry)) in rows.iter().take(limit).enumerate() {
            let sep = usize::from(!issues.is_empty());
            let next_overhead = if i + 1 < rows.len() {
                r#","next":"#.len() + json!(written(&fields, rank)).to_string().len()
            } else {
                0
            };
            let overhead = base_len + used + sep + next_overhead;
            if overhead >= figures.answer_bytes {
                if issues.is_empty() {
                    failed = true;
                }
                break;
            }
            let row_budget = figures.answer_bytes - overhead;
            let mut row = json!({ "repo": repo, "issue": number, "title": entry.title,
                "state": entry.state, "updated_at": entry.updated_at });
            if labelled {
                row["labels"] = json!(entry.labels);
                row["created_at"] = json!(entry.created_at);
            }
            let bare_len = row.to_string().len();
            if bare_len > row_budget {
                if issues.is_empty() {
                    failed = true;
                }
                break;
            }
            if let Some(words) = &words {
                match files.get(repo).and_then(|f| f.item(*number)) {
                    Some(item) => {
                        let mut found = hits(&item, words, &figures);
                        if !found.is_empty() {
                            if !fit_hits(&mut found, row_budget - bare_len) {
                                if issues.is_empty() {
                                    failed = true;
                                }
                                break;
                            }
                            row["hits"] = json!(found);
                        }
                    }
                    None => lost.push((repo.clone(), *number)),
                }
            }
            let row_len = row.to_string().len();
            if row_len > row_budget {
                if issues.is_empty() {
                    failed = true;
                }
                break;
            }
            used += sep + row_len;
            issues.push(row);
            last = Some(rank);
        }
        if failed {
            return Page {
                value: Err(TOO_SMALL.into()),
                lost,
            };
        }
        let more = issues.len() < rows.len();
        value["issues"] = json!(issues);
        if let Some(next) = last.filter(|_| more).map(|rank| written(&fields, rank)) {
            value["next"] = json!(next);
        }
        let value = if value.to_string().len() > figures.answer_bytes {
            Err(TOO_SMALL.into())
        } else {
            Ok(value)
        };
        Page { value, lost }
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

    /// The items that wait to be read again. They wait no more.
    #[cfg(test)]
    pub fn take_heard(&self) -> Vec<Target> {
        std::mem::take(&mut *self.due()).into_keys().collect()
    }

    fn held(&self) -> MutexGuard<'_, BTreeMap<String, Held>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn due(&self) -> MutexGuard<'_, BTreeMap<Target, fill::Due>> {
        self.due.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The repositories to search for this asker, and those that are left out since they
    /// are private or not known to be public. Those that are asked for keep their order.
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
        let mut names: Vec<String> = Vec::new();
        for name in asked {
            let name = served(name)?;
            if !names.contains(&name) {
                names.push(name);
            }
        }
        if asked.is_empty() {
            names.extend(self.repos.iter().map(|r| r.repo.clone()));
            names.sort();
        }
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
        let v = msg.env.v;
        if !matches!(v, 1 | 2) {
            return Err(format!("{REQUEST} is read here in version 1 and 2 only"));
        }
        if !schema::accepts(&format!("{REQUEST}.v{v}"), &msg.body) {
            return Err(format!("not a {REQUEST}.v{v}"));
        }
        let mut body = msg.body.clone();
        if let Some(body) = body.as_object_mut().filter(|_| v == 1) {
            // Version 1 does not have these, and passes over what it does not have.
            for field in ["labels", "without_labels", "issue"] {
                body.remove(field);
            }
        }
        let mut query = Query::deserialize(&body).map_err(|e| e.to_string())?;
        let (asker, fields) = (&msg.env.sender, fields(&msg.body));
        let begun = clock.now();
        let value = match query.issue.take() {
            Some(asked) => {
                self.whole(clock, asker, &asked, fields, query.after)
                    .await?
            }
            None => self.rows(clock, asker, query, v > 1, fields).await?,
        };
        let took = (clock.now() - begun).num_milliseconds();
        let mut slowest = self.slowest.lock().unwrap_or_else(PoisonError::into_inner);
        *slowest = (*slowest).max(Some(took));
        Ok(value)
    }

    fn copied(&self) -> Result<(), String> {
        match self.files.is_empty() {
            true => Err("there is no copy of the issues: see the health check `issues`".into()),
            false => Ok(()),
        }
    }

    /// A search, or a list where the query has no words.
    async fn rows(
        &self,
        clock: &dyn Clock,
        asker: &str,
        query: Query,
        labelled: bool,
        fields: String,
    ) -> Result<Value, String> {
        let words = query.words.as_deref().map(terms);
        if words.as_ref().is_some_and(Vec::is_empty) {
            return Err("there is no word to look for".into());
        }
        let list = words.is_none();
        let after = match query.after.as_deref().map(|next| read_next(next, list)) {
            None => None,
            Some(Some((of, rank))) if of == fields => Some(rank),
            Some(_) => return Err("`after` is not the `next` of this search".into()),
        };
        self.copied()?;
        let begun = clock.now();
        let [repos, withheld] = self.allowed(asker, &query.repos, begun)?;
        let (as_of, filling) = self.as_of(&repos, begun);
        let rows = {
            let held = self.held();
            let all = repos.iter().enumerate();
            let all = all.filter_map(|(place, name)| Some((place, name, held.get(name)?)));
            all.flat_map(|(place, name, h)| {
                let items = h.items.iter();
                items.map(move |(n, e)| (place, name.clone(), *n, e.clone()))
            })
            .collect()
        };
        let search = Search {
            query,
            labelled,
            words,
            fields,
            after,
            rows,
            files: self.files.clone(),
            figures: self.figures.now().0,
            as_of,
            filling,
            withheld,
        };
        // Deliveries are taken while it runs.
        let page = tokio::task::spawn_blocking(move || search.run()).await;
        let page = page.map_err(|_| "the search failed")?;
        for (repo, number) in page.lost {
            self.hear(&repo, number, clock.now());
        }
        page.value
    }

    /// One issue, or pull request, with its whole text.
    async fn whole(
        &self,
        clock: &dyn Clock,
        asker: &str,
        asked: &Asked,
        fields: String,
        after: Option<String>,
    ) -> Result<Value, String> {
        self.copied()?;
        let now = clock.now();
        let [repos, _] = self.allowed(asker, std::slice::from_ref(&asked.repo), now)?;
        let (as_of, filling) = self.as_of(&repos, now);
        let (repo, number) = (repos.concat(), asked.number);
        let there = {
            let held = self.held();
            let held = held.get(&repo);
            held.is_some_and(|h| h.items.contains_key(&number))
        };
        if !there {
            let filling = match filling {
                true => ", which is still being filled: ask again later",
                false => "",
            };
            return Err(format!(
                "{repo}#{number} is not in the copy of the issues{filling}"
            ));
        }
        let answer_bytes = self.figures.now().0.answer_bytes;
        let files = self.files.get(&repo).cloned();
        let name = repo.clone();
        let read = tokio::task::spawn_blocking(move || {
            let item = files?.item(number)?;
            Some(whole::part(
                &name,
                &item,
                &fields,
                after.as_deref(),
                as_of,
                filling,
                answer_bytes,
            ))
        });
        let Some(part) = read.await.map_err(|_| "the issue could not be read")? else {
            self.hear(&repo, number, clock.now());
            return Err(format!(
                "the copy of {repo}#{number} is gone and is read again: ask again later"
            ));
        };
        part
    }

    pub fn check(&self, now: Time) -> Check {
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
            let private = match h.seen.public(now, &figures) {
                true => "",
                false => ", for the operator only",
            };
            format!("{name}: {} copied{filled}{private}", h.items.len())
        });
        let said = format!("{}; {figures}", repos.collect::<Vec<_>>().join("; "));
        let walks = held.iter();
        let walks = walks.filter_map(|(name, h)| Some(format!("{name}: {}", h.trouble.as_ref()?)));
        let looks = held.iter();
        let looks = looks.filter_map(|(name, h)| {
            // It was public, and the forge was not asked again in time.
            let old = h.seen.private == Some(false) && !h.seen.public(now, &figures);
            let old = old.then_some("the last answer of the forge is too old");
            let why = h.seen.trouble.as_deref().or(old)?;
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
