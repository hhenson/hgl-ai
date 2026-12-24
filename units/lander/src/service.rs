//! The landing service: take the ask, stage the merge, get its gate, judge it
//! on the evidence so far, push once and state the outcome. A restart settles
//! an outstanding push before anything else (v2: crates/gh/src/land/service.rs).
use crate::{
    builds::{Change, is_service},
    closing,
    count::Counted,
    evidence::{Target, complete_originals},
    follow,
    git::{GitWorkspace, full_head},
    history::{History, Remade, View, is_fact},
    hygiene,
    journal::{Asked, Gate, GateUnit, Journal, Merged, Overridden, Stuck, Works},
    landing::{MAIN, Remotes, Staged, pull_ref},
    loss::{self, Lost},
    overrides::Aside,
    plan::{self, State, Told},
    queue::{LandAsk, NotNow, Withdrawal, public_key},
    redact::redact,
    required::{self, Source},
    risk, schema,
    settings::{Figures, Live, Settings, seconds},
    standing::{End, Standing, Unmet, blocked, of_target, on, refused},
    visits::{self, Visits},
};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use futures::{StreamExt, future::LocalBoxFuture, future::join_all, stream::FuturesUnordered};
use hgl_ai_kit::{
    Answer, Changed, Ctx, Draft, EventStep, Handled, Hub, HubError, LeaseError, Message, Override,
    Place, Reply, Running, Service, State as Said, Time, Unit, WayOutcome, hub, way::Check,
};
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use tokio::sync::{Mutex, Notify, mpsc, watch};

/// The two Git ends of a repository. The test tier plays the forge. On any
/// forge a landing needs the receiver's answer (#2962).
#[async_trait]
pub trait Site: Send + Sync {
    /// `held` is what this gave before. `None`: it still fits.
    async fn remotes(
        &self,
        repo: &str,
        s: &Settings,
        held: Option<&Remotes>,
    ) -> Result<Option<Remotes>>;
}

/// The hosts that the settings name.
pub struct Hosts;

#[async_trait]
impl Site for Hosts {
    async fn remotes(
        &self,
        repo: &str,
        s: &Settings,
        held: Option<&Remotes>,
    ) -> Result<Option<Remotes>> {
        let (forge, mirror) = (s.forge.endpoint(repo)?, s.mirror.endpoint(repo)?);
        match held {
            Some(r) if r.forge == forge && r.mirror == mirror => Ok(None),
            _ => Remotes::new(forge, mirror).await.map(Some),
        }
    }
}

#[derive(Default)]
struct Slot {
    journal: Option<Journal>,
    /// The lease keeps the length it was taken with.
    lease_seconds: u32,
    /// The mark moved since the lease was taken.
    fenced: bool,
}

struct Repo {
    slot: Mutex<Slot>,
    news: watch::Sender<u64>,
    /// The facts delivered during an attempt. `None`: there is none.
    heard: std::sync::Mutex<Option<Vec<Message>>>,
}

/// What one repository's loop keeps between its rounds. All of it can be
/// lost: the journal, the queue and the events hold what a landing needs.
struct Lane {
    repo: String,
    remotes: Option<Remotes>,
    mark: Option<String>,
    asked: plan::Asked,
    /// The last status of each ask.
    told: BTreeMap<String, Value>,
    /// Loaded again after an error.
    visits: Option<Visits>,
    /// Why the last attempt of an ask had no proof of the risk.
    unproven: BTreeMap<String, String>,
    /// Why the last attempt let none of this round start.
    stuck: Option<String>,
    /// Who brought the owner's word for an ask, and its thread.
    words: BTreeMap<String, String>,
    /// The last settings that could be read serve the repository.
    served: bool,
}

impl Lane {
    fn new(repo: String) -> Self {
        Self {
            repo,
            remotes: None,
            mark: None,
            asked: BTreeMap::new(),
            told: BTreeMap::new(),
            visits: None,
            unproven: BTreeMap::new(),
            stuck: None,
            words: BTreeMap::new(),
            served: false,
        }
    }
}

/// Line 1 until the forge has read the risk again for the attempt.
const UNPROVEN: &str = "the forge is to read the risk again for the landing";
/// Line 1 while no attempt can start. The health check has the reason.
const UNFENCED: &str = "the forge holds no unused mark, so no attempt can start";

#[derive(Default)]
struct Judged {
    standing: Standing,
    main: Option<String>,
    /// All that the change has to prove, the changed target first.
    targets: Vec<GateUnit>,
    staged: Option<Staged>,
    /// The paths that the change can have.
    scope: Vec<String>,
    /// The owner's rows that chose the unit.
    rows: Value,
    work: Works,
    /// Gate requests still to send, one for each target and platform.
    open: Vec<Draft>,
    /// Why the builder did not take the last one, while the next is not due.
    held: Option<String>,
    /// A build is to be asked for or under way. A gate that cannot be
    /// planned is neither, and leaves the turn to a later ask.
    gating: bool,
}

impl Judged {
    fn status(&self, ask: &LandAsk, place: (usize, usize)) -> Result<Value> {
        let main = self.main.as_deref();
        let body = self.standing.status(ask, main, &self.targets, place);
        ensure!(
            schema::accepts("evt.lander.status.v1", &body),
            "invalid land status"
        );
        Ok(body)
    }

    /// The status of an override, which has no place in the queue.
    fn set_aside(&mut self, ask: &LandAsk, by: &str) -> Result<Value> {
        self.standing.aside = Some(format!("override {} by {by}", ask.request));
        let mut body = self.status(ask, (1, 1))?;
        body.as_object_mut().context("no status")?.remove("queue");
        Ok(body)
    }

    fn unproven(&mut self, ask: &LandAsk, place: (usize, usize), why: &str) -> Result<Value> {
        self.standing.replace(1, on(1, why));
        self.status(ask, place)
    }
}

/// What a judgement of an ask gave, with what it was made of.
struct Look {
    judged: Judged,
    view: View,
    /// `Err`: why the forge cannot check a landing.
    asked: Result<Asked, String>,
}

enum Next {
    Waits,
    /// Something changed: look at the whole queue again.
    Again,
}

/// An `override merge` on its way from the kit's service to [Lander::work].
struct Merging {
    req: Message,
    ov: Override,
    /// Dropped when the try ends, also where [Lander::work] is dropped with it.
    trying: Arc<()>,
}

pub struct Lander {
    hub: Arc<dyn Hub>,
    site: Box<dyn Site>,
    settings: Live,
    holder: String,
    history: Mutex<History>,
    /// EVT was made again. The next start begins a copy of the new one.
    remade: Notify,
    repos: std::sync::Mutex<BTreeMap<String, Arc<Repo>>>,
    trouble: std::sync::Mutex<BTreeMap<String, String>>,
    /// The leases held, each with its length in seconds.
    leases: std::sync::Mutex<BTreeMap<String, u32>>,
    /// The newest EVT place known to be the lander's own, from this run. The
    /// kit cannot read the tail yet (#2649).
    tail: AtomicU64,
    /// The first landing attempts of each repository.
    counted: std::sync::Mutex<BTreeMap<String, Counted>>,
    started: Time,
    merging: mpsc::UnboundedSender<Merging>,
    merges: Mutex<mpsc::UnboundedReceiver<Merging>>,
    /// The overrides handed over whose try has not ended.
    trying: std::sync::Mutex<BTreeMap<String, Weak<()>>>,
}

struct Front(Arc<Lander>);

fn landing_file(s: &Settings) -> Result<Value> {
    let text = std::fs::read_to_string(&s.landing).context("cannot read landing settings")?;
    let file = toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid landing TOML"))?;
    ensure!(
        schema::accepts("file.lander.landing.v1", &file),
        "invalid landing settings"
    );
    Ok(file)
}

/// The landing settings, if they let this sender override in this repository.
fn may_override(s: &Settings, req: &Message, ov: &Override) -> Result<Value> {
    let file = landing_file(s)?;
    ensure!(
        file["landing"]["overriders"]
            .as_array()
            .is_some_and(|a| a.iter().any(|who| *who == req.env.sender)),
        "the landing settings do not name this sender as one that may override"
    );
    ensure!(
        schema::accepts("override.lander.v1", &req.body),
        "invalid override request"
    );
    let repo = ov.item.repo.as_deref().context("missing repository")?;
    ensure!(!follow::is_followed(&file, repo), follow::REFUSED);
    Ok(file)
}

/// The settings that `override merge` needs beside that.
fn may_merge(s: &Settings, req: &Message, ov: &Override) -> Result<Value> {
    let file = may_override(s, req, ov)?;
    let repo = ov.item.repo.as_deref().context("missing repository")?;
    ensure!(
        file["github"]["gate"].get(repo).is_some(),
        "no landing settings for this repository"
    );
    ensure!(!ov.reason.trim().is_empty(), "the override gives no reason");
    Ok(file)
}

fn ended(merged: Merged) -> WayOutcome {
    match merged {
        Merged::Landed { set_aside, after } => WayOutcome::Done(Changed {
            set_aside,
            after: Some(after),
            ..Default::default()
        }),
        Merged::Refused(why) => WayOutcome::Refused(why),
    }
}

fn lease_lost(e: &anyhow::Error) -> bool {
    e.is::<LeaseError>() || e.is::<HubError>()
}

/// A fault of this lander. It says nothing of the change, so the refusal is
/// marked, and the asker asks again under a new id (#3407): the hub keeps the
/// answer to this one.
fn not_now(e: &anyhow::Error) -> bool {
    lease_lost(e) || e.is::<NotNow>()
}

