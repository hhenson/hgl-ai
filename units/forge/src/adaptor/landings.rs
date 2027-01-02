//! Closes what the lander has landed (#3695): one comment on the pull request with
//! the landed commit, then the pull request, and the task's issue if the pull
//! request says that it closes it, plus the issues in its Also settles line. The
//! landing is saved first, so a forge that is
//! away holds back no other event, and one worker writes. Once it is settled
//! nothing is closed again, so what a person opens later stays open.
use super::{
    ForgejoForge, Ingress,
    closes::{Closes, Turn},
    comments,
    due::{Due, Job, Trouble},
    figures::Source,
    missed::{Missed, Which, create},
    ready, receipts, risk, sync,
};
use crate::{
    MAX_JSON,
    fact::{digest, exact_commit},
    http::{Method, Request, unwritten},
    sha_at,
};
use hgl_ai_kit::{Check, Handled, Hub, Message, Place, Time, landing::ExceptionStyle};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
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
    /// The health check names so many issues that were left open.
    pub shown: usize,
}

impl Default for Figures {
    fn default() -> Self {
        Self {
            retry_s: 30,
            shown: 5,
        }
    }
}

impl Figures {
    pub(super) fn valid(self) -> crate::Result<Self> {
        if self.retry_s == 0 || self.shown == 0 {
            return Err(crate::invalid("a figure of [forge.landed] is 0"));
        }
        Ok(self)
    }
}

/// The lander's event, whole, as a skip sets it aside.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Given {
    id: String,
    place: Place,
    message: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Landed {
    repo: String,
    /// None: neither the lander nor a binding names the task.
    issue: Option<u64>,
    pr: u64,
    head: String,
    merge: String,
    settled: bool,
    /// The task's issue was not known to be closed when this was settled. Saved, so
    /// that a try after a lost answer from the hub still tells it.
    #[serde(default)]
    left_open: bool,
    /// When the lander said so. None: the document is from before #3716.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at: Option<Time>,
    /// Until it is settled. None also in a document from before #4307. The comment on an
    /// override is made from it: a second copy of the reason can exceed a document's limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    given: Option<Given>,
    /// A skip settled it, so an unskip still has to close what it names.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    skipped: bool,
}

impl Landed {
    fn judged(&self) -> Option<&Value> {
        self.given.as_ref()?.message["body"].get("judged")
    }

    fn key(&self) -> String {
        format!("{PREFIX}{}", digest(&(&self.repo, self.pr, &self.merge)))
    }

    fn name(&self) -> String {
        format!("{}#{}", self.repo, self.pr)
    }

    fn found(&mut self, landings: &Landings, task: Task) {
        self.left_open = matches!(task, Task::Left);
        // Nothing is left to close, to tell of or to read again. A skip or an earlier landing
        // can have told that it was left open.
        if matches!(task, Task::Gone)
            && let Some(issue) = self.issue.take()
        {
            landings.closed(&self.repo, issue);
        }
    }

    /// In the comment, so that a repeat finds it.
    fn marker(&self) -> String {
        format!("<!-- forge-landed-{} -->", self.merge)
    }

    /// The lander's record of the override by which it landed.
    fn by_override(&self) -> Option<&Value> {
        let body = &self.given.as_ref()?.message["body"];
        (body["mark"] == "override").then(|| &body["override"])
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
        given: Some(Given {
            id: msg.env.id.clone(),
            place: msg.place.clone(),
            message: msg.to_json(),
        }),
        skipped: false,
    })
}

/// Who asked for an override, what did not hold and why it landed all the same, of a
/// record that the schema accepts. The reason has no bound, so it is last: a cut takes
/// none of the rest.
fn set_aside(record: &Value) -> String {
    let word = |row: &Value, key: &str| row[key].as_str().unwrap_or_default().to_owned();
    let unmet = record["unmet"].as_array().into_iter().flatten();
    let unmet = unmet.map(|line| {
        let [name, status, record] = ["name", "status", "record"].map(|key| word(line, key));
        format!("- {name} ({status}): {record}")
    });
    let mut unmet = unmet.collect::<Vec<_>>().join("\n");
    if unmet.is_empty() {
        unmet = "(the record names nothing)".into();
    }
    receipts::block(&format!(
        "Asked by: {}\n\nDid not hold:\n{unmet}\n\nReason:\n{}",
        word(record, "by"),
        word(record, "reason")
    ))
}

