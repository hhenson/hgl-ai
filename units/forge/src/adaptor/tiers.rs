//! The `tier-N` label of a task's pull request, by the coordinator's applied
//! decision (#3382). The decision is saved first, so a forge that is away holds
//! back no other event, and one worker writes the labels. It only adds one: the
//! highest on the pull request governs, so nothing here lowers a tier.
use super::{ForgejoForge, Ingress, figures::Source, ready};
use crate::{
    MAX_JSON,
    fact::{digest, exact_commit},
    http::{Method, Request},
    sha_at,
};
use hgl_ai_kit::{Check, Handled, Hub, HubError, Message, Time};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

pub(super) const SUBJECT: &str = "evt.coordinator.decision";
const PREFIX: &str = "doc.forge.tier.";

/// `[forge.tier]` of the host file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Figures {
    /// A label that could not be written is tried again after this.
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
            return Err(crate::invalid("a figure of [forge.tier] is 0"));
        }
        Ok(self)
    }
}

/// The newest decision of one pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Wanted {
    repo: String,
    issue: u64,
    pr: u64,
    head: String,
    tier: u8,
    /// Its place in EVT.
    at: u64,
    /// The label is there, or the decision is about what is no more.
    settled: bool,
}

impl Wanted {
    fn key(&self) -> String {
        format!("{PREFIX}{}", digest(&(&self.repo, self.pr)))
    }

    fn name(&self) -> String {
        format!("{}#{}", self.repo, self.pr)
    }
}

/// None: a decision that asks for no label.
fn wanted(msg: &Message) -> Result<Option<Wanted>, Handled> {
    let refuse = || Handled::Refused("invalid coordinator decision".into());
    if msg.env.kind != SUBJECT
        || msg.env.v != 2
        || msg.env.sender != "coordinator"
        || !crate::schema::accepts("evt.coordinator.decision.v2", &msg.body)
    {
        return Err(refuse());
    }
    // 1 to 3, by the schema.
    let Some(tier) = msg.body["tier"].as_u64() else {
        return Ok(None);
    };
    if msg.body["state"] != "applied" {
        return Ok(None);
    }
    let about = msg.env.about.as_ref().ok_or_else(refuse)?;
    let number = |n: Option<u64>| n.filter(|n| *n > 0).ok_or_else(refuse);
    let head = about.head.as_ref().filter(|s| exact_commit(s));
    Ok(Some(Wanted {
        repo: about.repo.clone().ok_or_else(refuse)?,
        issue: number(about.issue)?,
        pr: number(about.pr)?,
        head: head.ok_or_else(refuse)?.clone(),
        tier: tier as u8,
        at: msg.place.seq,
        settled: false,
    }))
}

#[derive(Default)]
struct Entry {
    /// None: it is tried now, and no decision came since.
    due: Option<Time>,
    /// The pull request, and why it has no label.
    trouble: Option<(String, String)>,
}

/// What is not settled, by document. A start finds it in the documents again.
pub(super) struct Tiers {
    figures: Source<Figures>,
    entries: Mutex<BTreeMap<String, Entry>>,
    wake: Notify,
    /// How often the worker had nothing to do.
    #[cfg(test)]
    waits: tokio::sync::watch::Sender<usize>,
}

impl Tiers {
    pub fn new(figures: Figures, file: Option<PathBuf>) -> Self {
        Self {
            figures: Source::new(figures, file, |cfg| cfg.tier.valid()),
            entries: Mutex::default(),
            wake: Notify::new(),
            #[cfg(test)]
            waits: Default::default(),
        }
    }

    fn due(&self, key: String, now: Time) {
        self.entries.lock().unwrap().entry(key).or_default().due = Some(now);
        self.wake.notify_one();
    }

    // The next one, or until when there is none.
    fn take(&self, now: Time) -> Result<String, Option<Time>> {
        let mut entries = self.entries.lock().unwrap();
        let waiting = entries.iter_mut().filter(|(_, e)| e.due.is_some());
        match waiting.min_by_key(|(_, e)| e.due) {
            Some((key, entry)) if entry.due <= Some(now) => {
                entry.due = None;
                Ok(key.clone())
            }
            next => Err(next.and_then(|(_, e)| e.due)),
        }
    }