fn no(e: &anyhow::Error) -> Reply {
    if !not_now(e) {
        return Reply::refused(redact(&e.to_string()));
    }
    let mut reply = Reply::refused(redact(&format!("{e:#}")));
    reply.value = Some(json!({"again": true}));
    reply
}

/// Only the coordinator asks by itself. Everybody else who can ask brings the
/// word of a person, and that is the way to admit a dropped head again.
const DROPPED: &str = "an operator dropped this head: only the owner or the operator can ask for \
                       it again, until it is pushed anew";

fn wrong_task(task: u64) -> String {
    format!("Forge binds this pull request to task {task}")
}

/// Settle an earlier push against git, and state it if it landed. `show` is
/// called before the second host can keep it waiting.
async fn settle(
    journal: &mut Journal,
    remotes: &Remotes,
    show: impl FnOnce(&Journal),
) -> Result<()> {
    if journal.recover(remotes).await?.is_some() {
        let finished = journal.finish(remotes).await;
        show(journal);
        journal.unstage(remotes).await;
        finished?;
    }
    Ok(())
}

impl Lander {
    pub async fn open(hub: Arc<dyn Hub>, site: Box<dyn Site>, settings: Live) -> Result<Arc<Self>> {
        ensure!(hub.identity() == "lander", "requires lander identity");
        let history = History::open(hub.clone()).await?;
        // It runs all the same: the health check says so too, and a push made
        // before can still be settled.
        if let Err(why) = crate::history::same_evt(hub.as_ref(), history.made()).await {
            tracing::error!(why = %redact(&why.to_string()), "evidence not confirmed");
        }
        let (merging, merges) = mpsc::unbounded_channel();
        Ok(Arc::new(Self {
            merging,
            merges: Mutex::new(merges),
            trying: Default::default(),
            history: Mutex::new(history),
            remade: Notify::new(),
            // Envelopes carry whole seconds.
            started: Time::from_timestamp(hub.clock().now().timestamp(), 0).context("no time")?,
            hub,
            site,
            settings,
            holder: hub::new_id(),
            repos: Default::default(),
            trouble: Default::default(),
            leases: Default::default(),
            tail: AtomicU64::new(0),
            counted: Default::default(),
        }))
    }

    /// Take the hub's requests and events. [Self::work] lands beside it.
    pub async fn start(self: &Arc<Self>, service: Service) -> hub::Result<Running> {
        service
            .consume(&["evt.>"])
            .ways(&["merge", "drop"])
            .start(Front(self.clone()))
            .await
    }

    pub async fn run(self: Arc<Self>, version: &str) -> Result<()> {
        let running = self
            .start(Service::new("lander", version, self.hub.clone()))
            .await?;
        tokio::select! {
            ended = running.join() => Ok(ended?),
            failed = self.work() => failed,
        }
    }

    fn now(&self) -> Time {
        self.hub.clock().now()
    }

    fn repo(&self, name: &str) -> Arc<Repo> {
        let mut repos = self.repos.lock().expect("repositories");
        let repo = repos.entry(name.to_owned()).or_insert_with(|| {
            Arc::new(Repo {
                slot: Default::default(),
                news: watch::Sender::new(0),
                heard: Default::default(),
            })
        });
        repo.clone()
    }

    /// Every loop that the message can concern looks at its queue again.
    fn poke(&self, repo: Option<&str>) {
        for (name, r) in self.repos.lock().expect("repositories").iter() {
            if repo.is_none_or(|repo| repo == name) {
                r.news.send_modify(|n| *n += 1);
            }
        }
    }

    fn note(&self, name: &str, why: Option<String>) {
        let mut trouble = self.trouble.lock().expect("trouble");
        match why {
            Some(why) => {
                let why = redact(&why);
                if trouble.get(name) != Some(&why) {
                    tracing::warn!(repo = name, %why, "landing deferred");
                }
                trouble.insert(name.into(), why);
            }
            None => {
                trouble.remove(name);
            }
        }
    }

