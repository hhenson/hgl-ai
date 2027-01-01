//! `pull-request-read`: each open pull request as the forge shows it at its
//! published head. Only this says that it is not a draft. One worker makes every
//! read, after what the adaptor publishes of the pull request, and again after
//! a while: the forge announces no hosted check.
use super::{ForgejoForge, Ingress, figures::Source, ready, record, sync, threads};
use crate::{MAX_JSON, fact::ForgeFact, sha_at};
use axum::http::StatusCode;
use hgl_ai_kit::{Check, Time};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

mod bot;
pub(super) mod checks;

/// `[forge.read]` of the host file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Figures {
    /// A read that found no answer is made again after this.
    pub retry_s: u32,
    /// An open pull request is read again after this, also if nothing told
    /// of a change.
    pub every_s: u32,
}

impl Default for Figures {
    fn default() -> Self {
        Self {
            retry_s: 30,
            every_s: 300,
        }
    }
}

impl Figures {
    pub(super) fn valid(self) -> crate::Result<Self> {
        if self.retry_s == 0 || self.every_s == 0 {
            return Err(crate::invalid("a figure of [forge.read] is 0"));
        }
        Ok(self)
    }
}

impl std::fmt::Display for Figures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { retry_s, every_s } = self;
        write!(f, "retry_s {retry_s}, every_s {every_s}")
    }
}

/// A pull request: the repository's bare name and the number.
type Target = (String, u64);

#[derive(Default)]
struct Entry {
    /// None: it is read now, and nothing came since.
    due: Option<Time>,
    /// Something was published or asked. Those go first.
    told: bool,
    /// The explicit `read`s, the oldest first. Each publishes also what did not
    /// change, and has a read of its own.
    asked: Vec<String>,
    trouble: Option<&'static str>,
}

/// What is due, in memory. The scan at the start finds every open one again.
pub(super) struct Pulls {
    pub(in crate::adaptor) figures: Source<Figures>,
    entries: Mutex<BTreeMap<Target, Entry>>,
    wake: Notify,
    /// How often the worker had nothing to do.
    #[cfg(test)]
    pub waits: tokio::sync::watch::Sender<usize>,
}

enum Outcome {
    Read,
    Closed,
    /// It moved while it was read, so nothing of this read counts.
    Moved,
    Failed(&'static str),
}

impl Pulls {
    pub fn new(figures: Figures, file: Option<PathBuf>) -> Self {
        Self {
            figures: Source::new(figures, file, |cfg| cfg.read.valid()),
            entries: Mutex::default(),
            wake: Notify::new(),
            #[cfg(test)]
            waits: Default::default(),
        }
    }

    /// Something of this pull request is about to be published or can have
    /// changed. The caller holds its lock, so the read comes after it.
    pub fn due(&self, repo: &str, pr: u64, now: Time) {
        self.tell(repo, pr, now, None);
    }

    /// An explicit `read`, under the override's id.
    pub fn asked(&self, repo: &str, pr: u64, id: &str, now: Time) {
        self.tell(repo, pr, now, Some(id));
    }

    fn tell(&self, repo: &str, pr: u64, now: Time, asked: Option<&str>) {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.entry((repo.to_owned(), pr)).or_default();
        if !entry.told {
            entry.due = Some(now);
            entry.told = true;
        }
        if let Some(id) = asked
            && !entry.asked.iter().any(|a| a == id)
        {
            entry.asked.push(id.to_owned());
        }
        drop(entries);
        self.wake.notify_one();
    }

    // The next one with all that asked for it, or until when there is none.
    fn take(&self, now: Time) -> Result<(Target, Vec<String>), Option<Time>> {
        let mut entries = self.entries.lock().unwrap();
        let next = entries
            .iter_mut()
            .filter(|(_, e)| e.due.is_some_and(|at| at <= now))
            .min_by_key(|(_, e)| (!e.told, e.due));
        if let Some((target, entry)) = next {
            entry.due = None;
            entry.told = false;
            return Ok((target.clone(), std::mem::take(&mut entry.asked)));
        }
        Err(entries.values().filter_map(|e| e.due).min())
    }