    fn settle(&self, key: &str, outcome: Result<(), (String, String)>, now: Time) {
        let retry_s = self.figures.now().0.retry_s;
        let mut entries = self.entries.lock().unwrap();
        let Some(entry) = entries.get_mut(key) else {
            return;
        };
        match outcome {
            Ok(()) if entry.due.is_none() => {
                entries.remove(key);
            }
            // Another decision came meanwhile, and is due already.
            Ok(()) => entry.trouble = None,
            Err(trouble) => {
                if entry.trouble.as_ref() != Some(&trouble) {
                    tracing::warn!(pr=%trouble.0, why=%trouble.1, "no tier label");
                }
                entry.trouble = Some(trouble);
                let later = now + chrono::Duration::seconds(retry_s.into());
                entry.due.get_or_insert(later);
            }
        }
    }

    pub fn check(&self) -> Check {
        let (Figures { retry_s }, wrong) = self.figures.now();
        let figures = format!("retry_s {retry_s}");
        let entries = self.entries.lock().unwrap();
        let mut troubles = entries.values().filter_map(|e| e.trouble.as_ref());
        let first = troubles.next();
        let more = troubles.count();
        match (first, wrong) {
            (None, None) => Check::ok("tier", figures),
            (Some((pr, why)), _) => Check::warn(
                "tier",
                format!("{figures}; {pr} has no tier label: {why}; {more} more"),
                "define tier-1, tier-2 and tier-3 in the repository and let the forge token set labels",
            ),
            (None, Some(why)) => Check::warn(
                "tier",
                format!("{figures}, as last read: {why}"),
                "correct [forge.tier] in the host file",
            ),
        }
    }
}

pub(super) async fn handle(ingress: &Ingress, hub: &dyn Hub, msg: &Message) -> Handled {
    let wanted = match wanted(msg) {
        Ok(Some(wanted)) => wanted,
        Ok(None) => return Handled::Done,
        Err(refused) => return refused,
    };
    // Without an assignment here the forge is another's to write, as for a Ready.
    if assignment(ingress, &wanted).is_none() {
        return Handled::Done;
    }
    match save(hub, &wanted).await {
        Ok(due) => {
            if due {
                ingress.tiers.due(wanted.key(), hub.clock().now());
            }
            Handled::Done
        }
        Err(_) => Handled::Stuck("could not save the tier decision".into()),
    }
}

fn assignment<'a>(ingress: &'a Ingress, wanted: &Wanted) -> Option<&'a ForgejoForge> {
    let rows = &mut ingress.ready.iter();
    rows.find(|row| row.is_for(&wanted.repo, wanted.issue))?;
    ingress.repos.values().find(|r| r.repo == wanted.repo)
}

// Whether there is something to do. A decision that comes again, or after a
// newer one, changes nothing.
async fn save(hub: &dyn Hub, wanted: &Wanted) -> Result<bool, HubError> {
    let key = wanted.key();
    match hub.doc_get(&key).await? {
        None => hub.doc_create(&key, json!(wanted)).await?,
        Some(doc) => {
            let saved = serde_json::from_value::<Wanted>(doc.value).ok();
            if let Some(saved) = saved.filter(|saved| saved.at >= wanted.at) {
                return Ok(!saved.settled);
            }
            hub.doc_update(&key, json!(wanted), doc.revision).await?
        }
    };
    Ok(true)
}

/// Before the first event: what a stop left.
pub(super) async fn load(ingress: &Ingress) -> crate::Result<()> {
    let hub = ingress.hub.as_ref();
    let unread = |_| crate::invalid("could not read the tier decisions");
    for key in hub.doc_keys(PREFIX).await.map_err(unread)? {
        let doc = hub.doc_get(&key).await.map_err(unread)?;
        if doc.is_some_and(|doc| doc.value["settled"] != true) {
            ingress.tiers.due(key, hub.clock().now());
        }
    }
    Ok(())
}

