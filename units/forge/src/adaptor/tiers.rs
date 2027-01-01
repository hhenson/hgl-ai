//! The `tier-N` label of a task's pull request, by the coordinator's applied
//! decision (#3382). The decision is saved first, so a forge that is away holds
//! back no other event, and one worker writes the labels. It only adds one: the
//! highest on the pull request governs, so nothing here lowers a tier.
use super::{
    ForgejoForge, Ingress,
    due::{Due, Job, Trouble},
    figures::Source,
    missed::{Missed, Scan, Which},
    ready,
};
use crate::{
    MAX_JSON,
    fact::{digest, exact_commit},
    http::{Method, Request},
    sha_at,
};
use hgl_ai_kit::{Check, Handled, Hub, HubError, Message};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

pub(super) const SUBJECT: &str = "evt.coordinator.decision";
const PREFIX: &str = "doc.forge.tier.";
/// How far the decisions in EVT are saved: a start reads on from there.
const THROUGH: &str = "doc.forge.tiers";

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

/// What is not settled, by document. A start finds it in the documents again.
pub(super) struct Tiers {
    pub(in crate::adaptor) figures: Source<Figures>,
    due: Due,
    missed: Missed,
}

impl Tiers {
    pub fn new(figures: Figures, file: Option<PathBuf>) -> Self {
        Self {
            figures: Source::new(figures, file, |cfg| cfg.tier.valid()),
            due: Due::new("no tier label"),
            missed: Missed::new(
                SUBJECT,
                THROUGH,
                "a pull request with a tier decision among them may have no tier label",
            ),
        }
    }

    /// How far the read of EVT is, while one runs.
    pub fn reading(&self) -> Option<String> {
        self.missed.reading()
    }

