//! Closes what the lander has landed (#3695): one comment on the pull request with
//! the landed commit, then the pull request, and the task's issue if the pull
//! request says that it closes it. The landing is saved first, so a forge that is
//! away holds back no other event, and one worker writes. Once it is settled
//! nothing is closed again, so what a person opens later stays open.
use super::{
    ForgejoForge, Ingress,
    due::{Due, Job, Trouble},
    figures::Source,
    ready, risk, sync,
};
use crate::{
    MAX_JSON,
    fact::{digest, exact_commit},
    http::{Method, Request},
    sha_at,
};
use hgl_ai_kit::{Check, EventStep, Handled, Hub, HubError, Message, Place, Time, hub::EVENTS};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub(super) const SUBJECT: &str = "evt.lander.landed";
const PREFIX: &str = "doc.forge.landed.";
/// How far the landings in EVT are saved: a start reads on from there.
const THROUGH: &str = "doc.forge.landings";

/// `[forge.landed]` of the host file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Figures {
    /// What could not be closed is tried again after this.
    pub retry_s: u32,
}

impl Default for Figures {
    fn default() -> Self {
        Self { retry_s: 30 }
    }
}

impl Figures {
    pub(super) fn valid(self) -> crate::Result<Self> {
        if self.retry_s == 0 {
            return Err(crate::invalid("a figure of [forge.landed] is 0"));
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Landed {
    repo: String,
    /// None: neither the lander nor a binding names the task.
    issue: Option<u64>,
    pr: u64,
    head: String,
    merge: String,
    settled: bool,
    /// The task's issue was not known to be closed when this was settled.
    #[serde(default)]
    left_open: bool,
    /// When the lander said so. None: the document is from before #3716.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at: Option<Time>,
}

impl Landed {
    fn key(&self) -> String {
        format!("{PREFIX}{}", digest(&(&self.repo, self.pr, &self.merge)))
    }

    fn name(&self) -> String {
        format!("{}#{}", self.repo, self.pr)
    }

    /// In the comment, so that a repeat finds it.
    fn marker(&self) -> String {
        format!("<!-- forge-landed-{} -->", self.merge)
    }
}

fn landed(msg: &Message) -> Result<Landed, Handled> {
    let refuse = || Handled::Refused("invalid landing".into());
    if msg.env.kind != SUBJECT
        || msg.env.v != 1
        || msg.env.sender != "lander"
        || !crate::schema::accepts("evt.lander.landed.v1", &msg.body)
    {
        return Err(refuse());
    }
    let about = msg.env.about.as_ref().ok_or_else(refuse)?;
    let head = about.head.as_ref().filter(|s| exact_commit(s));
    let merge = msg.body["merge"]["merge_commit"].as_str();
    Ok(Landed {
        repo: about.repo.clone().ok_or_else(refuse)?,
        issue: about.issue.filter(|n| *n > 0),
        pr: about.pr.filter(|n| *n > 0).ok_or_else(refuse)?,
        head: head.ok_or_else(refuse)?.clone(),
        merge: merge.ok_or_else(refuse)?.to_owned(),
        settled: false,
        left_open: false,
        at: Some(msg.env.time),
    })
}

/// What is not settled. A start finds it in the documents again.
pub(super) struct Landings {
    figures: Source<Figures>,
    due: Due,
    open: Mutex<BTreeMap<String, Landed>>,
    /// The last settled landing of each issue, by repository and number.
    last: Mutex<BTreeMap<(String, u64), Time>>,
    gone: Mutex<Option<Gone>>,
}

/// Places that the start could not read, since EVT no longer holds them.
#[derive(Clone, Copy)]
struct Gone {
    first: u64,
    last: u64,
    events: u64,
}

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            first,
            last,
            events,
        } = self;
        write!(
            f,
            "{events} events from EVT/{first} to EVT/{last} were gone before the start read \
             them: a landing among them may not be closed"
        )
    }
}