/// The last settled landing of an issue.
struct Last {
    at: Time,
    pr: u64,
    /// It left the issue open, and nothing has shown the issue closed since.
    open: bool,
}

/// What is not settled. A start finds it in the documents again.
pub(super) struct Landings {
    pub(in crate::adaptor) figures: Source<Figures>,
    due: Due,
    /// A try and an unskip of one landing take turns, by its key.
    turns: ready::Turns,
    pub(super) closes: Closes,
    open: Mutex<BTreeMap<String, Landed>>,
    /// The last settled landing of each issue, by repository and number.
    last: Mutex<BTreeMap<(String, u64), Last>>,
    missed: Missed,
}

impl Landings {
    pub fn new(figures: Figures, file: Option<PathBuf>) -> Self {
        Self {
            figures: Source::new(figures, file, |cfg| cfg.landed.valid()),
            due: Due::new("a landed pull request is not closed"),
            turns: ready::Turns::default(),
            closes: Closes::default(),
            open: Mutex::default(),
            last: Mutex::default(),
            missed: Missed::new(SUBJECT, THROUGH, "a landing among them may not be closed"),
        }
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
        let key = (landed.repo.clone(), issue);
        let mut last = self.last.lock().unwrap();
        if last.get(&key).is_none_or(|known| known.at <= at) {
            let (pr, open) = (landed.pr, landed.left_open);
            last.insert(key, Last { at, pr, open });
        }
    }

    /// The forge shows this issue as closed, or has it no more.
    pub fn closed(&self, repo: &str, issue: u64) {
        let mut last = self.last.lock().unwrap();
        if let Some(last) = last.get_mut(&(repo.to_owned(), issue)) {
            last.open = false;
        }
    }

    /// All that is open in the repository, as the start lists it.
    pub fn listed(&self, repo: &str, open: &BTreeSet<u64>) {
        let mut last = self.last.lock().unwrap();
        for ((name, issue), last) in last.iter_mut() {
            if name == repo && !open.contains(issue) {
                last.open = false;
            }
        }
    }