    /// The journal under its lease. A lander that stopped without letting go
    /// is waited for once, to the end of its lease.
    async fn journal<'a>(
        &self,
        slot: &'a mut Slot,
        repo: &str,
        figures: &Figures,
    ) -> Result<&'a mut Journal> {
        if slot.journal.is_none() {
            slot.fenced = false;
            let ttl = seconds(figures.lease_seconds);
            let take = || Journal::acquire(self.hub.clone(), repo, &self.holder, ttl);
            let taken = match take().await {
                Err(e) if matches!(e.downcast_ref(), Some(LeaseError::Held { .. })) => {
                    if let Some(until) = Journal::held_until(self.hub.as_ref(), repo).await? {
                        tracing::info!(repo, "waiting for the previous lease");
                        self.hub.clock().until(until).await;
                    }
                    take().await?
                }
                taken => taken?,
            };
            self.show_count(repo, &taken);
            slot.journal = Some(taken);
            slot.lease_seconds = figures.lease_seconds;
            let mut leases = self.leases.lock().expect("leases");
            leases.insert(repo.into(), figures.lease_seconds);
        }
        let journal = slot.journal.as_mut().expect("journal");
        journal.count_first(figures.attempts_counted);
        Ok(journal)
    }

    fn show_count(&self, repo: &str, journal: &Journal) {
        let mut counted = self.counted.lock().expect("attempts");
        counted.insert(repo.into(), journal.counted().clone());
    }

    /// Give up this lease, so the next use reads the saved state again.
    async fn let_go(&self, repo: &str, slot: &mut Slot) {
        slot.fenced = false;
        self.leases.lock().expect("leases").remove(repo);
        if let Some(journal) = slot.journal.take()
            && let Err(e) = journal.release().await
        {
            tracing::warn!(why = %redact(&e.to_string()), "lease not released");
        }
    }

    async fn take_ask(&self, msg: &Message) -> Result<Reply> {
        let about = msg.env.about.as_ref().context("the ask names no target")?;
        let repo = about
            .repo
            .as_deref()
            .context("the ask names no repository")?;
        let pr = about.pr.context("the ask names no pull request")?;
        ensure!(
            about.head.as_deref().is_some_and(full_head),
            "the ask names no full head"
        );
        let intake = msg.accepted_at().context("the ask has no intake time")?;
        let s = self.settings.current();
        let landing = landing_file(&s).context(NotNow("the lander has no usable settings"))?;
        ensure!(
            landing["github"]["gate"].get(repo).is_some(),
            "no landing settings for this repository"
        );
        ensure!(!follow::is_followed(&landing, repo), follow::REFUSED);
        let (task, made) = {
            let mut history = self.history.lock().await;
            (history.task_of(repo, pr).await, history.made())
        };
        let task = task.context(NotNow("the lander cannot read its evidence"))?;
        if let Some(task) = task
            && task != about.issue.unwrap_or(pr)
        {
            anyhow::bail!("name the task of this pull request in about.issue: {task}");
        }
        let r = self.repo(repo);
        let mut slot = r.slot.lock().await;
        let mut tries = 0;
        loop {
            let journal = self.journal(&mut slot, repo, &s.figures).await;
            let journal = journal.context(NotNow("the lander cannot open its queue"))?;
            let result = async {
                // Sent before its sender knew of the drop (#3384).
                if msg.env.sender == "coordinator" && journal.taken(msg).await?.is_none() {
                    let head = about.head.as_deref().unwrap_or_default();
                    let task = about.issue.unwrap_or(pr);
                    if let Some(after) = journal.dropped_at(pr, task, head, made).await? {
                        let back = self.came_back((repo, pr, head), after).await?;
                        ensure!(back, DROPPED);
                    }
                }
                // One taken before Forge named the task cannot be judged. It
                // must not hold off the ask that names the right one.
                let asks = journal.queue().asks();
                let old = asks.iter().find(|a| a.pr == pr && !a.under_way).cloned();
                if let (Some(old), Some(task)) = (old, task)
                    && old.task() != task
                {
                    let end = End {
                        failure: "blocked",
                        kind: "BLOCKED",
                    };
                    let body = refused(&old, end, &wrong_task(task), None);
                    let ended = journal.refuse(&old, body).await;
                    ended.context(NotNow("the earlier ask is not ended yet"))?;
                }
                journal.enqueue(msg, intake).await
            }
            .await;
            // Saved, although its public view may be owed: the next round
            // publishes it. A refusal here would be about a queued ask.
            let e = match (journal.taken(msg).await, result) {
                (Ok(Some(entry)), _) => {
                    // The public view can lag, so the reply names the entry (#3389).
                    let queue = journal.queue();
                    let mut value = json!({"request":entry});
                    if let Some(i) = queue.asks().iter().position(|a| a.request == entry) {
                        value["place"] = json!(i + 1);
                        value["of"] = json!(queue.asks().len());
                    }
                    let mut reply = Reply::accepted();
                    reply.value = Some(value);
                    r.news.send_modify(|n| *n += 1);
                    return Ok(reply);
                }
                (Ok(None), Ok(())) => anyhow::bail!("no accepted ask"),
                (_, Err(e)) | (Err(e), Ok(())) => e,
            };
            if !lease_lost(&e) {
                return Err(e);
            }
            self.let_go(repo, &mut slot).await;
            if tries >= s.figures.lease_retries {
                return Err(e);
            }
            tries += 1;
        }
    }

    /// Whether the branch has left this head and come back since an EVT place.
    /// The asker can have read further than this lander has.
    async fn came_back(&self, change: (&str, u64, &str), after: u64) -> Result<bool> {
        let (mut facts, through) = {
            let mut history = self.history.lock().await;
            let facts = history.of_pull(change.0, change.1).await?;
            (facts, history.through())
        };
        let tail = self.hub.events_tail().await?;
        let pulls = ["evt.forge.pr".to_owned()];
        let mut at = Place::new(hub::EVENTS, through);
        loop {
            let step = self.hub.event_next(&pulls, &at, &tail).await?;
            let Some(place) = step.place() else { break };
            at = place.clone();
            if let EventStep::Event(m) = step {
                facts.push(*m);
            }
        }
        Ok(visits::came_back(facts.iter(), change, after))
    }

    async fn override_(&self, req: &Message, ov: &Override) -> Result<Changed> {
        ensure!(ov.way == "drop", "not a way of the lander");
        let s = self.settings.current();
        may_override(&s, req, ov)?;
        let repo = ov.item.repo.as_deref().context("missing repository")?;
        let aside = match Aside::of(&ov.item)? {
            Some(named) => Some((named, self.own_remotes(repo, &s).await?)),
            None => None,
        };
        let r = self.repo(repo);
        let mut slot = r.slot.lock().await;
        // The kit records this answer for good, so give it only once the
        // journal says whether the entry was dropped.
        let (ask, after) = loop {
            let tried = async {
                let journal = self.journal(&mut slot, repo, &s.figures).await?;
                let tail = self.hub.stream_state("evt.>").await?;
                let (by, item) = (&req.env.id, json!(ov.item));
                if let Some((named, remotes)) = &aside {
                    let done = journal.set_aside(by, &item, &tail, remotes, named);
                    return done.await.map(Some);
                }
                let dropped = journal.drop_ask(by, &item, &tail).await?;
                Ok(dropped.map(|(ask, action)| {
                    // An unsettled push is settled first: landed, or dropped.
                    let after = match action {
                        Withdrawal::Removed => Value::Null,
                        Withdrawal::Reconcile => json!({"dropping":ask.request}),
                    };
                    (ask, after)
                }))
            }
            .await;
            match tried {
                Ok(dropped) => break dropped.context("entry changed")?,
                Err(e) if lease_lost(&e) => {
                    self.note(repo, Some(format!("override {}: {e:#}", req.env.id)));
                    self.let_go(repo, &mut slot).await;
                    let figures = self.settings.current().figures;
                    let clock = self.hub.clock();
                    clock
                        .until(self.now() + seconds(figures.retry_seconds))
                        .await;
                }
                Err(e) => return Err(e),
            }
        };
        // The mark can have moved.
        slot.fenced &= aside.is_none();
        r.news.send_modify(|n| *n += 1);
        Ok(Changed {
            before: Some(json!(ask)),
            after: Some(after),
            ..Default::default()
        })
    }

    /// Remotes with a workspace of their own, beside the one of the loop.
    async fn own_remotes(&self, repo: &str, s: &Settings) -> Result<Remotes> {
        let remotes = self.site.remotes(repo, s, None).await?;
        let mut remotes = remotes.context("no Git remotes")?;
        let limit = std::time::Duration::from_secs(s.figures.git_seconds.into());
        remotes.ws.set_timeout(limit);
        Ok(remotes)
    }

    /// `override merge` (#4327): land the head that it names without the evidence.
    /// It takes the repository's slot, so it goes ahead of every ask that waits
    /// and only a merge under way comes first. This is one try. Its end is kept
    /// under the override's ID, where the kit's next ask finds it. One that keeps
    /// none is tried again then: until its push is settled, or, before any push,
    /// while its sender waits.
    async fn merge(&self, req: &Message, ov: &Override) {
        let id = &req.env.id;
        let Some(repo) = ov.item.repo.as_deref() else {
            return;
        };
        let s = self.settings.current();
        let remotes = self.own_remotes(repo, &s).await;
        // A new workspace reads the whole history once. Do that before the lease
        // is needed. An error shows again below.
        if let Ok(r) = &remotes {
            let read = r.ws.fetch_ref_history(&r.forge, MAIN, "refs/hgl/main");
            let _ = read.await;
        }
        let r = self.repo(repo);
        let mut slot = r.slot.lock().await;
        let tried = Box::pin(self.merge_now(req, ov, &s, remotes, &mut slot)).await;
        r.news.send_modify(|n| *n += 1);
        let why = match tried {
            Ok(Merged::Landed { .. }) => return,
            Ok(Merged::Refused(why)) => why,
            Err(e) => {
                self.note(repo, Some(format!("override {id}: {e:#}")));
                if lease_lost(&e) {
                    self.let_go(repo, &mut slot).await;
                    return;
                }
                // The next ask begins another try, and the one after has its end.
                let next = self.now() + seconds(s.figures.retry_seconds) * 2;
                if req.env.until.is_some_and(|until| next < until) {
                    return;
                }
                format!("{e:#}")
            }
        };
        // While its push is not settled it can have landed: that is no refusal.
        let Some(journal) = slot.journal.as_mut().filter(|j| !j.merging(id)) else {
            return;
        };
        if let Err(e) = journal.refuse_merge(id, redact(&why)).await {
            self.note(repo, Some(format!("override {id}: {e:#}")));
            if lease_lost(&e) {
                self.let_go(repo, &mut slot).await;
            }
        }
    }

    /// One try, under the repository's slot. An error is no end yet.
    async fn merge_now(
        &self,
        req: &Message,
        ov: &Override,
        s: &Settings,
        remotes: Result<Remotes>,
        slot: &mut Slot,
    ) -> Result<Merged> {
        let refuse = |why: String| Ok(Merged::Refused(why));
        let id = &req.env.id;
        let repo = ov.item.repo.as_deref().context("missing repository")?;
        // The mark moves below, so the loop needs another.
        slot.fenced = false;
        let journal = self.journal(slot, repo, &s.figures).await?;
        if let Some(merged) = journal.merged(id).await? {
            return Ok(merged);
        }
        // An unsettled push of a followed repository waits for the owner's line.
        let file = landing_file(s)?;
        ensure!(!follow::is_followed(&file, repo), follow::REFUSED);
        let mut remotes = remotes?;
        let show = |j: &Journal| self.show_count(repo, j);
        let settled = settle(journal, &remotes, show).await;
        settled.context("an earlier push is not settled")?;
        if let Some(merged) = journal.merged(id).await? {
            return Ok(merged);
        }
        // Its sender was told that the outcome is not known, and can ask again.
        if req.env.until.is_none_or(|until| until <= self.now()) {
            return refuse("it did not land while its sender waited".into());
        }
        // It is about another ask. That it cannot be stated holds up nothing.
        if let Err(e) = journal.state_refusal().await
            && lease_lost(&e)
        {
            return Err(e);
        }

        let pr = ov.item.pr.context("missing pull request")?;
        let head = ov.item.head.as_deref().context("missing head")?;
        let main = remotes.ws.remote_ref(&remotes.forge, MAIN).await?;
        let main = main.context("main is absent")?;
        match remotes.ws.remote_ref(&remotes.forge, &pull_ref(pr)).await? {
            Some(now) if now == head => {}
            Some(now) => return refuse(format!("the pull request head moved to {now}")),
            None => return refuse(format!("the forge has no pull request {pr}")),
        }
        let staged = match remotes.stage(pr, &main, head, self.now()).await {
            Err(e) if e.is::<Unmet>() => return refuse(e.to_string()),
            staged => staged?,
        };
        // It names the visit to which the receiver holds the push.
        let answer = remotes.ask(Some((pr, &[]))).await?;
        let source = answer.source.as_ref();
        let source = source.context("the receiver named no source")?;
        if source.head != head {
            return refuse(format!("the source branch moved to {}", source.head));
        }
        let mark = remotes.advance_mark().await?;

        // For the record alone: without it the landing names no task.
        let task = self.history.lock().await.task_of(repo, pr).await;
        let task = task.unwrap_or_default().or_else(|| {
            let mut asks = journal.queue().asks().iter();
            asks.find(|a| a.pr == pr && a.head == head)
                .and_then(|a| a.issue)
        });
        let asked_at = req.accepted_at().unwrap_or(req.env.time).timestamp();
        let ask = LandAsk {
            repo: repo.into(),
            pr,
            issue: task.filter(|task| *task != pr),
            head: head.into(),
            asked_at: Time::from_timestamp(asked_at, 0).context("no time")?,
            request: id.clone(),
            revision: 1,
            under_way: true,
        };
        let paths = follow::paths(&remotes.ws, &staged.main, &staged.merge).await?;
        let touched = required::touched(&remotes.ws, &file, repo, &staged.merge, &paths);
        let mut units = touched.await?;
        units.retain(|unit| {
            let named = follow::can_name(unit);
            if !named {
                tracing::warn!(repo, pr, unit = %unit.unit, "a unit of a merge cannot be named");
            }
            named
        });

        journal.refresh().await?;
        let stands = self.as_it_stands(s, &ask, remotes, &staged, &mark, journal);
        let (mut judged, held) = stands.await?;
        remotes = held;
        judged.targets = units.clone();
        journal.refresh().await?;
        let body = judged.set_aside(&ask, &req.env.sender)?;
        self.tell(&ask, &body).await?;
        let overridden = Overridden {
            request: id.clone(),
            by: req.env.sender.clone(),
            // The landed event has one line. The override's own record has it whole.
            reason: ov.reason.split_whitespace().collect::<Vec<_>>().join(" "),
            unmet: judged.standing.unmet(),
            units,
        };
        let allowed = || may_merge(&self.settings.current(), req, ov).map(drop);
        let sent = journal
            .merge(&remotes, staged, mark, &answer, ask, overridden, allowed)
            .await;
        // Also after an error: only `main` says whether it landed.
        settle(journal, &remotes, show).await?;
        match journal.merged(id).await? {
            Some(merged) => Ok(merged),
            None => {
                sent?;
                anyhow::bail!("the push did not land")
            }
        }
    }

    /// Each prerequisite of an override as it stands, for the record. Nothing here
    /// can keep the override from landing: what fails or hangs in the judging is
    /// itself what did not hold. The remotes come back, or new ones where a
    /// judgement that was cut short can have left a lock in the workspace. Those
    /// read the whole history again, so the lease is refreshed meanwhile.
    async fn as_it_stands(
        &self,
        s: &Settings,
        ask: &LandAsk,
        remotes: Remotes,
        staged: &Staged,
        mark: &str,
        journal: &mut Journal,
    ) -> Result<(Judged, Remotes)> {
        let mut lane = Lane::new(ask.repo.clone());
        lane.remotes = Some(remotes);
        lane.mark = Some(mark.into());
        let share = (s.figures.lease_seconds / s.figures.lease_refreshes).max(1);
        let until = self.now() + seconds(share);
        let clock = self.hub.clock();
        let looked = tokio::select! {
            biased;
            looked = Box::pin(self.look(&mut lane, s, ask)) => Some(looked),
            () = clock.until(until) => None,
        };
        let remotes = match (&looked, lane.remotes.take()) {
            (Some(_), Some(remotes)) => remotes,
            _ => {
                // The judging took up to a share of the lease.
                journal.refresh().await?;
                let mut restaged = Box::pin(async {
                    let remotes = self.own_remotes(&ask.repo, s).await?;
                    let main = &staged.main;
                    let again = remotes.stage(ask.pr, main, &ask.head, self.now()).await?;
                    ensure!(again == *staged, "the staged merge changed");
                    anyhow::Ok(remotes)
                });
                loop {
                    let next = self.now() + seconds(share);
                    tokio::select! {
                        biased;
                        remotes = &mut restaged => break remotes?,
                        () = clock.until(next) => journal.refresh().await?,
                    }
                }
            }
        };
        let why = match looked {
            Some(Ok(look)) => return Ok((look.judged, remotes)),
            Some(Err(e)) => format!("not judged: {e:#}"),
            None => "not judged in time".into(),
        };
        let mut judged = Judged {
            main: Some(staged.main.clone()),
            ..Default::default()
        };
        judged.standing.replace(1, on(1, why));
        Ok((judged, remotes))
    }

    /// The repositories with a loop: those of the landing settings, served or
    /// followed, and any whose journal can still owe a settlement.
    async fn served(&self, s: &Settings) -> Result<BTreeSet<String>> {
        let mut names: BTreeSet<String> = landing_file(s)?["github"]["gate"]
            .as_object()
            .into_iter()
            .flat_map(|gates| gates.keys().cloned())
            .collect();
        let prefix = public_key("x")?;
        let prefix = prefix.strip_suffix('x').expect("prefix");
        for key in self.hub.doc_keys(prefix).await? {
            let token = key.strip_prefix(prefix).context("wrong queue key")?;
            names.insert(hub::read_key_token(token).map_err(anyhow::Error::msg)?);
        }
        Ok(names)
    }

    /// It ends only with an error, as where EVT was made again: this run holds
    /// places of the old one in many hands. The two are polled side by side: a
    /// loop can be next in line for the history that the watch waits for.
    pub async fn work(&self) -> Result<()> {
        tokio::select! {
            biased;
            ended = self.watch_evt() => ended,
            ended = self.serve() => ended,
            ended = self.merge_each() => ended,
        }
    }

    /// Run each `override merge` beside the landing loops, which judge for longer
    /// than an override should wait. The slot of its repository keeps them apart,
    /// and one repository's override waits for no other's.
    async fn merge_each(&self) -> Result<()> {
        let mut merges = self.merges.lock().await;
        let mut tries = FuturesUnordered::new();
        loop {
            tokio::select! {
                next = merges.recv() => {
                    let Merging { req, ov, trying } = next.context("the overrides ended")?;
                    tries.push(Box::pin(async move {
                        self.merge(&req, &ov).await;
                        drop(trying);
                    }));
                }
                Some(()) = tries.next() => {}
            }
        }
    }

    /// Have [Self::work] try an `override merge` that is allowed, and do not wait
    /// for it: the kit takes no other request or event before this returns.
    /// `None`, not yet: the kit asks again, and then has the end that was kept.
    async fn hand_over(&self, req: &Message, ov: &Override) -> Option<WayOutcome> {
        let Some(repo) = ov.item.repo.as_deref() else {
            return Some(WayOutcome::Refused("missing repository".into()));
        };
        let id = &req.env.id;
        // Before the read: a try that ends after it is not begun again.
        let tried = {
            let mut trying = self.trying.lock().expect("overrides");
            trying.retain(|_, t| t.strong_count() > 0);
            trying.contains_key(id)
        };
        let hub = self.hub.as_ref();
        let stands = async {
            let end = Journal::merge_ended(hub, id).await?;
            // One that has pushed is settled and answered, whoever may override by now.
            let began = end.is_none() && !tried && Journal::merge_began(hub, repo, id).await?;
            anyhow::Ok((end, began))
        };
        match stands.await {
            Ok((Some(end), _)) => return Some(ended(end)),
            Ok(_) if tried => return None,
            Ok((None, true)) => {}
            Ok((None, false)) => {
                if let Err(e) = may_merge(&self.settings.current(), req, ov) {
                    return Some(WayOutcome::Refused(redact(&e.to_string())));
                }
            }
            Err(e) => {
                self.note(repo, Some(format!("override {id}: {e:#}")));
                return None;
            }
        }
        let trying = Arc::new(());
        let handed = Arc::downgrade(&trying);
        let mut all = self.trying.lock().expect("overrides");
        all.insert(id.clone(), handed);
        let (req, ov) = (req.clone(), ov.clone());
        let _ = self.merging.send(Merging { req, ov, trying });
        None
    }

    /// Ends once EVT was made again. What a start could not save of the
    /// bridge's stream is tried again here, before there is a loss.
    async fn watch_evt(&self) -> Result<()> {
        loop {
            if let Err(e) = self.same_evt().await
                && e.is::<Remade>()
            {
                return Err(e);
            }
            self.save_seats().await;
            let figures = self.settings.current().figures;
            let again = self.now() + seconds(figures.recheck_seconds);
            let clock = self.hub.clock();
            tokio::select! {
                () = self.remade.notified() => {}
                () = clock.until(again) => {}
            }
        }
    }

    async fn save_seats(&self) {
        let lacks = self.history.lock().await.lacks_seats();
        let Some(made) = lacks else { return };
        let Some(seats) = crate::history::seats(self.hub.as_ref(), made).await else {
            return;
        };
        if let Err(e) = self.history.lock().await.save_seats(seats).await {
            let why = redact(&e.to_string());
            tracing::warn!(%why, "the time of the seat documents is not saved");
        }
    }

    /// One loop for each repository.
    async fn serve(&self) -> Result<()> {
        let mut loops = FuturesUnordered::new();
        let mut known = BTreeSet::new();
        loop {
            let s = self.settings.current();
            match self.served(&s).await {
                Ok(names) => {
                    self.note("", None);
                    for name in names {
                        if known.insert(name.clone()) {
                            loops.push(Box::pin(self.keep(name)));
                        }
                    }
                }
                Err(e) => self.note("", Some(e.to_string())),
            }
            let again = self.now() + seconds(s.figures.recheck_seconds);
            let clock = self.hub.clock();
            tokio::select! {
                Some(()) = loops.next() => anyhow::bail!("a landing loop ended"),
                () = clock.until(again) => {}
            }
        }
    }

    async fn keep(&self, name: String) {
        let mut news = self.repo(&name).news.subscribe();
        let mut lane = Lane::new(name);
        loop {
            news.borrow_and_update();
            let figures = self.settings.current().figures;
            let (wait, why) = match self.round(&mut lane).await {
                Ok((true, _)) => continue,
                // Refresh the lease well inside its time.
                Ok((false, None)) => {
                    let most = (figures.lease_seconds / figures.lease_refreshes).max(1);
                    (figures.recheck_seconds.min(most), None)
                }
                Ok((false, why)) => (figures.retry_seconds, why),
                Err(e) => (figures.retry_seconds, Some(format!("{e:#}"))),
            };
            self.note(&lane.repo, why);
            let next = self.now() + seconds(wait);
            let clock = self.hub.clock();
            tokio::select! {
                changed = news.changed() => if changed.is_err() { return },
                () = clock.until(next) => {}
            }
        }
    }

    /// Look at every ask once. `true`: look again now. An ask that waits for
    /// evidence holds up no other. The first that lacks its gate alone gets
    /// one: a gate for a later ask would be on a `main` about to move.
    async fn round(&self, lane: &mut Lane) -> Result<(bool, Option<String>)> {
        let s = self.settings.current();
        let r = self.repo(&lane.repo);
        // An error leaves the workspace, with the history that it has fetched.
        let held = lane.remotes.as_ref();
        let new = self.site.remotes(&lane.repo, &s, held).await?;
        if let Some(new) = new {
            lane.remotes = Some(new);
            lane.mark = None;
        }
        let remotes = lane.remotes.as_mut().context("no Git remotes")?;
        remotes
            .ws
            .set_timeout(std::time::Duration::from_secs(s.figures.git_seconds.into()));
        let remotes = &*remotes;
        let file = landing_file(&s);
        // Unreadable settings do not say whose `main` it is. A repository that was
        // served stays so: no push gets past them, and an earlier one is settled.
        let followed = match &file {
            Ok(file) => follow::is_followed(file, &lane.repo),
            Err(_) => !lane.served,
        };
        if followed {
            let file = file?;
            lane.served = false;
            {
                let mut slot = r.slot.lock().await;
                if slot.journal.is_some() {
                    self.let_go(&lane.repo, &mut slot).await;
                }
            }
            // No question to the receiver and no mark either: both are pushes.
            Box::pin(follow::look(self.hub.as_ref(), remotes, &file, &lane.repo)).await?;
            return Ok((false, None));
        }
        if !lane.served {
            follow::end(self.hub.as_ref(), &lane.repo).await?;
            lane.served = true;
        }
        let mut trouble = None;
        lane.stuck = None;
        let asks = {
            let mut slot = r.slot.lock().await;
            // A changed lease length needs another lease.
            if slot.journal.is_some() && slot.lease_seconds != s.figures.lease_seconds {
                self.let_go(&lane.repo, &mut slot).await;
            }
            let journal = self.journal(&mut slot, &lane.repo, &s.figures).await?;
            let show = |j: &Journal| self.show_count(&lane.repo, j);
            let settled = match settle(journal, remotes, show).await {
                Ok(()) => journal.state_refusal().await,
                e => e,
            };
            self.show_count(&lane.repo, journal);
            let mut asks = journal.queue().asks().to_vec();
            let queue = journal.queue();
            let word = |a: &LandAsk| Some((a.request.clone(), queue.word(&a.request)?));
            lane.words = asks.iter().filter_map(word).collect();
            let refusing = journal.refusing().cloned();
            match settled {
                Ok(()) => {}
                // Its event cannot be stated. It is over all the same, and
                // holds up no other ask.
                Err(e) if refusing.is_some() && !lease_lost(&e) => {
                    asks.retain(|a| Some(a) != refusing.as_ref());
                    trouble = Some(format!("{e:#}"));
                }
                Err(mut e) => {
                    // A push that is not settled holds up every ask.
                    let waits = journal.outstanding() && !lease_lost(&e);
                    if waits {
                        if let Ok(now) = remotes.identity().await {
                            e = journal.stuck(&e, &now).into();
                        }
                        if let Err(untold) =
                            self.tell_all(&mut lane.told, &lane.words, &asks, &e).await
                        {
                            let why = redact(&untold.to_string());
                            tracing::warn!(repo = lane.repo, %why, "status not sent");
                        }
                    }
                    self.let_go(&lane.repo, &mut slot).await;
                    drop(slot);
                    // It can take long. A head pushed meanwhile is noted all the
                    // same, or its evidence would not count afterwards.
                    if waits
                        && let Err(unseen) = self.see(&mut lane.visits, &lane.repo, remotes).await
                    {
                        let why = redact(&format!("{unseen:#}"));
                        tracing::warn!(repo = lane.repo, %why, "visits not known");
                    }
                    return Err(e);
                }
            }
            // Before any new attempt: no push of an earlier holder can still
            // arrive. A forge without a receiver keeps its refs.
            if !asks.is_empty() && !(slot.fenced && lane.mark.is_some()) {
                match remotes.advance_mark().await {
                    Ok(mark) => {
                        lane.mark = Some(mark);
                        slot.fenced = true;
                    }
                    // No attempt without a fence: see `consider`.
                    Err(e) => {
                        lane.mark = None;
                        trouble.get_or_insert(format!("no new mark on the forge: {e:#}"));
                    }
                }
            }
            asks
        };
        let open = |request: &String| asks.iter().any(|a| a.request == *request);
        lane.told.retain(|request, _| open(request));
        lane.unproven.retain(|request, _| open(request));
        lane.asked.retain(|_, (request, _)| open(request));
        // As soon as a head is known: evidence counts only from here on.
        let unseen = self.see(&mut lane.visits, &lane.repo, remotes).await;
        let mut gating = false;
        for (i, ask) in asks.iter().enumerate() {
            let place = (i + 1, asks.len());
            self.keep_lease(&lane.repo, &r, &s).await?;
            match self.consider(lane, &r, &s, ask, place, &mut gating).await {
                Ok(Next::Waits) => {}
                Ok(Next::Again) => return Ok((true, None)),
                Err(e) => {
                    trouble.get_or_insert(format!("{}#{}: {e:#}", ask.repo, ask.pr));
                }
            }
        }
        Ok((false, trouble.or(unseen.err().map(|e| format!("{e:#}")))))
    }

    /// Asks that only wait can take longer than the lease, one after another.
    async fn keep_lease(&self, repo: &str, r: &Repo, s: &Settings) -> Result<()> {
        let mut slot = r.slot.lock().await;
        let slot = &mut *slot;
        let Some(journal) = slot.journal.as_mut() else {
            return Ok(());
        };
        let share = (slot.lease_seconds / s.figures.lease_refreshes).max(1);
        let left = journal.until() - self.now();
        if left > seconds(slot.lease_seconds.saturating_sub(share)) {
            return Ok(());
        }
        if let Err(e) = journal.refresh().await {
            self.let_go(repo, slot).await;
            return Err(e);
        }
        Ok(())
    }

    /// Ask the receiver for the visit of each head that Forge has told of
    /// since the last look.
    async fn see(&self, seen: &mut Option<Visits>, repo: &str, remotes: &Remotes) -> Result<()> {
        let known = self.visits(seen, repo).await?.pulls();
        let pulls = self.history.lock().await.told(repo, &known).await?;
        let known = self.visits(seen, repo).await?;
        if let Err(e) = known.forget(|pr| pulls.get(&pr) == Some(&None)).await {
            *seen = None;
            return Err(e);
        }
        let evt = known.evt().await?;
        let mut unseen = Ok(());
        let open = pulls.into_iter().filter_map(|(pr, told)| Some((pr, told?)));
        for (pr, told) in open {
            if self.visits(seen, repo).await?.knows(pr, told, &evt) {
                continue;
            }
            if let Err(e) = self.asked(seen, repo, remotes, (pr, &[]), told).await {
                // Without a receiver the others need no question.
                remotes.identity().await?;
                unseen = Err(e.context(format!("the visit of #{pr} is not known")));
            }
        }
        unseen
    }

    async fn visits<'a>(&self, seen: &'a mut Option<Visits>, repo: &str) -> Result<&'a mut Visits> {
        if seen.is_none() {
            *seen = Some(Visits::load(self.hub.clone(), repo).await?);
        }
        Ok(seen.as_mut().expect("visits"))
    }

    /// Ask the receiver about a pull request and these issues: the head of
    /// its source branch, and what an attempt binds. Ask before reading the
    /// evidence, so that the receiver refuses a later change.
    async fn asked(
        &self,
        seen: &mut Option<Visits>,
        repo: &str,
        remotes: &Remotes,
        about: (u64, &[u64]),
        told: u64,
    ) -> Result<(String, Asked)> {
        let answer = remotes.ask(Some(about)).await?;
        let source = answer.source.context("the receiver named no source")?;
        let known = self.visits(seen, repo).await?;
        let after = match known.note(about.0, &source.visit, told).await {
            Ok(after) => after,
            Err(e) => {
                *seen = None;
                return Err(e);
            }
        };
        let began = known.began(about.0).context("missing visit")?;
        let asked = Asked {
            receiver: answer.receiver,
            visit: source.visit,
            facts: source.facts,
            issues: about.1.to_vec(),
            after,
            began,
        };
        Ok((source.head, asked))
    }

    /// Read what there is about an ask, and judge it. No push and no request
    /// follows from this alone.
    async fn look(&self, lane: &mut Lane, s: &Settings, ask: &LandAsk) -> Result<Look> {
        self.same_evt().await?;
        let target = Target {
            repo: &ask.repo,
            issue: ask.task(),
            pr: ask.pr,
            head: &ask.head,
            main: "",
        };
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        // The task and the closing issues, whose labels and state count. The
        // receiver always covers the pull request itself.
        let full = s.full(&ask.repo);
        let (issues, own) = risk::issues(self.hub.as_ref(), &ask.repo, &full, ask.pr).await?;
        let named: Vec<_> = own.into_iter().collect();
        let asked = match self
            .asked(&mut lane.visits, &lane.repo, remotes, (ask.pr, &named), 0)
            .await
        {
            Ok((head, asked)) if head == ask.head => Ok(asked),
            Ok((head, _)) => Err(format!("the source branch is at {head}")),
            Err(e) => Err(format!("{e:#}")),
        };
        let lost = self.history.lock().await.lost();
        let turns = match lost {
            Some(lost) => {
                let turns = loss::turns(self.hub.as_ref(), &lost, &ask.repo, ask.task()).await?;
                Some((lost, turns))
            }
            None => None,
        };
        let (view, task) = {
            let mut history = self.history.lock().await;
            let view = history.view_past(target, issues, turns.as_ref()).await?;
            (view, history.task_of(&ask.repo, ask.pr).await?)
        };
        let said = asked.as_ref().map_err(String::as_str);
        let judged = self.judge(lane, s, ask, said, &view, task).await?;
        Ok(Look {
            judged,
            view,
            asked,
        })
    }

    async fn consider(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        ask: &LandAsk,
        place: (usize, usize),
        gating: &mut bool,
    ) -> Result<Next> {
        let look = self.look(lane, s, ask).await?;
        let (mut judged, mut view, asked) = (look.judged, look.view, look.asked);
        let asked = asked.as_ref().map_err(String::as_str);
        judged.standing.word = lane.words.get(&ask.request).cloned();
        let body = judged.status(ask, place)?;
        let end = judged.standing.end();
        let waits = end.is_none() && !judged.standing.holds();
        let news = lane.told.get(&ask.request) != Some(&body);
        let gates = waits && judged.gating && judged.standing.only_gate_open() && !*gating;
        *gating |= gates;
        let held = judged.held.take().filter(|_| gates);
        if waits && !news && !(gates && !judged.open.is_empty()) {
            return not_taken(held);
        }
        // Judging took a while. A drop or a newer ask can have come since.
        if !self.still(r, s, ask).await? {
            return Ok(Next::Again);
        }
        if waits {
            if news {
                self.tell(ask, &body).await?;
                lane.told.insert(ask.request.clone(), body);
            }
            return match gates {
                true => self.ask_gate(lane, s, ask, judged.open, held).await,
                false => Ok(Next::Waits),
            };
        }
        // The round has the trouble, and looks again after its wait.
        if end.is_none() && lane.mark.is_none() {
            // An earlier ask of this round can have used the mark up in vain.
            let why = lane.stuck.as_deref().unwrap_or(UNFENCED);
            let body = judged.unproven(ask, place, why)?;
            if lane.told.get(&ask.request) != Some(&body) {
                self.tell(ask, &body).await?;
                lane.told.insert(ask.request.clone(), body);
            }
            return Ok(Next::Waits);
        }
        // It is not ready before the forge has answered for this attempt.
        let said = match &end {
            Some(_) => body.clone(),
            None => {
                let why = lane.unproven.get(&ask.request);
                judged.unproven(ask, place, why.map_or(UNPROVEN, String::as_str))?
            }
        };
        // An end and a landing both rest on the whole record so far. The
        // place of this status fixes how far that is (#2649).
        let through = self.tell(ask, &said).await?;
        lane.told.insert(ask.request.clone(), said);
        if view.extend(self.hub.as_ref(), through).await? {
            // Saving that fact wakes this loop.
            return Ok(Next::Waits);
        }
        if let Some((end, why)) = end {
            let mut body = refused(ask, end, &why, judged.main.as_deref());
            let lacked = judged.standing.lacked();
            if !lacked.is_empty() {
                body["ids"] = json!(lacked);
            }
            ensure!(
                schema::accepts("evt.lander.refused.v1", &body),
                "invalid refusal"
            );
            return self.refuse(r, s, ask, body).await;
        }
        self.land(lane, r, s, ask, asked, &view, judged, body, place)
            .await
    }

    /// The copy of the events is of the EVT that the hub has now.
    async fn same_evt(&self) -> Result<()> {
        let made = self.history.lock().await.made();
        let same = crate::history::same_evt(self.hub.as_ref(), made).await;
        if same.as_ref().is_err_and(|e| e.is::<Remade>()) {
            self.remade.notify_one();
        }
        same
    }

    /// The place of the status bounds what a judgement rests on. In an EVT
    /// made again it would be a low one, with nothing left to read before it.
    async fn tell(&self, ask: &LandAsk, body: &Value) -> Result<u64> {
        let event = Draft::new("evt.lander.status", body.clone())
            .id(format!("status-{}", hub::new_id()))
            .about(ask.about());
        let place = self.hub.publish(event).await?.place.seq;
        self.same_evt().await?;
        self.tail.fetch_max(place, Ordering::Relaxed);
        Ok(place)
    }

    /// Each ask waits for the same reason, before any of it is judged.
    async fn tell_all(
        &self,
        told: &mut BTreeMap<String, Value>,
        words: &BTreeMap<String, String>,
        asks: &[LandAsk],
        why: &anyhow::Error,
    ) -> Result<()> {
        for (i, ask) in asks.iter().enumerate() {
            let place = (i + 1, asks.len());
            let mut judged = Judged::default();
            judged.standing.word = words.get(&ask.request).cloned();
            let body = judged.unproven(ask, place, &format!("{why:#}"))?;
            if told.get(&ask.request) != Some(&body) {
                self.tell(ask, &body).await?;
                told.insert(ask.request.clone(), body);
            }
        }
        Ok(())
    }

    /// Whether the entry stands under a lease that is still ours.
    async fn still(&self, r: &Repo, s: &Settings, ask: &LandAsk) -> Result<bool> {
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, &ask.repo, &s.figures).await?;
        if let Err(e) = journal.refresh().await {
            self.let_go(&ask.repo, &mut slot).await;
            return Err(e);
        }
        Ok(journal.queue().asks().contains(ask))
    }

    async fn refuse(&self, r: &Repo, s: &Settings, ask: &LandAsk, body: Value) -> Result<Next> {
        let mut slot = r.slot.lock().await;
        let journal = self.journal(&mut slot, &ask.repo, &s.figures).await?;
        if !journal.queue().asks().contains(ask) {
            return Ok(Next::Again);
        }
        if let Err(e) = journal.refuse(ask, body).await {
            self.let_go(&ask.repo, &mut slot).await;
            return Err(e);
        }
        Ok(Next::Again)
    }

    /// Read git, the settings, the evidence and the gate. It writes only the
    /// staged merge on the second host.
    async fn judge(
        &self,
        lane: &Lane,
        s: &Settings,
        ask: &LandAsk,
        asked: Result<&Asked, &str>,
        view: &View,
        task: Option<u64>,
    ) -> Result<Judged> {
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let (ws, forge) = (&remotes.ws, &remotes.forge);
        let main = ws.remote_ref(forge, MAIN).await;
        // What the record alone ends needs nothing of git: the pull ref of a
        // closed change can be gone, and its merge need not stage.
        if let Some(over) = over(ask, view, task) {
            let mut j = Judged {
                main: main.ok().flatten(),
                ..Default::default()
            };
            j.standing.take::<()>(1, Err(over));
            return Ok(j);
        }
        let main = main?.context("main is absent")?;
        let head = ws.remote_ref(forge, &pull_ref(ask.pr)).await?;
        let mut j = Judged {
            main: Some(main.clone()),
            ..Default::default()
        };
        if head.as_ref() != Some(&ask.head) {
            let e = match head {
                Some(head) => blocked(format!("the pull request head moved to {head}")),
                None => anyhow::anyhow!("missing pull request head ref"),
            };
            j.standing.take::<()>(1, Err(e));
            return Ok(j);
        }
        let staged = match remotes.stage(ask.pr, &main, &ask.head, self.now()).await {
            Ok(staged) => staged,
            Err(e) if e.is::<Unmet>() => {
                j.standing.take::<()>(6, Err(e));
                return Ok(j);
            }
            Err(e) => return Err(e),
        };
        // The push brings these commits to `main`, and the forge acts on their
        // closing keywords then.
        let commits = ws.commit_messages(&main, &ask.head).await?;
        let closes = closing::check(&s.full(&ask.repo), ask.task(), &commits);
        if closes.is_err() {
            j.standing.take(1, closes);
            return Ok(j);
        }
        let clean = hygiene::check(ws, &staged).await?;
        if clean.is_err() {
            j.standing.take(1, clean);
            return Ok(j);
        }
        if let Some(why) = &view.unproved {
            j.standing.take::<()>(1, Err(on(1, why.as_str())));
            return Ok(j);
        }
        let target = Target {
            repo: &ask.repo,
            issue: ask.task(),
            pr: ask.pr,
            head: &ask.head,
            main: &main,
        };
        let paths = remotes.landing_paths(target, &staged.merge).await?;
        let chosen = match landing_file(s) {
            Ok(file) => choose(ws, &ask.repo, &file, &paths, [&main, &staged.merge])
                .await?
                .map(|unit| (unit, file)),
            Err(e) => Err(on(5, e.to_string())),
        };
        let Some((unit, file)) = j.standing.take(1, chosen) else {
            return Ok(j);
        };
        j.rows = plan::rows(&file, &ask.repo).clone();
        j.scope = plan::scope(&unit, &j.rows);
        let source = Source {
            ws,
            file: &file,
            repo: &ask.repo,
            staged: &staged,
            checks: s.checks.as_deref(),
        };
        let gate = match Box::pin(source.targets(&unit)).await {
            Ok(targets) => {
                j.targets = targets;
                self.gate(lane, ask, asked, view, &staged, &mut j).await
            }
            Err(e) => Err(e),
        };
        let scope: Vec<_> = j.scope.iter().map(String::as_str).collect();
        let judge = Gate {
            asked,
            events: &view.events,
            passed: &view.passed,
            settings: &s.landing,
            scope: &scope,
            full_repo: &s.full(&ask.repo),
            issues: &view.issues,
            risk_wait: seconds(s.figures.risk_seconds),
            hold_labels: &|| s.hold_labels.clone(),
            limits: s.figures.review(),
            unit: &unit,
            rows: Some(&j.rows),
            checks: s.checks.as_deref(),
            work: &j.work,
            revoked: &|_, _| false,
            news: &|| false,
            held: &|| Box::pin(async { Ok(()) }),
        };
        j.standing = judge
            .standing(
                self.hub.as_ref(),
                remotes,
                ask,
                &staged,
                lane.mark.as_deref(),
            )
            .await;
        if let Err(e) = gate {
            j.standing.replace(5, e);
        }
        j.staged = Some(staged);
        Ok(j)
    }

    /// The pass of each target on each platform into `work`, and what is still
    /// to ask for.
    async fn gate(
        &self,
        lane: &Lane,
        ask: &LandAsk,
        asked: Result<&Asked, &str>,
        view: &View,
        staged: &Staged,
        j: &mut Judged,
    ) -> Result<()> {
        let targets = j.targets.clone();
        let changed = targets.first().context("missing gate target")?;
        let target = Target {
            repo: &ask.repo,
            issue: ask.task(),
            pr: ask.pr,
            head: &ask.head,
            main: &staged.main,
        };
        let originals =
            complete_originals(&view.events, &view.passed).map_err(anyhow::Error::msg)?;
        let after = crate::tier::from_originals(target, &originals)?.after;
        let after = after.max(asked.map_or(0, |a| a.after));
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let files: Vec<_> = targets
            .iter()
            .map(|t| plan::tests_file(&ask.repo, &t.unit, staged))
            .collect();
        let recipes = remotes.ws.texts(&files).await?;
        // Without it no pass of a whole repository counts, so none is asked for.
        let change = match changed.unit.as_str() {
            plan::REPOSITORY => Some(Change::read(&remotes.ws, staged).await?),
            _ => None,
        };
        let many = targets.len() > 1;
        let mut waits = Vec::new();
        for (target, recipe) in targets.iter().zip(recipes) {
            let unit = target.unit.as_str();
            let recipe = recipe.with_context(|| match plan::is_area(unit) {
                true => format!("main has no reviewed plan of the tests of {unit}"),
                false => "missing tests.toml in the merge".into(),
            })?;
            let gate = plan::Gate {
                ask,
                staged,
                unit,
                test_recipe: plan::recipe_rev(recipe.as_bytes()),
                change: change.as_ref(),
                originals: &originals,
                after,
                asked: &lane.asked,
            };
            for platform in &target.platforms {
                let on = match many {
                    true => format!("{unit} {platform}"),
                    false => platform.clone(),
                };
                let past = || {
                    let past = gate.earlier(platform);
                    past.map_or(String::new(), |why| format!(" ({why})"))
                };
                let state = match gate.state(self.hub.as_ref(), platform).await {
                    Ok(state) => state,
                    Err(e) if !many => return Err(e),
                    Err(e) => {
                        let e = of_target(unit, e);
                        if e.downcast_ref::<Unmet>().is_some_and(Unmet::is_end) {
                            return Err(e);
                        }
                        // The other proofs are asked for and shown all the same.
                        waits.push(e.to_string());
                        continue;
                    }
                };
                match state {
                    State::Pass(work) => {
                        j.work.insert((unit.to_owned(), platform.clone()), work);
                    }
                    State::Testing(id) => {
                        j.gating = true;
                        waits.push(format!("{on}: tests of {id} not in"));
                    }
                    State::Building(id) => {
                        j.gating = true;
                        waits.push(format!("{on}: build {id} asked{}", past()));
                    }
                    State::Held(why) => {
                        j.gating = true;
                        j.held = Some(why);
                        waits.push(format!("{on}: no build yet{}", past()));
                    }
                    State::Open(request) => {
                        j.gating = true;
                        j.open.push(*request);
                        waits.push(format!("{on}: no build yet{}", past()));
                    }
                }
            }
        }
        if many && !waits.is_empty() {
            // The status line can cut the list, never the count.
            let all: usize = targets.iter().map(|t| t.platforms.len()).sum();
            anyhow::bail!(
                "{} of {all} proofs missing: {}",
                waits.len(),
                waits.join("; ")
            );
        }
        ensure!(waits.is_empty(), "{}", waits.join("; "));
        Ok(())
    }

    /// An unanswered request is sent again under its own id. The builder
    /// answers what it did. One that it did not take is an error here, and goes
    /// again under another id after the wait ([plan::Told]).
    async fn ask_gate(
        &self,
        lane: &mut Lane,
        s: &Settings,
        ask: &LandAsk,
        open: Vec<Draft>,
        held: Option<String>,
    ) -> Result<Next> {
        let sent = !open.is_empty();
        let until = hgl_ai_kit::clock::whole_second_up(self.now() + seconds(s.figures.ask_seconds));
        let answers = join_all(open.into_iter().map(|request| async move {
            let id = request.id.clone().context("missing gate id")?;
            let answer = self.hub.request(request, until).await?;
            let Answer::Reply(m) = answer else {
                anyhow::bail!("no builder answered gate request {id}");
            };
            let (_, reply) = Reply::of(&m.body)
                .filter(|(of, _)| *of == id && is_service(&m.env.sender, "builder"))
                .context("invalid reply to a gate request")?;
            let again = self.now() + seconds(s.figures.retry_seconds);
            let told = match (reply.state, reply.reason) {
                (Said::Refused, Some(why)) if why == plan::LATE => Told::Late { again },
                (Said::Refused, why) => Told::Refused {
                    why: why.unwrap_or_else(|| "refused".into()),
                    again,
                },
                _ => Told::Accepted,
            };
            Ok::<_, anyhow::Error>((id, told))
        }))
        .await;
        let mut failed = None;
        for answer in answers {
            match answer {
                Ok((id, told)) => {
                    let why = match &told {
                        Told::Accepted => None,
                        Told::Late { .. } => Some(plan::LATE.to_owned()),
                        Told::Refused { why, .. } => Some(why.clone()),
                    };
                    if why.is_some() {
                        failed = not_taken(why).err();
                    }
                    lane.asked.insert(id, (ask.request.clone(), told));
                }
                Err(e) => failed = Some(e),
            }
        }
        match failed {
            Some(e) => Err(e),
            None if sent => Ok(Next::Again),
            None => not_taken(held),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn land(
        &self,
        lane: &mut Lane,
        r: &Repo,
        s: &Settings,
        ask: &LandAsk,
        asked: Result<&Asked, &str>,
        view: &View,
        mut judged: Judged,
        ready: Value,
        place: (usize, usize),
    ) -> Result<Next> {
        let staged = judged.staged.take().context("nothing staged")?;
        let unit = &judged.targets.first().context("no gate target")?.unit;
        let scope: Vec<_> = judged.scope.iter().map(String::as_str).collect();
        let remotes = lane.remotes.as_ref().context("no Git remotes")?;
        let told = Cell::new(false);
        let held = || -> LocalBoxFuture<'_, Result<()>> {
            Box::pin(async {
                self.tell(ask, &ready).await?;
                told.set(true);
                Ok(())
            })
        };
        let gate = Gate {
            asked,
            events: &view.events,
            passed: &view.passed,
            settings: &s.landing,
            scope: &scope,
            full_repo: &s.full(&ask.repo),
            issues: &view.issues,
            risk_wait: seconds(s.figures.risk_seconds),
            // Of now, at each check: an owner's new hold stops this attempt.
            hold_labels: &|| self.settings.current().hold_labels,
            limits: s.figures.review(),
            unit,
            rows: Some(&judged.rows),
            checks: s.checks.as_deref(),
            work: &judged.work,
            revoked: &|_, _| false,
            news: &|| {
                let heard = r.heard.lock().expect("heard");
                let new = |m: &Message| m.place.seq > view.through && view.concerns(m);
                heard.iter().flatten().any(new)
            },
            held: &held,
        };
        let mut slot = r.slot.lock().await;
        if !slot.fenced {
            return Ok(Next::Again);
        }
        let journal = self.journal(&mut slot, &ask.repo, &s.figures).await?;
        if !journal.queue().asks().contains(ask) {
            return Ok(Next::Again);
        }
        // Used once, whatever comes of it.
        let mark = lane.mark.take().context("no mark")?;
        let last = Cell::new(view.through);
        // Each check reads the tail once, so a second read follows a first
        // check that held.
        let reads = Cell::new(0);
        let tail = async || {
            reads.set(reads.get() + 1);
            let place = self.hub.events_tail().await?.seq;
            self.tail.fetch_max(place, Ordering::Relaxed);
            for seq in last.get() + 1..=place {
                let m = self.hub.read_at(&Place::new(hub::EVENTS, seq)).await?;
                if m.is_none_or(|m| view.concerns(&m)) {
                    return Ok(place);
                }
            }
            last.set(place);
            Ok(view.through)
        };
        let read = || last.get();
        *r.heard.lock().expect("heard") = Some(Vec::new());
        let sent = journal
            .dispatch(remotes, staged, mark, &gate, tail, read)
            .await;
        *r.heard.lock().expect("heard") = None;
        let proven = reads.get() > 1;
        if told.get() {
            lane.told.insert(ask.request.clone(), ready.clone());
        }
        // A lost answer is settled now, and never sent again.
        let show = |j: &Journal| self.show_count(&ask.repo, j);
        if let Err(e) = settle(journal, remotes, show).await {
            self.let_go(&ask.repo, &mut slot).await;
            return Err(match sent {
                Err(sent) => sent.context(format!("{e:#}")),
                Ok(()) => e,
            });
        }
        self.show_count(&ask.repo, journal);
        if journal
            .queue()
            .asks()
            .iter()
            .any(|a| a.request == ask.request)
        {
            // The next attempt needs a proof of its own.
            let e = sent.err();
            let e = e.unwrap_or_else(|| anyhow::anyhow!("the push did not land"));
            lane.stuck = e.downcast_ref::<Stuck>().map(Stuck::to_string);
            let why = match e.downcast_ref::<Unmet>() {
                Some(unmet) if !proven && unmet.is_on(1) => {
                    lane.unproven.insert(ask.request.clone(), unmet.to_string());
                    unmet.to_string()
                }
                unmet => {
                    lane.unproven.remove(&ask.request);
                    match unmet {
                        // The next look shows it on its own line.
                        Some(_) => UNPROVEN.into(),
                        None => format!("the last attempt did not land: {e:#}"),
                    }
                }
            };
            // What the forge showed for this attempt alone, such as a hold.
            if let Some(unmet) = e.downcast_ref::<Unmet>().filter(|u| u.is_on(7)) {
                judged.standing.replace(7, unmet.clone().into());
            }
            let body = judged.unproven(ask, place, &why)?;
            if lane.told.get(&ask.request) != Some(&body) {
                self.tell(ask, &body).await?;
                lane.told.insert(ask.request.clone(), body);
            }
            return Err(e);
        }
        Ok(Next::Again)
    }
}