impl Landings {
    pub fn new(figures: Figures, file: Option<PathBuf>) -> Self {
        Self {
            figures: Source::new(figures, file, |cfg| cfg.landed.valid()),
            due: Due::new("a landed pull request is not closed"),
            open: Mutex::default(),
            last: Mutex::default(),
            gone: Mutex::default(),
        }
    }

    fn lost(&self, first: u64, last: u64) {
        let mut gone = self.gone.lock().unwrap();
        let events = last - first + 1;
        *gone = Some(match *gone {
            None => Gone {
                first,
                last,
                events,
            },
            Some(old) => Gone {
                first: old.first,
                last,
                events: old.events + events,
            },
        });
    }

    fn add(&self, landed: Landed, now: hgl_ai_kit::Time) {
        let key = landed.key();
        self.open.lock().unwrap().insert(key.clone(), landed);
        self.due.add(key, now);
    }

    /// `written`: when its document was, which stands in for a time that it lacks.
    fn settled(&self, landed: &Landed, written: Time) {
        let Some(issue) = landed.issue else { return };
        let at = landed.at.unwrap_or(written);
        let mut last = self.last.lock().unwrap();
        let entry = last.entry((landed.repo.clone(), issue)).or_insert(at);
        *entry = at.max(*entry);
    }

    fn last(&self, repo: &str, issue: u64) -> Option<Time> {
        let last = self.last.lock().unwrap();
        last.get(&(repo.to_owned(), issue)).copied()
    }

    /// Whether this issue or pull request has landed and may still have to be closed.
    pub fn holds(&self, repo: &str, number: u64) -> bool {
        let open = self.open.lock().unwrap();
        let names = |l: &Landed| l.repo == repo && (l.pr == number || l.issue == Some(number));
        open.values().any(names)
    }

    pub fn check(&self) -> Check {
        let (Figures { retry_s }, wrong) = self.figures.now();
        let figures = format!("retry_s {retry_s}");
        let gone = *self.gone.lock().unwrap();
        let told = gone.map(|gone| format!("; {gone}")).unwrap_or_default();
        match (self.due.trouble(), wrong) {
            (None, None) if gone.is_none() => Check::ok("landed", figures),
            (None, None) => Check::warn(
                "landed",
                format!("{figures}{told}"),
                "close by hand what landed then and is still open; the next start clears this",
            ),
            (Some(((pr, why), more)), _) => Check::warn(
                "landed",
                format!("{figures}; {pr} has landed and is not settled: {why}; {more} more{told}"),
                "let the forge token comment on and close issues and pull requests, or close them by hand",
            ),
            (None, Some(why)) => Check::warn(
                "landed",
                format!("{figures}, as last read: {why}{told}"),
                "correct [forge.landed] in the host file",
            ),
        }
    }
}

pub(super) async fn handle(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Handled {
    match landed(msg) {
        Ok(landed) => match save(ingress, hub, landed).await {
            Ok(()) => {
                passed(hub, &msg.place).await;
                Handled::Done
            }
            Err(_) => Handled::Stuck("could not save the landing".into()),
        },
        Err(refused) => refused,
    }
}

fn ours<'a>(ingress: &'a Ingress, landed: &Landed) -> Option<(&'a ForgejoForge, u64)> {
    // Without a row here the repository is another's to write, as for a Ready.
    let row = ingress.rows.of(&landed.repo)?;
    let repo = ingress.repos.values().find(|r| r.repo == landed.repo)?;
    Some((repo, row.writer_id))
}