    pub fn check(&self) -> Check {
        let (Figures { retry_s }, wrong) = self.figures.now();
        let figures = format!("retry_s {retry_s}");
        let gone = self.missed.gone();
        let told = gone.as_ref().map(|gone| format!("; {gone}"));
        let told = told.unwrap_or_default();
        match (self.due.trouble(), wrong) {
            (None, None) if gone.is_none() => Check::ok("tier", figures),
            (None, None) => Check::warn(
                "tier",
                format!("{figures}{told}"),
                "set by hand a tier label that the lander waits for; the next start clears this",
            ),
            (Some(((pr, why), more)), _) => Check::warn(
                "tier",
                format!("{figures}; {pr} has no tier label: {why}; {more} more{told}"),
                "define tier-1, tier-2 and tier-3 in the repository and let the forge token set labels, \
                 or set the label by hand",
            ),
            (None, Some(why)) => Check::warn(
                "tier",
                format!("{figures}, as last read: {why}{told}"),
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
    match take(ingress, hub, &wanted, None).await {
        Ok(()) => {
            ingress.tiers.missed.passed(hub, &msg.place).await;
            Handled::Done
        }
        Err(_) => Handled::Stuck("could not save the tier decision".into()),
    }
}

async fn take(
    ingress: &Ingress,
    hub: &dyn Hub,
    wanted: &Wanted,
    scan: Option<&mut Scan<'_>>,
) -> Result<(), HubError> {
    // Without a row here the repository is another's to write, as for a Ready.
    if ready::ours(ingress, &wanted.repo).is_some() && save(hub, wanted).await? {
        let key = wanted.key();
        Scan::renew(scan, hub, &key).await?;
        ingress.tiers.due.add(key, hub.clock().now());
    }
    Ok(())
}

// Whether there is something to do. A decision that comes again, or after a
// newer one, changes nothing.
async fn save(hub: &dyn Hub, wanted: &Wanted) -> Result<bool, HubError> {
    let key = wanted.key();
    loop {
        let written = match hub.doc_get(&key).await? {
            None => {
                super::recovery::mark(hub, &key).await?;
                hub.doc_create(&key, json!(wanted)).await
            }
            Some(doc) => {
                let saved = serde_json::from_value::<Wanted>(doc.value).ok();
                if let Some(saved) = saved.filter(|saved| saved.at >= wanted.at) {
                    return Ok(!saved.settled);
                }
                super::recovery::mark(hub, &key).await?;
                hub.doc_update(&key, json!(wanted), doc.revision).await
            }
        };
        match written {
            Ok(_) => return Ok(true),
            // Another adaptor that starts, or the worker, wrote it meanwhile: look again.
            Err(HubError::Conflict { .. }) => (),
            Err(error) => return Err(error),
        }
    }
}

/// Before the first event: what a stop left, and each decision in EVT since the last
/// one that was saved. The consumer does not give one that it passed before this kind
/// was among its filters (#3469).
pub(super) async fn load(ingress: &Ingress) -> crate::Result<()> {
    catch_up(ingress, Which::All).await?;
    let hub = ingress.hub.as_ref();
    for doc in ingress.unfinished(PREFIX).await? {
        ingress.tiers.due.add(doc.name, hub.clock().now());
    }
    Ok(())
}

/// Save each tier decision in EVT since the last one that was saved.
pub(super) async fn catch_up(ingress: &Ingress, which: Which) -> crate::Result<()> {
    let hub = &super::later::ServiceHub::startup(ingress);
    let unread = |error: hgl_ai_kit::HubError| {
        hub.failure(format!(
            "save tiers recovery progress: {}",
            hgl_ai_kit::redact::redact(&error.to_string())
        ))
    };
    let scan = ingress.tiers.missed.scan(ingress, which).await?;
    let Some(mut scan) = scan else {
        return Ok(());
    };
    while let Some(msg) = scan.next().await? {
        // One that is not valid is refused when it is delivered.
        if let Ok(Some(wanted)) = wanted(&msg) {
            take(ingress, hub, &wanted, Some(&mut scan))
                .await
                .map_err(unread)?;
        }
    }
    scan.finish().await.map_err(unread)
}

struct Label<'a>(&'a Ingress);

#[async_trait::async_trait]
impl Job for Label<'_> {
    fn retry_s(&self) -> u32 {
        self.0.tiers.figures.now().0.retry_s
    }

    async fn attempt(&self, key: &str) -> Result<(), Trouble> {
        attempt(self.0, key).await
    }
}

pub(super) async fn work(ingress: Arc<Ingress>) {
    let clock = ingress.hub.clock();
    ingress.tiers.due.work(&*clock, &Label(&ingress)).await;
}

async fn attempt(ingress: &Ingress, key: &str) -> Result<(), Trouble> {
    const HUB: &str = "the hub could not be read or written";
    let hub = ingress.hub.as_ref();
    let failed = |_| (key.to_owned(), HUB.to_owned());
    let ticket = super::recovery::ticket(hub, key).await.map_err(failed)?;
    let Some(doc) = hub.doc_get(key).await.map_err(failed)? else {
        return Ok(());
    };
    let Ok(mut wanted) = serde_json::from_value::<Wanted>(doc.value) else {
        return Err((key.to_owned(), "its document is not readable".into()));
    };
    if wanted.settled {
        // A writer may have marked the next decision before updating this
        // document. Only startup can prune a previously settled marker.
        return Ok(());
    }
    let failed = |why: String| (wanted.name(), why);
    // The row can have left the settings since.
    if let Some((repo, _)) = ready::ours(ingress, &wanted.repo) {
        let bound = ready::is_bound(hub, repo, wanted.pr, wanted.issue).await;
        if bound.map_err(|_| failed(HUB.into()))? {
            label(repo, &wanted).await.map_err(failed)?;
            ingress.changed(&wanted.repo, wanted.pr);
        } else {
            tracing::warn!(pr=%wanted.name(), "a tier decision for a pull request that is not the task's");
        }
    }
    wanted.settled = true;
    match hub.doc_update(key, json!(wanted), doc.revision).await {
        // A newer decision, which made itself due.
        Ok(_) => {
            super::recovery::clear(hub, key, ticket).await;
            Ok(())
        }
        Err(HubError::Conflict { .. }) => Ok(()),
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
    pub async fn idle(&self, now: hgl_ai_kit::Time) {
        self.due.idle(now).await;
    }
}