    // A read answers the first of `asked`. The others wait for the next one.
    fn settle(&self, target: &Target, mut asked: Vec<String>, outcome: Outcome, now: Time) {
        let figures = self.figures.now().0;
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.entry(target.clone()).or_default();
        let (after, trouble) = match outcome {
            Outcome::Closed if entry.due.is_none() => {
                entries.remove(target);
                return;
            }
            Outcome::Closed | Outcome::Moved => (0, None),
            Outcome::Read => (figures.every_s, None),
            Outcome::Failed(why) => (figures.retry_s, Some(why)),
        };
        if matches!(outcome, Outcome::Read) && !asked.is_empty() {
            asked.remove(0);
            if !asked.is_empty() {
                entry.due = Some(now);
                entry.told = true;
            }
        }
        // They came before what was asked meanwhile.
        for id in std::mem::take(&mut entry.asked) {
            if !asked.contains(&id) {
                asked.push(id);
            }
        }
        entry.asked = asked;
        if let Some(why) = trouble
            && entry.trouble != trouble
        {
            tracing::warn!(repo=%target.0, pr=target.1, why, "no pull-request-read");
        }
        entry.trouble = trouble;
        // What came meanwhile is due already.
        let later = now + chrono::Duration::seconds(after.into());
        entry.due.get_or_insert(later);
    }

    /// Once the worker has read all that is due by now.
    #[cfg(test)]
    pub async fn idle(&self, now: Time) {
        let mut waits = self.waits.subscribe();
        let later = |e: &Entry| e.due.is_some_and(|at| at > now);
        let idle = waits.wait_for(|_| self.entries.lock().unwrap().values().all(later));
        idle.await.unwrap();
    }

    pub(super) fn retry_cap(&self) -> i64 {
        self.figures.now().0.retry_s.into()
    }
    pub fn check(&self) -> Check {
        let (figures, wrong) = self.figures.now();
        let entries = self.entries.lock().unwrap();
        let mut troubles = entries
            .iter()
            .filter_map(|((repo, pr), e)| Some(format!("{repo}#{pr}: {}", e.trouble?)));
        let first = troubles.next();
        let more = troubles.count();
        match (wrong, first) {
            (None, None) => Check::ok("read", figures.to_string()),
            (Some(why), _) => Check::warn(
                "read",
                format!("{figures}, as last read: {why}"),
                "correct [forge.read] in the host file",
            ),
            (None, Some(first)) => Check::warn(
                "read",
                format!("{figures}; no current read of {first}; {more} more"),
                "repair the forge, or run `hgl-ai forge override read REPO N --reason TEXT`",
            ),
        }
    }
}

pub(super) async fn work(ingress: Arc<Ingress>) {
    let clock = ingress.hub.clock();
    let pulls = &ingress.pulls;
    loop {
        match pulls.take(clock.now()) {
            Ok((target, asked)) => {
                let outcome = read(&ingress, &target, asked.first().map(String::as_str)).await;
                pulls.settle(&target, asked, outcome, clock.now());
            }
            Err(until) => {
                #[cfg(test)]
                pulls.waits.send_modify(|n| *n += 1);
                let sleep = async {
                    match until {
                        Some(at) => clock.until(at).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    () = pulls.wake.notified() => (),
                    () = sleep => (),
                }
            }
        }
    }
}

const PULL: &str = "the pull request could not be read";
const HUB: &str = "the hub could not be read or written";

/// What must be the same at the end of a read as at its start.
#[derive(PartialEq)]
struct Stand {
    head: String,
    draft: bool,
    rest: Value,
}

// None: it is closed. Never a guess: a part that is missing is no answer.
async fn stand(repo: &ForgejoForge, pr: u64) -> Result<Option<(Stand, Value)>, &'static str> {
    let pull = repo.pr_value(&repo.repo, pr, MAX_JSON).await;
    let pull = pull.map_err(|_| PULL)?;
    let full = pull["base"]["repo"]["full_name"].as_str();
    if pull["number"] != pr || !full.is_some_and(|f| f.eq_ignore_ascii_case(&repo.full(&repo.repo)))
    {
        return Err("the forge answered with another pull request");
    }
    match (pull["state"].as_str(), pull["merged"].as_bool()) {
        (Some("open"), Some(false)) => (),
        (Some("closed"), Some(_)) => return Ok(None),
        _ => return Err(PULL),
    }
    let draft = pull["draft"]
        .as_bool()
        .ok_or("the forge does not say whether it is a draft")?;
    let head = sha_at(&pull, "/head/sha").ok_or(PULL)?.to_owned();
    let base = &pull["base"];
    if sha_at(&pull, "/base/sha").is_none()
        || base["ref"].as_str().is_none_or(str::is_empty)
        || sync::date(&pull["updated_at"]).is_none()
    {
        return Err(PULL);
    }
    let rest = json!([base["ref"], base["sha"], pull["updated_at"]]);
    Ok(Some((Stand { head, draft, rest }, pull)))
}

async fn evidence(
    ingress: &Ingress,
    repo: &ForgejoForge,
    pr: u64,
    stand: &Stand,
) -> Result<ForgeFact, &'static str> {
    let name = &ingress.review_bot;
    let (unresolved, reviews) = threads::unresolved(repo, pr, name)
        .await
        .map_err(|_| "the reviews or their threads could not be read")?;
    let comments = async {
        let api = repo.repo_api(&repo.repo)?;
        let path = format!("{api}/issues/{pr}/comments");
        let comments = repo.list("issue comments", &path).await?;
        bot::state(name, &repo.owner, &stand.head, &comments, &reviews)
    };
    let bot = comments
        .await
        .map_err(|_| "the comments could not be read")?;
    let (checks, counts) = checks::read(repo, &stand.head)
        .await
        .map_err(|_| "the hosted checks could not be read")?;
    Ok(ForgeFact::PullRequestRead {
        draft: stand.draft,
        bot,
        unresolved,
        checks,
        counts,
    })
}