// A landing that comes again changes nothing.
async fn save(ingress: &Ingress, hub: &dyn Hub, mut landed: Landed) -> crate::Result<()> {
    let unsaved = |_| crate::invalid("the hub could not be read or written");
    let Some((repo, _)) = ours(ingress, &landed) else {
        return Ok(());
    };
    let key = landed.key();
    if let Some(doc) = hub.doc_get(&key).await.map_err(unsaved)? {
        if doc.value["settled"] == true {
            return Ok(());
        }
        landed.issue = landed.issue.or(doc.value["issue"].as_u64());
    } else {
        if landed.issue.is_none() {
            let full = repo.full(&repo.repo);
            let bound = ready::bindings(hub).await?;
            let own = bound.iter().find(|b| b.0 == full && b.1 == landed.pr);
            landed.issue = own.map(|b| b.2);
        }
        let saved = hub.doc_create(&key, json!(landed)).await;
        saved.map_err(unsaved)?;
    }
    ingress.landings.add(landed, hub.clock().now());
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Through {
    /// When the stream was made: another one counts anew.
    stream: String,
    seq: u64,
}

/// The consumer gives the landings in order, so all up to this one are saved. If this
/// is not written, the next start only reads more.
async fn passed(hub: &dyn Hub, place: &Place) {
    let Ok(Some(doc)) = hub.doc_get(THROUGH).await else {
        return;
    };
    // In a stream that was made again since the start, the old name makes the next
    // start read all of it.
    let Ok(mut through) = serde_json::from_value::<Through>(doc.value) else {
        return;
    };
    // One that is given again, as by an unskip, is an older one.
    if place.stream == EVENTS && place.seq > through.seq {
        through.seq = place.seq;
        let _ = hub.doc_update(THROUGH, json!(through), doc.revision).await;
    }
}

/// Before the first event: what a stop left, and each landing in EVT since the last
/// one that was saved. The consumer alone does not give one that it passed before this kind was
/// among its filters (#3469), and gives the others only after the scan.
pub(super) async fn load(ingress: &Ingress) -> crate::Result<()> {
    let hub = ingress.hub.as_ref();
    let unread = |_| crate::invalid("could not read the landings");
    for key in hub.doc_keys(PREFIX).await.map_err(unread)? {
        let doc = hub.doc_get(&key).await.map_err(unread)?;
        let Some(doc) = doc else { continue };
        if doc.value["settled"] == true {
            if let Ok(landed) = serde_json::from_value::<Landed>(doc.value) {
                ingress.landings.settled(&landed, doc.created);
            }
            continue;
        }
        match serde_json::from_value::<Landed>(doc.value) {
            Ok(landed) => ingress.landings.add(landed, hub.clock().now()),
            // Its attempt says so in the health check.
            Err(_) => ingress.landings.due.add(key, hub.clock().now()),
        }
    }
    let state = hub.stream_state(SUBJECT).await.map_err(unread)?;
    let stream = state.created.to_rfc3339();
    let saved = hub.doc_get(THROUGH).await.map_err(unread)?;
    let revision = saved.as_ref().map(|doc| doc.revision);
    let from = saved
        .and_then(|doc| serde_json::from_value::<Through>(doc.value).ok())
        .filter(|through| through.stream == stream)
        .map_or(0, |through| through.seq);
    let kinds = [SUBJECT.to_owned()];
    let tail = Place::new(EVENTS, state.last);
    let mut at = Place::new(EVENTS, from);
    loop {
        let step = hub.event_next(&kinds, &at, &tail).await.map_err(unread)?;
        let Some(place) = step.place() else { break };
        at = place.clone();
        if let EventStep::Gap { first, last } = &step {
            ingress.landings.lost(first.seq, last.seq);
        }
        // One that is not valid is refused when it is delivered.
        if let EventStep::Event(msg) = step
            && let Ok(landed) = landed(&msg)
        {
            save(ingress, hub, landed).await?;
        }
    }
    if let Some(gone) = *ingress.landings.gone.lock().unwrap() {
        tracing::warn!("{gone}");
    }
    let through = json!(Through {
        stream,
        seq: at.seq
    });
    match revision {
        Some(revision) => hub.doc_update(THROUGH, through, revision).await,
        None => hub.doc_create(THROUGH, through).await,
    }
    .map_err(unread)?;
    Ok(())
}

struct Close<'a>(&'a Ingress);