/// An error, so that health shows it and the round looks again after its wait.
fn not_taken(held: Option<String>) -> Result<Next> {
    match held {
        Some(why) => anyhow::bail!("the builder did not take the gate request: {why}"),
        None => Ok(Next::Waits),
    }
}

/// The gate of these paths. The outer error is git's, the inner says why
/// there is no gate. `commits` are `main` and the merge.
async fn choose(
    ws: &GitWorkspace,
    repo: &str,
    file: &Value,
    paths: &BTreeSet<String>,
    commits: [&str; 2],
) -> Result<Result<String>> {
    let rows = plan::rows(file, repo);
    if plan::whole(rows) {
        for commit in commits {
            if let Some(unit) = ws.first_unit(commit).await? {
                return Ok(Err(plan::out_of_date(repo, &unit)));
            }
        }
    }
    Ok(plan::unit_of(repo, rows, paths))
}

/// Why the record so far ends this ask, whatever git and the gate say: the
/// pull request is over, or Forge binds it to another task.
fn over(ask: &LandAsk, view: &View, task: Option<u64>) -> Option<anyhow::Error> {
    if let Some(task) = task.filter(|t| *t != ask.task()) {
        return Some(blocked(wrong_task(task)));
    }
    let target = Target {
        repo: &ask.repo,
        issue: ask.task(),
        pr: ask.pr,
        head: &ask.head,
        main: "",
    };
    let originals = complete_originals(&view.events, &view.passed).ok()?;
    let e = crate::tier::from_originals(target, &originals).err()?;
    e.downcast_ref::<Unmet>()
        .is_some_and(Unmet::is_end)
        .then_some(e)
}