async fn read(ingress: &Ingress, target: &Target, asked: Option<&str>) -> Outcome {
    let (name, pr) = (&target.0, target.1);
    let Some(repo) = ingress.repos.values().find(|r| &r.repo == name) else {
        return Outcome::Closed;
    };
    // Deliveries need not wait for the evidence. Under the lock it only counts
    // if the pull request still stands as it did before.
    let (first, _) = match stand(repo, pr).await {
        Ok(Some(found)) => found,
        Ok(None) => return Outcome::Closed,
        Err(why) => return Outcome::Failed(why),
    };
    ingress.anchors.put(target.clone());
    let fact = match evidence(ingress, repo, pr, &first).await {
        Ok(fact) => fact,
        Err(why) => return Outcome::Failed(why),
    };
    let key = record::key(name, pr);
    let _guard = ingress.lock(&key).await;
    let pull = match stand(repo, pr).await {
        Ok(Some((last, pull))) if last == first => pull,
        Ok(Some(_)) => return Outcome::Moved,
        Ok(None) => return Outcome::Closed,
        Err(why) => return Outcome::Failed(why),
    };
    match publish(ingress, repo, pr, &first.head, fact, &pull, asked).await {
        Ok(true) => Outcome::Read,
        Ok(false) => Outcome::Failed("its head is not published yet"),
        Err(StatusCode::LOCKED) => Outcome::Failed("an unskip has yet to finish"),
        Err(_) => Outcome::Failed(HUB),
    }
}

// Under the lock. An event of another kind says first that the head is there.
async fn publish(
    ingress: &Ingress,
    repo: &ForgejoForge,
    pr: u64,
    head: &str,
    fact: ForgeFact,
    pull: &Value,
    asked: Option<&str>,
) -> Result<bool, StatusCode> {
    let hub = ingress.hub.as_ref();
    let docs = &ingress.docs;
    let key = record::key(&repo.repo, pr);
    record::resume(hub, docs, &key).await?;
    let published = record::published(hub, repo, pr).await?;
    if published.and_then(|p| p.head).as_deref() != Some(head) {
        return Ok(false);
    }
    // ':' is in no request's id, so this is not the receipt of the snapshot.
    let request = asked.map(|id| format!("pull:{id}"));
    if let Some(request) = &request
        && record::completed(hub, docs, &key, request).await?
    {
        return Ok(true);
    }
    let fail = StatusCode::BAD_GATEWAY;
    let mut event = fact
        .into_event(&repo.repo, Some(pr), Some(head))
        .map_err(|_| fail)?;
    if let Some(issue) = docs.risk.task(&repo.repo, pr)
        && ready::is_bound(hub, repo, pr, issue)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        event.task = Some(issue);
    }
    let payload = json!({"pull_request":pull});
    record::publish(hub, docs, repo, vec![event], &payload, request.as_deref()).await?;
    Ok(true)
}