#[async_trait::async_trait]
impl Job for Close<'_> {
    fn retry_s(&self) -> u32 {
        self.0.landings.figures.now().0.retry_s
    }

    async fn attempt(&self, key: &str) -> Result<(), Trouble> {
        attempt(self.0, key).await
    }
}

/// Before the scan of the open issues: one that has landed is not to be reported
/// as open, which would give it to a worker again.
pub(super) async fn once(ingress: &Ingress) {
    let clock = ingress.hub.clock();
    ingress.landings.due.once(&*clock, &Close(ingress)).await;
}

pub(super) async fn work(ingress: Arc<Ingress>) {
    let clock = ingress.hub.clock();
    ingress.landings.due.work(&*clock, &Close(&ingress)).await;
}

async fn attempt(ingress: &Ingress, key: &str) -> Result<(), Trouble> {
    const HUB: &str = "the hub could not be read or written";
    let hub = ingress.hub.as_ref();
    let failed = |_| (key.to_owned(), HUB.to_owned());
    let Some(doc) = hub.doc_get(key).await.map_err(failed)? else {
        // Somebody deleted it. The scan can have left both out, so read them now.
        let gone = ingress.landings.open.lock().unwrap().remove(key);
        if let Some(landed) = gone {
            tracing::warn!(pr=%landed.name(), "the document of a landing is gone: it is not closed");
            if let Some((repo, _)) = ours(ingress, &landed) {
                for number in [Some(landed.pr), landed.issue].into_iter().flatten() {
                    ingress.defer(repo, number);
                }
            }
        }
        return Ok(());
    };
    let Ok(mut landed) = serde_json::from_value::<Landed>(doc.value) else {
        return Err((key.to_owned(), "its document is not readable".into()));
    };
    // The row can have left the settings since.
    if !landed.settled
        && let Some((repo, writer)) = ours(ingress, &landed)
    {
        let closed = close(repo, writer, &ingress.main_branch, &landed).await;
        landed.left_open = !closed.map_err(|why| (landed.name(), why))?;
    }
    landed.settled = true;
    // The document is written anew now, so keep the time that it had.
    landed.at = landed.at.or(Some(doc.created));
    match hub.doc_update(key, json!(landed), doc.revision).await {
        Ok(_) | Err(HubError::Conflict { .. }) => (),
        Err(_) => return Err((landed.name(), HUB.into())),
    }
    ingress.landings.settled(&landed, doc.created);
    ingress.landings.open.lock().unwrap().remove(key);
    if let Some((repo, _)) = ours(ingress, &landed) {
        // What the scan left out, and a closure whose webhook did not come.
        ingress.defer(repo, landed.pr);
        // One that was left open can have been opened again before it was settled.
        if let Some(issue) = landed.issue {
            ingress.defer(repo, issue);
        }
    }
    Ok(())
}