/// Whether every place so far was read. The tail has no reader yet (#2649):
/// the lander's own newest event and the next place stand for it.
async fn caught_up(hub: &dyn Hub, history: (Time, u64, Option<Lost>), tail: u64) -> Check {
    let (made, read, lost) = history;
    if let Err(e) = crate::history::same_evt(hub, made).await {
        let why = redact(&e.to_string());
        return match e.is::<Remade>() {
            true => Check::fail(
                "evidence",
                why,
                "wait: the lander starts again by itself, keeps this evidence and begins anew. \
                 Do not reset or edit it by hand",
            ),
            false => Check::warn(
                "evidence",
                format!("not known whether EVT is still the same: {why}"),
                "see that the hub answers",
            ),
        };
    }
    let through = format!("read through EVT {read}");
    // One set aside in an EVT that is gone is refused, so do not send for it.
    let unskip = match lost.as_ref().is_some_and(|l| !l.ranges.is_empty()) {
        true => "unskip the message if one is set aside there. Else ",
        false => "",
    };
    // A change can land past it, by the rule of `loss.rs`.
    let without = match &lost {
        None => None,
        Some(lost) => match loss::same_seats(hub, lost).await {
            Ok(Ok(())) => Some(format!(
                "{lost} is lost: a change lands only if each turn that could write it began later"
            )),
            Ok(Err(why)) => {
                return Check::fail(
                    "evidence",
                    format!("{through}. {lost} is lost, and {why}: nothing lands"),
                    format!("{unskip}ask the architect"),
                );
            }
            Err(e) => Some(format!(
                "{lost} is lost, and it is not known whether anything lands: {}",
                redact(&e.to_string())
            )),
        },
    };
    let next = hub.read_at(&Place::new(hub::EVENTS, read + 1)).await;
    let behind = match next {
        Err(e) => Some(format!("{through}, the next place is unread: {e}")),
        Ok(Some(_)) => Some(format!("{through}, EVT {} waits", read + 1)),
        Ok(None) if tail == 0 => Some(format!("{through}, not known to be the newest")),
        Ok(None) if read < tail => Some(format!("{through} of at least {tail}")),
        Ok(None) => None,
    };
    match (behind, without) {
        (None, None) => Check::ok("evidence", format!("{through}, the newest place")),
        (behind, Some(without)) => {
            let line = behind.unwrap_or_else(|| format!("{through}, the newest place"));
            Check::warn(
                "evidence",
                redact(&format!("{line}. {without}")),
                format!("{unskip}a change from before that needs a new task and pull request"),
            )
        }
        (Some(line), None) => Check::warn(
            "evidence",
            redact(&line),
            "wait for it to catch up. If the place stays, see the health of its message",
        ),
    }
}