pub(super) async fn work(ingress: Arc<Ingress>) {
    let clock = ingress.hub.clock();
    let tiers = &ingress.tiers;
    loop {
        match tiers.take(clock.now()) {
            Ok(key) => {
                let outcome = attempt(&ingress, &key).await;
                tiers.settle(&key, outcome, clock.now());
            }
            Err(until) => {
                #[cfg(test)]
                tiers.waits.send_modify(|n| *n += 1);
                let sleep = async {
                    match until {
                        Some(at) => clock.until(at).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    () = tiers.wake.notified() => (),
                    () = sleep => (),
                }
            }
        }
    }
}

async fn attempt(ingress: &Ingress, key: &str) -> Result<(), (String, String)> {
    const HUB: &str = "the hub could not be read or written";
    let hub = ingress.hub.as_ref();
    let failed = |_| (key.to_owned(), HUB.to_owned());
    let Some(doc) = hub.doc_get(key).await.map_err(failed)? else {
        return Ok(());
    };
    let Ok(mut wanted) = serde_json::from_value::<Wanted>(doc.value) else {
        return Err((key.to_owned(), "its document is not readable".into()));
    };
    if wanted.settled {
        return Ok(());
    }
    let failed = |why: String| (wanted.name(), why);
    // The assignment can have left the settings since.
    if let Some(repo) = assignment(ingress, &wanted) {
        let bound = ready::is_bound(hub, repo, wanted.pr, wanted.issue).await;
        if bound.map_err(|_| failed(HUB.into()))? {
            label(repo, &wanted).await.map_err(failed)?;
        } else {
            tracing::warn!(pr=%wanted.name(), "a tier decision for a pull request that is not the task's");
        }
    }
    wanted.settled = true;
    match hub.doc_update(key, json!(wanted), doc.revision).await {
        // A newer decision, which made itself due.
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(_) => Err((wanted.name(), HUB.into())),
    }
}

fn highest(labels: &Value) -> Option<u8> {
    let names = labels.as_array()?.iter().map(|l| l["name"].as_str());
    let tier = |name: Option<&str>| {
        (1..=3).find(|n| name.is_some_and(|s| s.eq_ignore_ascii_case(&format!("tier-{n}"))))
    };
    Some(names.filter_map(tier).max().unwrap_or(0))
}

// v2's add_label, and only where the live labels do not have it.
async fn label(repo: &ForgejoForge, wanted: &Wanted) -> Result<(), String> {
    const PULL: &str = "the pull request could not be read";
    let pull = repo.pr_value(&repo.repo, wanted.pr, MAX_JSON).await;
    let pull = pull.map_err(|_| PULL)?;
    let head = sha_at(&pull, "/head/sha").ok_or(PULL)?;
    if pull["number"] != wanted.pr {
        return Err("the forge answered with another pull request".into());
    }
    match pull["state"].as_str() {
        Some("open") if head == wanted.head => (),
        // Closed, or a decision for an old head.
        Some("open" | "closed") => return Ok(()),
        _ => return Err(PULL.into()),
    }
    if highest(&pull["labels"]).ok_or(PULL)? >= wanted.tier {
        return Ok(());
    }
    let name = format!("tier-{}", wanted.tier);
    let api = repo.repo_api(&repo.repo).map_err(|e| e.to_string())?;
    let url = repo.url(&format!("{api}/issues/{}/labels", wanted.pr));
    let body = json!({"labels":[name]});
    let authorization = repo.read_authorization();
    let write = Request::write(
        Method::Post,
        &url,
        Some(&body),
        Some(&authorization),
        MAX_JSON,
    );
    let reply = repo.transport.send(write).await;
    // It may be there. The next try reads the labels first.
    let reply = reply.map_err(|_| format!("no answer to the write of {name}"))?;
    if !matches!(reply.status, 200 | 201) {
        return Err(format!("the forge refused {name} (HTTP {})", reply.status));
    }
    // Forgejo skips a name that the repository does not define, with no error.
    // The answer has the labels that are there now.
    let now = serde_json::from_str(&reply.body).unwrap_or_default();
    if highest(&now).is_none_or(|tier| tier < wanted.tier) {
        return Err(format!(
            "{name} was not added: is it defined in the repository?"
        ));
    }
    Ok(())
}

#[cfg(test)]
impl Tiers {
    /// Once the worker has tried all that is due by now.
    pub async fn idle(&self, now: Time) {
        let mut waits = self.waits.subscribe();
        let later = |e: &Entry| e.due.is_some_and(|at| at > now);
        let idle = waits.wait_for(|_| self.entries.lock().unwrap().values().all(later));
        idle.await.unwrap();
    }
}