/// Whether this open issue has been open since its last landing, or that is not settled
/// yet: then it is read again. To state it as opened would queue the landed task again
/// (#3716).
pub(super) async fn left_open(
    ingress: &Ingress,
    repo: &ForgejoForge,
    issue: u64,
) -> crate::Result<bool> {
    // In this order: a landing is among the last ones before it is no longer held.
    if ingress.landings.holds(&repo.repo, issue) {
        return Ok(true);
    }
    let Some(landed) = ingress.landings.last(&repo.repo, issue) else {
        return Ok(false);
    };
    let path = format!("{}/issues/{issue}/timeline", repo.repo_api(&repo.repo)?);
    for row in repo.list("issue timeline", &path).await? {
        if row["type"] == "reopen" {
            let at = sync::date(&row["created_at"]);
            let at = at.ok_or_else(|| crate::invalid("a reopening has no time"))?;
            // Both are in whole seconds. In the same one, rather state it.
            if at >= landed {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Whether the task's issue is known to be closed now.
async fn close(
    repo: &ForgejoForge,
    writer: u64,
    main: &str,
    landed: &Landed,
) -> Result<bool, String> {
    const PULL: &str = "the pull request could not be read";
    let api = repo.repo_api(&repo.repo).map_err(|e| e.to_string())?;
    let path = format!("{api}/pulls/{}", landed.pr);
    let pull = repo.get_opt("pull request", &path, MAX_JSON).await;
    let Some(pull) = pull.map_err(|_| PULL)? else {
        tracing::warn!(pr=%landed.name(), "a landed pull request is gone from the forge");
        return Ok(false);
    };
    if pull["number"] != landed.pr {
        return Err("the forge answered with another pull request".into());
    }
    let head = sha_at(&pull, "/head/sha").ok_or(PULL)?;
    // One that the forge shows as merged has the commit already.
    if !pull["merged"].as_bool().ok_or(PULL)? {
        comment(repo, &api, writer, main, landed, head).await?;
    }
    if is_open(&pull).ok_or(PULL)? {
        shut(repo, &path, &format!("#{}", landed.pr)).await?;
    }
    let Some(issue) = landed.issue else {
        return Ok(false);
    };
    const ISSUE: &str = "the issue could not be read";
    let path = format!("{api}/issues/{issue}");
    let row = repo.get("issue", &path, MAX_JSON).await;
    let row = row.map_err(|_| ISSUE)?;
    if row["number"] != issue {
        return Err("the forge answered with another issue".into());
    }
    if is_open(&row).ok_or(ISSUE)? {
        let closes = risk::closes(repo, landed.pr, issue).await;
        if !closes.map_err(|_| "the issue's record of the pull request could not be read")? {
            return Ok(false);
        }
        shut(repo, &path, &format!("issue #{issue}")).await?;
    }
    Ok(true)
}

fn is_open(row: &Value) -> Option<bool> {
    match row["state"].as_str()? {
        "open" => Some(true),
        "closed" => Some(false),
        _ => None,
    }
}

async fn comment(
    repo: &ForgejoForge,
    api: &str,
    writer: u64,
    main: &str,
    landed: &Landed,
    live: &str,
) -> Result<(), String> {
    let marker = landed.marker();
    let path = format!("{api}/issues/{}/comments", landed.pr);
    let rows = repo.list("issue comments", &path).await;
    let rows = rows.map_err(|_| "the comments could not be read")?;
    // Only the adaptor's own: anyone can write the marker.
    let told = |row: &Value| {
        row["user"]["id"] == writer && row["body"].as_str().is_some_and(|b| b.contains(&marker))
    };
    if rows.iter().any(told) {
        return Ok(());
    }
    let Landed { head, merge, .. } = landed;
    // No issue is named: the forge would take it for a reference.
    let mut text = format!("Landed on `{main}` as {merge}, from head {head}.");
    if live != head {
        text += &format!(" The branch has moved since: {live} has not landed.");
    }
    let body = json!({"body":format!("{text}\n\n{marker}")});
    write(repo, Method::Post, &path, &body, "the comment").await
}

async fn shut(repo: &ForgejoForge, path: &str, what: &str) -> Result<(), String> {
    let body = json!({"state":"closed"});
    let what = format!("to close {what}");
    write(repo, Method::Patch, path, &body, &what).await
}

// It may be done although no answer came. The next try reads the forge first.
async fn write(
    repo: &ForgejoForge,
    method: Method,
    path: &str,
    body: &Value,
    what: &str,
) -> Result<(), String> {
    let url = repo.url(path);
    let authorization = repo.read_authorization();
    let write = Request::write(method, &url, Some(body), Some(&authorization), MAX_JSON);
    let reply = repo.transport.send(write).await;
    let reply = reply.map_err(|_| format!("no answer to the write: {what}"))?;
    match reply.status {
        200 | 201 => Ok(()),
        status => Err(format!("the forge refused {what} (HTTP {status})")),
    }
}

#[cfg(test)]
impl Landings {
    /// Once the worker has tried all that is due by now.
    pub async fn idle(&self, now: hgl_ai_kit::Time) {
        self.due.idle(now).await;
    }
}