#[async_trait]
impl Unit for Front {
    async fn checks(&self, _: &Ctx) -> Vec<Check> {
        let lander = &self.0;
        let (mut line, bad) = lander.settings.shown();
        for (repo, held) in lander.leases.lock().expect("leases").iter() {
            line += &format!(", {repo} holds a lease of {held} s");
        }
        let mut checks = vec![match bad {
            None => Check::ok("settings", line),
            Some(why) => Check::warn("settings", format!("last good in force: {line}"), why),
        }];
        let history = {
            let history = lander.history.lock().await;
            (history.made(), history.through(), history.lost())
        };
        let tail = lander.tail.load(Ordering::Relaxed);
        checks.push(caught_up(lander.hub.as_ref(), history, tail).await);
        let figures = lander.settings.current().figures;
        let (first, most) = (figures.attempts_counted, figures.attempts_hub_percent);
        let counted = lander.counted.lock().expect("attempts").clone();
        let lines: Vec<_> = counted
            .iter()
            .map(|(repo, c)| format!("{repo}: {}", c.line(first)))
            .collect();
        let lines = match lines.is_empty() {
            true => "no repository held yet".into(),
            false => lines.join("; "),
        };
        checks.push(match counted.values().any(|c| c.over(first, most)) {
            false => Check::ok("attempts", lines),
            true => Check::warn(
                "attempts",
                format!("the hub refused more than {most} in 100. {lines}"),
                "read the forge's log for the unknown ones, then ask the architect (#2410)",
            ),
        });
        let trouble = lander.trouble.lock().expect("trouble");
        checks.push(match trouble.iter().next() {
            None => Check::ok("landing", "no landing deferred by an error"),
            Some((repo, why)) => Check::warn(
                "landing",
                format!("{repo}: {why}"),
                "see hgl-ai land pending",
            ),
        });
        checks
    }