    /// The issues that a landing left open, for the health check.
    fn left(&self, shown: usize) -> Option<String> {
        let last = self.last.lock().unwrap();
        let mut open = last.iter().filter(|(_, last)| last.open);
        let named: Vec<_> = open
            .by_ref()
            .take(shown)
            .map(|((repo, issue), last)| format!("{repo}#{issue} by #{}", last.pr))
            .collect();
        if named.is_empty() {
            return None;
        }
        let more = match open.count() {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        Some(format!("issues left open: {}{more}", named.join(", ")))
    }

    fn last(&self, repo: &str, issue: u64) -> Option<Time> {
        let last = self.last.lock().unwrap();
        last.get(&(repo.to_owned(), issue)).map(|last| last.at)
    }

    /// Whether this issue or pull request has landed and may still have to be closed.
    pub fn holds(&self, repo: &str, number: u64) -> bool {
        let open = self.open.lock().unwrap();
        let names = |l: &Landed| l.repo == repo && (l.pr == number || l.issue == Some(number));
        open.values().any(names)
    }

    /// How far the read of EVT is, while one runs.
    pub fn reading(&self) -> Option<String> {
        self.missed.reading()
    }

    pub fn check(&self) -> Check {
        let (Figures { retry_s, shown }, wrong) = self.figures.now();
        let figures = format!("retry_s {retry_s}, shown {shown}");
        let gone = self.missed.gone();
        // To leave an issue open can be what its pull request asked for, so that alone
        // is no warning.
        let told: String = [self.left(shown), gone.clone()]
            .into_iter()
            .flatten()
            .map(|told| format!("; {told}"))
            .collect();
        match (self.due.trouble(), wrong) {
            (None, None) if gone.is_none() => Check::ok("landed", format!("{figures}{told}")),
            (None, None) => Check::warn(
                "landed",
                format!("{figures}{told}"),
                "close by hand what landed then and is still open; the next start clears this",
            ),
            (Some(((pr, why), more)), _) => Check::warn(
                "landed",
                format!("{figures}; {pr} has landed and is not settled: {why}; {more} more{told}"),
                "let the forge token comment on and close issues and pull requests, or close them by \
                 hand and run `hgl-ai forge override skip ID --reason TEXT` for the landing's ID",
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
    let landed = match landed(msg) {
        Ok(landed) => landed,
        Err(refused) => return refused,
    };
    match ready::leased(hub, msg).await {
        Ok(true) => return unskip(ingress, hub, landed).await,
        Ok(false) => (),
        Err(stop) => return stop.into(),
    }
    match save(ingress, hub, landed).await {
        Ok(()) => {
            ingress.landings.missed.passed(hub, &msg.place).await;
            Handled::Done
        }
        Err(_) => Handled::Stuck("could not save the landing".into()),
    }
}

/// The operator gives one again that a skip ended. The kit waits for the outcome, so it
/// is closed here.
async fn unskip(ingress: &Ingress, hub: &dyn Hub, given: Landed) -> Handled {
    let away = || Handled::Stuck(HUB.into());
    let Some((repo, writer)) = ready::ours(ingress, &given.repo) else {
        return Handled::Refused(format!(
            "{} is in a repository that the adaptor does not write in",
            given.name()
        ));
    };
    let key = given.key();
    let _turn = ingress.landings.turns.of(&key).await;
    let Ok(doc) = hub.doc_get(&key).await else {
        return away();
    };
    // Without a document the kit skipped it before it was saved.
    let (mut landed, revision, written) = match doc {
        Some(doc) => match serde_json::from_value::<Landed>(doc.value) {
            Ok(mut landed) => {
                // The skip took it out of the document.
                landed.given = given.given;
                // One that was settled without a skip has none where the issue is gone.
                if !landed.settled || landed.skipped {
                    landed.issue = landed.issue.or(given.issue);
                }
                landed.at = landed.at.or(given.at).or(Some(doc.created));
                (landed, Some(doc.revision), doc.created)
            }
            Err(_) => return Handled::Stuck("its document is not readable".into()),
        },
        None => (given, None, hub.clock().now()),
    };
    if landed.settled && !landed.skipped {
        // An earlier unskip can have lost the hub's reply.
        settled(ingress, &key, &landed, written);
        return Handled::Done;
    }
    if landed.issue.is_none() {
        let Ok(issue) = ready::bound_issue(ingress, hub, repo, landed.pr).await else {
            return away();
        };
        landed.issue = issue;
    }
    let closed = close(
        hub,
        ingress,
        repo,
        writer,
        &ingress.main_branch,
        &landed,
        None,
    )
    .await;
    copy(ingress, &landed);
    match closed {
        Ok(task) => landed.found(&ingress.landings, task),
        Err(why) => return Handled::Stuck(why),
    }
    (landed.settled, landed.skipped, landed.given) = (true, false, None);
    let saved = match revision {
        Some(revision) => hub.doc_update(&key, json!(landed), revision).await,
        None => hub.doc_create(&key, json!(landed)).await,
    };
    if saved.is_err() {
        return away();
    }
    settled(ingress, &key, &landed, written);
    Handled::Done
}

/// The copy of the issues reads both again, also after an error: a part can be written.
fn copy(ingress: &Ingress, landed: &Landed) {
    for number in [Some(landed.pr), landed.issue].into_iter().flatten() {
        ingress.changed(&landed.repo, number);
    }
}

// A landing that comes again changes nothing.
async fn save(ingress: &Ingress, hub: &dyn Hub, mut landed: Landed) -> crate::Result<()> {
    let unsaved = |_| crate::invalid("the hub could not be read or written");
    let Some((repo, _)) = ready::ours(ingress, &landed.repo) else {
        return Ok(());
    };
    // It takes no turn: a try can wait long for the forge, and holds back no event. A try
    // that this adds after the landing is settled goes by the document.
    let key = landed.key();
    if let Some(doc) = hub.doc_get(&key).await.map_err(unsaved)? {
        if doc.value["settled"] == true {
            return Ok(());
        }
        landed.issue = landed.issue.or(doc.value["issue"].as_u64());
    } else {
        if landed.issue.is_none() {
            landed.issue = ready::bound_issue(ingress, hub, repo, landed.pr).await?;
        }
        let saved = create(hub, &key, json!(landed)).await;
        saved.map_err(unsaved)?;
    }
    ingress.landings.add(landed, hub.clock().now());
    Ok(())
}

/// Before the first event: what a stop left, and each landing in EVT since the last
/// one that was saved. The consumer alone does not give one that it passed before this kind was
/// among its filters (#3469), and gives the others only after the scan.
pub(super) async fn load(ingress: &Ingress) -> crate::Result<()> {
    let hub = ingress.hub.as_ref();
    for key in ingress.list(PREFIX).await? {
        let doc = ingress.get(&key).await?;
        let Some(doc) = doc else { continue };
        if doc.value["settled"] == true {
            if let Ok(mut landed) = serde_json::from_value::<Landed>(doc.value) {
                // Nothing would show that an issue of another's repository is closed.
                landed.left_open &= ready::ours(ingress, &landed.repo).is_some();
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
    catch_up(ingress, Which::All).await
}

/// Save each landing in EVT since the last one that was saved.
pub(super) async fn catch_up(ingress: &Ingress, which: Which) -> crate::Result<()> {
    let hub = &super::later::ServiceHub::startup(ingress);
    let unread = |error: hgl_ai_kit::HubError| {
        hub.failure(format!(
            "save landings recovery progress: {}",
            hgl_ai_kit::redact::redact(&error.to_string())
        ))
    };
    let scan = ingress.landings.missed.scan(ingress, which).await?;
    let Some(mut scan) = scan else {
        return Ok(());
    };
    while let Some(msg) = scan.next().await? {
        // One that is not valid is refused when it is delivered.
        if let Ok(landed) = landed(&msg) {
            save(ingress, hub, landed)
                .await
                .map_err(|err| hub.failure(err))?;
        }
    }
    scan.finish().await.map_err(unread)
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

const HUB: &str = "the hub could not be read or written";

async fn attempt(ingress: &Ingress, key: &str) -> Result<(), Trouble> {
    let _turn = ingress.landings.turns.of(key).await;
    let hub = ingress.hub.as_ref();
    let failed = |_| (key.to_owned(), HUB.to_owned());
    let Some(doc) = hub.doc_get(key).await.map_err(failed)? else {
        // Somebody deleted it. The scan can have left both out, so read them now.
        let gone = ingress.landings.open.lock().unwrap().remove(key);
        if let Some(landed) = gone {
            tracing::warn!(pr=%landed.name(), "the document of a landing is gone: it is not closed");
            if let Some((repo, _)) = ready::ours(ingress, &landed.repo) {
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
    if landed.settled {
        // An earlier try lost the hub's reply, or an unskip already settled it.
        if ingress.landings.open.lock().unwrap().contains_key(key) {
            settled(ingress, key, &landed, doc.created);
        }
        return Ok(());
    }
    // The row can have left the settings since.
    if let Some((repo, writer)) = ready::ours(ingress, &landed.repo) {
        let name = landed.name();
        let trouble = |why: String| (name.clone(), why);
        let mut held = None;
        if let Some(given) = &landed.given {
            // One that failed before can have been skipped since, also before a restart.
            let there = hub.doc_get(&ready::held_key(&given.id)).await;
            if there.map_err(|_| trouble(HUB.into()))?.is_some() {
                held = hold(hub, given).await.map_err(|stop| trouble(stop.why()))?;
                landed.skipped = held.is_none();
            }
        }
        if landed.skipped {
            tracing::warn!(pr=%name, "a landing was skipped: what is open of it stays open");
            // Nothing has looked, so it is told until the forge shows the issue closed.
            landed.left_open = true;
        } else {
            let main = &ingress.main_branch;
            let closed = close(hub, ingress, repo, writer, main, &landed, held.as_mut()).await;
            copy(ingress, &landed);
            match closed {
                Ok(task) => landed.found(&ingress.landings, task),
                Err(mut why) => {
                    if let Some(given) = &landed.given {
                        // From here a skip can end it. The hub may not have settled the
                        // delivery yet: then the next try does this.
                        if held.is_none() {
                            held = hold(hub, given).await.ok().flatten();
                        }
                        if let Some(held) = &mut held {
                            held.waits(&why).await;
                        }
                        why += &format!(" (landing {})", given.id);
                    }
                    return Err(trouble(why));
                }
            }
            if let Some(held) = &mut held {
                held.past().await.map_err(|stop| trouble(stop.why()))?;
            }
        }
    }
    landed.settled = true;
    landed.given = None;
    // The document is written anew now, so keep the time that it had.
    landed.at = landed.at.or(Some(doc.created));
    hub.doc_update(key, json!(landed), doc.revision)
        .await
        .map_err(|_| (landed.name(), HUB.into()))?;
    settled(ingress, key, &landed, doc.created);
    Ok(())
}

/// Its record for a skip. None: a skip has ended it.
async fn hold<'a>(hub: &'a dyn Hub, given: &Given) -> Result<Option<ready::Held<'a>>, ready::Stop> {
    let (place, message) = (given.place.clone(), given.message.clone());
    ready::Held::of(hub, &given.id, place, message, "it is tried again").await
}

/// Nothing holds back the reads of its pull request and its issue any more.
fn settled(ingress: &Ingress, key: &str, landed: &Landed, written: Time) {
    if landed.left_open
        && let Some(issue) = landed.issue
    {
        tracing::warn!(pr=%landed.name(), issue, "a landing did not close its issue, which may still be open");
    }
    ingress.landings.settled(landed, written);
    ingress.landings.open.lock().unwrap().remove(key);
    ingress.landings.due.remove(key);
    if let Some((repo, _)) = ready::ours(ingress, &landed.repo) {
        // What the scan left out, and a closure whose webhook did not come.
        ingress.defer(repo, landed.pr);
        // One that was left open can have been opened again before it was settled.
        if let Some(issue) = landed.issue {
            ingress.defer(repo, issue);
        }
    }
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
    let path = format!("{}/issues/{issue}", repo.repo_api(&repo.repo)?);
    for row in repo.timeline(&path).await? {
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

/// What the forge shows of the task's issue once the landing is closed.
#[derive(Serialize, Deserialize)]
enum Task {
    Closed,
    /// It is open, or the landing names none.
    Left,
    /// Somebody deleted it.
    Gone,
}

/// With `held` a skip that comes first stops each write that is still to come.
async fn close(
    hub: &dyn Hub,
    ingress: &Ingress,
    repo: &ForgejoForge,
    writer: u64,
    main: &str,
    landed: &Landed,
    mut held: Option<&mut ready::Held<'_>>,
) -> Result<Task, String> {
    const PULL: &str = "the pull request could not be read";
    let api = repo.repo_api(&repo.repo).map_err(|e| e.to_string())?;
    let by = By {
        hub,
        repo,
        writer,
        settle_s: ingress.writes.settle_s(),
        accepted: &ingress.comments,
    };
    let path = format!("{api}/pulls/{}", landed.pr);
    let pull = repo.get_opt("pull request", &path, MAX_JSON).await;
    let Some(pull) = pull.map_err(|_| PULL)? else {
        tracing::warn!(pr=%landed.name(), "a landed pull request is gone from the forge");
        return Ok(Task::Left);
    };
    if pull["number"] != landed.pr {
        return Err("the forge answered with another pull request".into());
    }
    let head = sha_at(&pull, "/head/sha").ok_or(PULL)?;
    let settlement = ready::closing::accepted(hub, &landed.repo, landed.pr, &landed.head).await;
    // One that the forge shows as merged has the commit already, but no mark of an override.
    if !pull["merged"].as_bool().ok_or(PULL)?
        || landed.by_override().is_some()
        || landed.judged().is_some()
    {
        comment(by, main, landed, head, held.as_deref_mut()).await?;
    }
    if is_open(&pull).ok_or(PULL)? {
        let what = format!("#{}", landed.pr);
        shut(repo, &path, &what, held.as_deref_mut()).await?;
    }
    let mut extra_failure = None;
    let settlement = settlement?;
    let mut keeps_open = false;
    if let Some(settlement) = &settlement {
        keeps_open = settlement.keep_open;
        for &issue in &settlement.issues {
            if let Err(why) = settle_extra(
                hub,
                ingress,
                repo,
                writer,
                landed,
                issue,
                held.as_deref_mut(),
            )
            .await
            {
                extra_failure.get_or_insert(why);
            }
        }
    }
    let task = if settlement.is_some_and(|entry| !entry.issues.is_empty()) {
        let key = format!("doc.forge.landing-task.{}", digest(&landed.key()));
        if let Some(doc) = hub.doc_get(&key).await.map_err(|_| HUB)? {
            serde_json::from_value(doc.value).map_err(|_| HUB)?
        } else {
            let task = close_task(hub, ingress, repo, writer, landed, keeps_open, held).await?;
            hub.doc_create(&key, json!(task)).await.map_err(|_| HUB)?;
            task
        }
    } else {
        close_task(hub, ingress, repo, writer, landed, keeps_open, held).await?
    };
    match extra_failure {
        Some(why) => Err(why),
        None => Ok(task),
    }
}

async fn close_task(
    hub: &dyn Hub,
    ingress: &Ingress,
    repo: &ForgejoForge,
    writer: u64,
    landed: &Landed,
    keeps_open: bool,
    held: Option<&mut ready::Held<'_>>,
) -> Result<Task, String> {
    let Some(issue) = landed.issue else {
        return Ok(Task::Left);
    };
    const ISSUE: &str = "the issue could not be read";
    let api = repo.repo_api(&repo.repo).map_err(|e| e.to_string())?;
    let path = format!("{api}/issues/{issue}");
    let turn = ingress
        .landings
        .closes
        .turn(hub, repo, issue, ingress.writes.settle_s())
        .await;
    let row = repo.get_opt("issue", &path, MAX_JSON).await;
    let Some(row) = row.map_err(|_| ISSUE)? else {
        tracing::warn!(pr=%landed.name(), issue, "the issue of a landing is gone from the forge");
        return Ok(Task::Gone);
    };
    if row["number"] != issue {
        return Err("the forge answered with another issue".into());
    }
    if is_open(&row).ok_or(ISSUE)? {
        // The forge has both under one kind of number, and closes either by this path.
        if !row["pull_request"].is_null() {
            tracing::warn!(pr=%landed.name(), issue, "a landing names a pull request as its issue");
            return Ok(Task::Left);
        }
        if keeps_open {
            return Ok(Task::Left);
        }
        let named = risk::closes(repo, landed.pr, issue).await;
        if !named.map_err(|_| "the issue's record of the pull request could not be read")? {
            return Ok(Task::Left);
        }
        shut_issue(&turn, repo, writer, landed, issue, held).await?;
    }
    Ok(Task::Closed)
}

/// Record each result as it completes, so a later failure does not cause an
/// issue that someone has since reopened to be closed again.
async fn settle_extra(
    hub: &dyn Hub,
    ingress: &Ingress,
    repo: &ForgejoForge,
    writer: u64,
    landed: &Landed,
    issue: u64,
    mut held: Option<&mut ready::Held<'_>>,
) -> Result<(), String> {
    let mark = digest(&(&landed.repo, landed.pr, &landed.merge, issue));
    let key = format!("doc.forge.landing-issue.{mark}");
    if hub.doc_get(&key).await.map_err(|_| HUB)?.is_some() {
        return Ok(());
    }
    let api = repo.repo_api(&repo.repo).map_err(|err| err.to_string())?;
    let path = format!("{api}/issues/{issue}");
    let turn = ingress
        .landings
        .closes
        .turn(hub, repo, issue, ingress.writes.settle_s())
        .await;
    let row = repo
        .get_opt("issue to settle", &path, MAX_JSON)
        .await
        .map_err(|_| format!("issue #{issue} could not be read"))?;
    let Some(row) = row.filter(|row| row["number"] == issue && row["pull_request"].is_null())
    else {
        tracing::warn!(pr=%landed.name(), issue, "the Ready's target is no longer an issue in this repository");
        return finish_extra(hub, &key).await;
    };
    if !is_open(&row).ok_or_else(|| format!("issue #{issue} has no readable state"))? {
        return finish_extra(hub, &key).await;
    }

    let marker = format!("<!-- forge-settled-{mark} -->");
    let text = format!(
        "Settled by pull request #{} in merge {}.",
        landed.pr, landed.merge
    );
    let by = By {
        hub,
        repo,
        writer,
        settle_s: ingress.writes.settle_s(),
        accepted: &ingress.comments,
    };
    comment_once(by, issue, &text, &marker, held.as_deref_mut()).await?;
    shut_issue(&turn, repo, writer, landed, issue, held).await?;
    finish_extra(hub, &key).await
}

async fn finish_extra(hub: &dyn Hub, key: &str) -> Result<(), String> {
    hub.doc_create(key, json!(true)).await.map_err(|_| HUB)?;
    Ok(())
}

fn is_open(row: &Value) -> Option<bool> {
    match row["state"].as_str()? {
        "open" => Some(true),
        "closed" => Some(false),
        _ => None,
    }
}

async fn comment(
    by: By<'_>,
    main: &str,
    landed: &Landed,
    live: &str,
    held: Option<&mut ready::Held<'_>>,
) -> Result<(), String> {
    let Landed { head, merge, .. } = landed;
    // No issue is named: the forge would take it for a reference.
    let mut text = format!("Landed on `{main}` as {merge}, from head {head}.");
    if live != head {
        text += &format!(" The branch has moved since: {live} has not landed.");
    }
    if let Some(record) = landed.by_override() {
        let said = set_aside(record);
        text += &format!("\n\n**Landed by an override**, not by the landing rules.\n\n{said}");
    }
    if let Some(j) = landed.judged() {
        text += &judgement(j);
    }
    comment_once(by, landed.pr, &text, &landed.marker(), held).await
}

/// Where a comment is written, and as whom.
#[derive(Clone, Copy)]
pub(super) struct By<'a> {
    pub hub: &'a dyn Hub,
    pub repo: &'a ForgejoForge,
    pub writer: u64,
    /// So long a write with no answer can still arrive.
    pub settle_s: u32,
    pub accepted: &'a comments::Accepted,
}

/// The text and then its marker, unless the adaptor has written that comment already. An
/// error also while an earlier send of it can still arrive.
pub(super) async fn comment_once(
    by: By<'_>,
    number: u64,
    text: &str,
    marker: &str,
    held: Option<&mut ready::Held<'_>>,
) -> Result<(), String> {
    let By {
        hub,
        repo,
        writer,
        settle_s,
        accepted,
    } = by;
    let api = repo.repo_api(&repo.repo).map_err(|e| e.to_string())?;
    let path = format!("{api}/issues/{number}/comments");
    let read_at = hub.clock().now();
    let rows = repo.list("issue comments", &path).await;
    let rows = rows.map_err(|_| "the comments could not be read")?;
    // Only the adaptor's own, and only at the end: anyone can write the marker, and a
    // review that the adaptor shows can quote one.
    let ends = |body: &str| body.trim_end().ends_with(marker);
    let told = |row: &Value| row["user"]["id"] == writer && row["body"].as_str().is_some_and(ends);
    let on = (repo.repo.as_str(), number);
    if rows.iter().any(told) {
        return comments::Record::confirm(hub, accepted, on, marker).await;
    }
    let record = comments::Record::missing(hub, accepted, on, marker, read_at, settle_s).await?;
    let Some(record) = record else {
        return Ok(());
    };
    let text = format!("{text}\n\n{marker}");
    let write = async {
        let sent = record.send(repo, &path, &text, "the comment").await;
        sent.map(drop).map_err(comments::Failed::why)
    };
    alone(held, write).await
}

async fn shut(
    repo: &ForgejoForge,
    path: &str,
    what: &str,
    held: Option<&mut ready::Held<'_>>,
) -> Result<(), String> {
    let body = json!({"state":"closed"});
    let what = format!("to close {what}");
    alone(held, write(repo, Method::Patch, path, &body, &what)).await
}

/// Closes this open issue, unless this landing closed it and somebody opened it again.
async fn shut_issue(
    turn: &Turn<'_>,
    repo: &ForgejoForge,
    writer: u64,
    landed: &Landed,
    issue: u64,
    held: Option<&mut ready::Held<'_>>,
) -> Result<(), String> {
    let by = landed.key();
    if !turn.claim(writer, &by, None).await? {
        return Ok(());
    }
    // A skip can come before anything is sent.
    let mut done = true;
    let what = format!("to close issue #{issue}");
    let api = repo.repo_api(&repo.repo).map_err(|e| e.to_string())?;
    let url = repo.url(&format!("{api}/issues/{issue}"));
    let body = json!({"state":"closed"});
    let authorization = repo.read_authorization();
    let send = async {
        let request = Request::write(
            Method::Patch,
            &url,
            Some(&body),
            Some(&authorization),
            MAX_JSON,
        );
        done = false;
        let status = repo.transport.send_status(request).await;
        done = match &status {
            // Any other, as a 202, leaves open what is still to come.
            Ok(status) => taken(*status, &what).is_ok() || unwritten(*status),
            Err(err) => matches!(err, crate::Error::NotSent),
        };
        taken(
            status.map_err(|_| format!("no answer to the write: {what}"))?,
            &what,
        )
    };
    let shut = alone(held, send).await;
    turn.ended(&by, done).await;
    shut
}

/// One write, during which a skip waits. A skip that came first lets none begin. It is
/// taken for the write alone: a read of the forge can hang, and a skip ends that.
async fn alone(
    held: Option<&mut ready::Held<'_>>,
    write: impl Future<Output = Result<(), String>>,
) -> Result<(), String> {
    let Some(held) = held else {
        return write.await;
    };
    held.writing().await.map_err(ready::Stop::why)?;
    write.await?;
    held.written().await.map_err(ready::Stop::why)
}

// It may be done although no answer came. The next try reads the forge first.
pub(super) async fn write(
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
    taken(reply.status, what)
}

pub(super) fn taken(status: u16, what: &str) -> Result<(), String> {
    match status {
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

fn judgement(j: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(rule) = j.get("rule") {
        lines.push(format!(
            "Landing rule {} at revision {}",
            rule["id"].as_str().unwrap_or_default(),
            rule["rev"]
        ));
    }
    for exception in j["exceptions"].as_array().into_iter().flatten() {
        lines.extend(ExceptionStyle::Comment.line(exception));
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("\n\n{}", receipts::block(&lines.join("\n")))
    }
}

#[test]
fn reports_both_exceptions_for_a_supporting_waiver() {
    let j = json!({"rule":{"id":"urgent","rev":40},"exceptions":[
 {"kind":"omitted","proof":"tested","by":"owner","reason":"restoration"},
 {"kind":"waived","proof":"tested","by":"operator","reason":"offline","until":"20261230T120000Z"}]});
    assert_eq!(
        judgement(&j),
        concat!(
            "\n\n```text\n",
            "Landing rule urgent at revision 40\n",
            "omitted tested by owner — restoration\n",
            "waived tested by operator until 20261230T120000Z — offline\n",
            "```"
        )
    );
}