    /// Saved at its place before it is acknowledged.
    async fn handle(&self, _: &Ctx, msg: &Message) -> Handled {
        let lander = &self.0;
        if is_fact(msg) {
            for r in lander.repos.lock().expect("repositories").values() {
                if let Some(heard) = &mut *r.heard.lock().expect("heard") {
                    heard.push(msg.clone());
                }
            }
        }
        // The hub's reader goes on in an EVT made again. Taken into this copy, or
        // acknowledged, its event would be missing from the next one.
        if let Err(e) = lander.same_evt().await {
            return Handled::Stuck(redact(&e.to_string()));
        }
        let bytes = lander.settings.current().figures.page_bytes;
        let mut history = lander.history.lock().await;
        let mut taken = history.take(msg, bytes).await;
        if taken.is_err() {
            // Another instance wrote first, or the write's outcome is lost.
            match History::load(lander.hub.clone()).await {
                Ok(saved) if saved.made() == history.made() => *history = saved,
                Ok(_) => {
                    lander.remade.notify_one();
                    return Handled::Stuck("another lander began a new copy of the events".into());
                }
                Err(e) => return Handled::Stuck(redact(&e.to_string())),
            }
            taken = history.take(msg, bytes).await;
        }
        drop(history);
        match taken {
            Ok(_) => {
                // An event of this run, such as the kit's `up`: every place
                // that was taken before the start is below it.
                if msg.env.sender == "lander" && msg.env.time >= lander.started {
                    lander.tail.fetch_max(msg.place.seq, Ordering::Relaxed);
                }
                if is_fact(msg) {
                    let about = msg.env.about.as_ref();
                    lander.poke(about.and_then(|a| a.repo.as_deref()));
                }
                Handled::Done
            }
            Err(e) => Handled::Stuck(redact(&e.to_string())),
        }
    }

    async fn request(&self, _: &Ctx, msg: &Message) -> Reply {
        if msg.env.kind != "req.lander.land" || msg.env.v != 1 {
            return Reply::refused("not a request of the lander");
        }
        match self.0.take_ask(msg).await {
            Ok(reply) => reply,
            Err(e) => no(&e),
        }
    }

    async fn way(&self, _: &Ctx, req: &Message, ov: &Override) -> WayOutcome {
        match self.0.override_(req, ov).await {
            Ok(changed) => WayOutcome::Done(changed),
            Err(e) => WayOutcome::Refused(redact(&e.to_string())),
        }
    }

    /// A merge runs in [Lander::work]. The unit's other requests go on meanwhile.
    async fn way_or_later(&self, ctx: &Ctx, req: &Message, ov: &Override) -> Option<WayOutcome> {
        match ov.way.as_str() {
            "merge" => self.0.hand_over(req, ov).await,
            _ => Some(self.way(ctx, req, ov).await),
        }
    }
}

#[cfg(test)]
mod tests;
