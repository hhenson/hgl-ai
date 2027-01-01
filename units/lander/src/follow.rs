//! Merges that this lander did not make. It only fetches, and records each one
//! that Forge tells of as `evt.lander.landed`. On a repository that v3 follows
//! and does not serve (hgl-ai#3111) another lander moves `main`: the mark is
//! `followed`. On a served one a person merged by hand (hgl-ai#4328): `owner`.
use crate::{
    attempt,
    git::{GitWorkspace, full_head},
    journal::{GateUnit, landed_id},
    landing::{MAIN, Made, Remotes},
    overrides::SKIP_MERGE,
    plan, queue,
    redact::redact,
    required, schema,
    standing::{LINE, way_past},
    unread::{self, Mended},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Draft, EventStep, Hub, Message, Place, Revision, Time, hub};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const PULLS: &str = "evt.forge.pr";
const LANDED: &str = "evt.lander.landed";

/// How many recorded `main`s are kept, for merges that Forge tells of late.
const MAINS: usize = 32;

/// How many a head is compared with after a start ([Mains]). They are commit IDs alone.
const TOLD: usize = 256;

/// The most bytes of event IDs that a record keeps for one `main`: with [TOLD] of them it
/// stays well within the hub's limit for a document.
const EVENT_BYTES: usize = 2 << 10;

/// How many events one look at a served repository reads, so that the first one,
/// from the start of EVT, outlasts no lease. Nothing lands before all are read.
const STEPS: usize = 1000;

/// Whose merges are recorded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum By {
    /// Another lander's, on a followed repository.
    Followed,
    /// A person's, on a served one.
    Owner,
}

impl By {
    fn mark(self) -> &'static str {
        match self {
            Self::Followed => "followed",
            Self::Owner => "owner",
        }
    }

    fn key(self, repo: &str) -> Result<String> {
        let name = match self {
            Self::Followed => "follow",
            Self::Owner => "byhand",
        };
        Ok(format!("doc.lander.{name}.{}", queue::token(repo)?))
    }
}

/// The answer to a land ask and to an override.
pub(crate) const REFUSED: &str = "another lander lands this repository: the landing settings say \
                                  that it is followed";

/// The owner's line in the landing settings.
pub(crate) fn is_followed(file: &Value, repo: &str) -> bool {
    file["github"]["gate"][repo]["followed"] == true
}

/// Units, each with the step of `main` that is its version.
type Versions = BTreeMap<String, String>;

/// How far the merges of a repository are recorded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Cursor {
    /// When the hub made the EVT of `through`.
    made: Time,
    through: u64,
    /// `main` after each of the last merges recorded, the newest event last.
    mains: Vec<String>,
    /// The same for more merges, of which nothing else is asked.
    #[serde(default)]
    told: Vec<String>,
    /// The merge events that told of each of them, by their IDs: the operator can set one
    /// aside that was recorded once. A `main` from a record that kept none has no row, also
    /// if a later event tells of it again, nor has one with more than [EVENT_BYTES]
    /// (hgl-ai#5259).
    #[serde(default)]
    events: BTreeMap<String, BTreeSet<String>>,
    /// Those of `mains` that were read from the present EVT: the units that such a
    /// merge brought are named there.
    #[serde(default)]
    named: Vec<String>,
    /// The last version of each unit that a landing in the present EVT names. Forge can
    /// tell late of a merge whose steps a later one has covered (hgl-ai#4683).
    #[serde(default)]
    versions: Versions,
}

/// A merge that is stated.
struct Recorded {
    /// The `main` that it left.
    main: String,
    /// It was not stated before.
    new: bool,
    /// What its landing names, as far as the cursor has to learn it.
    versions: Versions,
}

impl Recorded {
    fn new(main: &str, new: bool, versions: Versions) -> Self {
        let main = main.into();
        Self {
            main,
            new,
            versions,
        }
    }
}

impl Cursor {
    /// At the start of the EVT made then.
    fn start(made: Time) -> Self {
        Self {
            made,
            through: 0,
            mains: Vec::new(),
            told: Vec::new(),
            events: BTreeMap::new(),
            named: Vec::new(),
            versions: Versions::new(),
        }
    }

    /// The merge of this event, which left this `main`, is recorded.
    fn add(&mut self, main: &str, event: &str) {
        let known = self.all().any(|known| known == main);
        if !known || self.names(main) {
            let events = self.events.entry(main.into()).or_default();
            events.insert(event.into());
            if serde_json::to_vec(events).map_or(usize::MAX, |row| row.len()) > EVENT_BYTES {
                self.events.remove(main);
            }
        }
        keep(&mut self.mains, main, MAINS);
        keep(&mut self.named, main, MAINS);
        keep(&mut self.told, main, TOLD);
        if !known {
            // Only a new one puts an old one out.
            let mut events = std::mem::take(&mut self.events);
            events.retain(|main, _| self.all().any(|known| known == main));
            self.events = events;
        }
    }

    /// Whether the events that told of this `main` are known.
    fn names(&self, main: &str) -> bool {
        let events = self.events.get(main);
        events.is_some_and(|events| !events.is_empty())
    }

    /// Each `main` that is recorded here.
    fn all(&self) -> impl Iterator<Item = &String> {
        self.told.iter().chain(&self.mains)
    }

    /// In an EVT made again the places start anew.
    fn in_evt(&mut self, made: Time) {
        if self.made != made {
            (self.made, self.through) = (made, 0);
            self.named.clear();
            self.versions.clear();
        }
    }
}

/// A merge event that the operator set aside (hgl-ai#4375).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Skip {
    /// The event, by its ID: its place is another one in an EVT made again.
    pub event: String,
    pub pr: u64,
    /// The request of the override. The kit can run it again.
    pub by: String,
    /// Why the merge could not be recorded.
    pub why: String,
}

/// Those of one repository. They are apart from the places, which go when it changes
/// between served and followed.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Skips {
    events: Vec<Skip>,
}

impl Skips {
    fn has(&self, event: &str) -> bool {
        self.events.iter().any(|skip| skip.event == event)
    }

    fn by(&self, request: &str) -> Option<&Skip> {
        self.events.iter().find(|skip| skip.by == request)
    }
}

fn skips_key(repo: &str) -> Result<String> {
    Ok(format!("doc.lander.skipped.{}", queue::token(repo)?))
}

/// Of a list that cannot be read, the rows that can stay. The merge of another one waits
/// again, with its command, once the lander stands at it.
async fn read_skips(
    hub: &dyn Hub,
    repo: &str,
    mended: &Mended,
) -> Result<(Skips, Option<Revision>)> {
    let key = skips_key(repo)?;
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok((Skips::default(), None));
    };
    if let Ok(skips) = serde_json::from_value(doc.value.clone()) {
        return Ok((skips, Some(doc.revision)));
    }
    let kept = unread::keep(hub, &doc).await?;
    let rows = doc.value["events"].as_array().into_iter().flatten();
    let events = rows.filter_map(|row| serde_json::from_value(row.clone()).ok());
    let skips = Skips {
        events: events.collect(),
    };
    let revision = hub.doc_update(&key, json!(skips), doc.revision).await?;
    let how = format!(
        "invalid list of skipped merges: {} rows stay. The old value is in {kept}",
        skips.events.len()
    );
    mended.add(&key, &how);
    Ok((skips, Some(revision)))
}

/// The saved place. One of a served repository that cannot be read starts again with EVT:
/// what is stated is found under its ID.
async fn read_cursor(
    hub: &dyn Hub,
    repo: &str,
    by: By,
    made: Time,
    mended: &Mended,
) -> Result<Option<(Cursor, Revision)>> {
    let key = by.key(repo)?;
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok(None);
    };
    match serde_json::from_value(doc.value.clone()) {
        Ok(cursor) => return Ok(Some((cursor, doc.revision))),
        Err(e) if by == By::Followed => {
            return Err(anyhow::Error::new(e).context("invalid place of the merges"));
        }
        Err(_) => {}
    }
    let kept = unread::keep(hub, &doc).await?;
    let cursor = Cursor::start(made);
    let revision = hub.doc_update(&key, json!(cursor), doc.revision).await?;
    let how = format!(
        "invalid place of the merges: they are read again from the start of EVT. The old value \
         is in {kept}"
    );
    mended.add(&key, &how);
    Ok(Some((cursor, revision)))
}

/// What the override `request` set aside, if it did.
pub(crate) async fn skipped_by(
    hub: &dyn Hub,
    repo: &str,
    request: &str,
    mended: &Mended,
) -> Result<Option<Skip>> {
    let (skips, _) = read_skips(hub, repo, mended).await?;
    Ok(skips.by(request).cloned())
}

/// This lander's own push of the merge is not settled. The way for an attempt is for that.
#[derive(Debug)]
struct Unsettled(String);

impl std::fmt::Display for Unsettled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The merge itself cannot be recorded, as the forge, git and the hub show it. Only this is
/// a reason to set its event aside, for that is for good. Any other error is taken for a
/// fault of the lander or of what it reads: a right on the hub, a full disk, the network.
#[derive(Debug)]
struct Unrecordable(String);

impl std::fmt::Display for Unrecordable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why the merges wait at this event, with the way past it where `skip-merge` is one.
fn waits(m: &Message, repo: &str, e: anyhow::Error) -> anyhow::Error {
    let Some(pr) = m.env.about.as_ref().and_then(|a| a.pr) else {
        return e;
    };
    if !e.is::<Unrecordable>() {
        return e;
    }
    let id = &m.env.id;
    let command = format!("hgl-ai land override {SKIP_MERGE} {repo}#{pr} {id} --reason TEXT");
    let then = ". If it stays, set the event aside: ";
    anyhow::Error::msg(way_past(&format!("{e:#}"), then, &command))
}

/// What the operator named, and the request that names it.
pub(crate) struct Named<'a> {
    pub pr: u64,
    pub event: &'a str,
    pub request: &'a str,
}

/// Set aside the one merge event that the lander stands at, where it still cannot be
/// recorded. An error is the refusal, but for one of the hub. The caller lets no [look]
/// run beside it.
pub(crate) async fn skip(
    hub: &dyn Hub,
    remotes: &Remotes,
    file: &Value,
    repo: &str,
    by: By,
    named: Named<'_>,
    mended: &Mended,
) -> Result<Skip> {
    let Named { pr, event, request } = named;
    let (mut skips, revision) = read_skips(hub, repo, mended).await?;
    if let Some(done) = skips.by(request) {
        return Ok(done.clone());
    }
    ensure!(!skips.has(event), "{event} is set aside already");
    let evt = hub.stream_state("evt.>").await?;
    let saved = read_cursor(hub, repo, by, evt.created, mended).await?;
    let (mut cursor, _) =
        saved.context("the lander has not looked at the merges of this repository yet")?;
    cursor.in_evt(evt.created);
    let tail = Place::new(hub::EVENTS, evt.last);
    let m = next_merge(hub, repo, &skips, cursor.through, &tail).await?;
    let m = m.context("the lander stands at no merge event")?;
    let of = m.env.about.as_ref().and_then(|a| a.pr);
    let (at, of) = (m.env.id.as_str(), of.context("missing pull request")?);
    ensure!(
        at == event,
        "the lander stands at the merge event {at} of #{of}, not at {event}"
    );
    ensure!(of == pr, "the merge event {at} is of #{of}, not of #{pr}");
    let Err(why) = record(hub, remotes, file, &m, &cursor, by).await else {
        anyhow::bail!("the merge of #{of} is recorded now, so nothing is set aside");
    };
    ensure!(
        !why.is::<Unsettled>(),
        "the merge of #{of} is a push of this lander that is not settled: set that attempt aside"
    );
    if !why.is::<Unrecordable>() {
        tracing::warn!(repo, pr, why = %redact(&format!("{why:#}")), "merge not checked");
        anyhow::bail!(
            "the merge of #{of} could not be checked, which is no fault of the merge: nothing is \
             set aside, and the health check landing has the reason"
        );
    }
    let skip = Skip {
        event: event.into(),
        pr,
        by: request.into(),
        why: redact(&format!("{why:#}")).chars().take(LINE).collect(),
    };
    skips.events.push(skip.clone());
    let key = skips_key(repo)?;
    match revision {
        Some(revision) => hub.doc_update(&key, json!(skips), revision).await?,
        None => hub.doc_create(&key, json!(skips)).await?,
    };
    Ok(skip)
}

/// The first merge event after this place that is not set aside.
async fn next_merge(
    hub: &dyn Hub,
    repo: &str,
    skips: &Skips,
    after: u64,
    tail: &Place,
) -> Result<Option<Message>> {
    let pulls = [PULLS.to_owned()];
    let mut at = Place::new(hub::EVENTS, after);
    loop {
        let step = hub.event_next(&pulls, &at, tail).await?;
        let Some(place) = step.place().cloned() else {
            return Ok(None);
        };
        if let EventStep::Event(m) = step
            && is_merge(&m, repo)
            && !skips.has(&m.env.id)
        {
            return Ok(Some(*m));
        }
        at = place;
    }
}

/// Put `main` last, of at most `most`.
fn keep(mains: &mut Vec<String>, main: &str, most: usize) {
    mains.retain(|known| known != main);
    mains.push(main.into());
    let old = mains.len().saturating_sub(most);
    mains.drain(..old);
}

fn dispatch_key(repo: &str) -> Result<String> {
    Ok(format!("doc.lander.dispatch.{}", queue::token(repo)?))
}

/// The repository is served. What is merged from now on is no other lander's,
/// also if it is followed again later.
pub(crate) async fn end(hub: &dyn Hub, repo: &str) -> Result<()> {
    let key = By::Followed.key(repo)?;
    if let Some(doc) = hub.doc_get(&key).await? {
        hub.doc_delete(&key, doc.revision).await?;
    }
    Ok(())
}

/// Record each merge since the last look, in the order of the events. The
/// place is saved after the event, whose id is of the merge: one that was
/// recorded before an interruption is found under it. A look at a served
/// repository ends after one new merge or [STEPS] events. `true`: there is more. An
/// event that was set aside is only passed.
pub(crate) async fn look(
    hub: &dyn Hub,
    remotes: &Remotes,
    file: &Value,
    repo: &str,
    by: By,
    mended: &Mended,
) -> Result<bool> {
    let evt = hub.stream_state("evt.>").await?;
    let key = by.key(repo)?;
    let saved = read_cursor(hub, repo, by, evt.created, mended).await?;
    let (mut cursor, mut revision) = match saved {
        Some(saved) => saved,
        None => {
            // Where this lander served the repository, the merges so far are its
            // own or the owner's. Those are read from the start of EVT.
            let served = by == By::Followed && hub.doc_get(&dispatch_key(repo)?).await?.is_some();
            let cursor = Cursor {
                through: if served { evt.last } else { 0 },
                ..Cursor::start(evt.created)
            };
            let revision = hub.doc_create(&key, json!(cursor)).await?;
            (cursor, revision)
        }
    };
    cursor.in_evt(evt.created);
    let (skips, _) = read_skips(hub, repo, mended).await?;
    let pulls = [PULLS.to_owned()];
    let tail = Place::new(hub::EVENTS, evt.last);
    let mut at = Place::new(hub::EVENTS, cursor.through);
    let mut more = false;
    let mut steps = 0;
    loop {
        if by == By::Owner && steps == STEPS {
            more = true;
            break;
        }
        steps += 1;
        let step = hub.event_next(&pulls, &at, &tail).await?;
        let Some(place) = step.place().cloned() else {
            break;
        };
        match step {
            EventStep::Event(m) if is_merge(&m, repo) && !skips.has(&m.env.id) => {
                let recorded = record(hub, remotes, file, &m, &cursor, by).await;
                let done = recorded.map_err(|e| waits(&m, repo, e))?;
                cursor.add(&done.main, &m.env.id);
                cursor.versions.extend(done.versions);
                cursor.through = place.seq;
                revision = hub.doc_update(&key, json!(cursor), revision).await?;
                if by == By::Owner && done.new {
                    return Ok(place.seq < tail.seq);
                }
            }
            EventStep::Gap { first, last } => {
                let (first, last) = (first.seq, last.seq);
                tracing::warn!(repo, first, last, "lost events can have held a merge");
            }
            EventStep::Unread(m) => {
                tracing::warn!(
                    repo,
                    seq = m.place.seq,
                    "an unreadable event can be a merge"
                );
            }
            _ => {}
        }
        at = place;
    }
    if cursor.through < at.seq {
        cursor.through = at.seq;
        hub.doc_update(&key, json!(cursor), revision).await?;
    }
    Ok(more)
}

/// The `main`s that Forge has told of in a merge, whoever made that: of the last [TOLD]
/// recorded merges, and of each event since. A merge that the forge does not show on `main`
/// is among them, while the record waits at it. None is forgotten while the lander runs on one
/// EVT: a record made anew lacks each merge that EVT no longer has.
#[derive(Default)]
pub(crate) struct Mains {
    /// When the hub made the EVT of the places here.
    made: Option<Time>,
    through: u64,
    /// The `main` that each event told of, by its ID, from EVT or from the record.
    told: BTreeMap<String, String>,
    /// Those of a record that does not name their events, or names one for two of them. Nothing shows that the operator set
    /// all of these aside, so they stay.
    unnamed: BTreeSet<String>,
    skips: Skips,
    whole: bool,
}

impl Mains {
    /// Without those that only events tell of that the operator set aside.
    pub(crate) fn known(&self) -> impl Iterator<Item = &str> {
        let told = self.told.iter().filter(|(id, _)| !self.skips.has(id));
        let told = told.map(|(_, main)| main);
        told.chain(&self.unnamed).map(String::as_str)
    }

    /// This event told of this `main`. An event tells of one: where two are named, nothing
    /// shows which is right, and neither goes with the event.
    fn learn(&mut self, id: String, main: &str) {
        let known = self.told.entry(id).or_insert_with(|| main.into());
        if *known != *main {
            self.unnamed.extend([known.clone(), main.into()]);
        }
    }

    /// Whether the last [Self::read] came to the end of EVT.
    pub(crate) fn whole(&self) -> bool {
        self.whole
    }

    /// Read on, at most [STEPS] events, as each is a call to the hub. An error loses
    /// nothing that was read. It records nothing.
    pub(crate) async fn read(&mut self, hub: &dyn Hub, repo: &str, mended: &Mended) -> Result<()> {
        self.whole = false;
        let (skips, _) = read_skips(hub, repo, mended).await?;
        let doc = hub.doc_get(&By::Owner.key(repo)?).await?;
        // After the documents, so that it has what came while they were read.
        let evt = hub.stream_state("evt.>").await?;
        if self.made != Some(evt.created) {
            *self = Self {
                made: Some(evt.created),
                ..Self::default()
            };
        }
        self.skips = skips;
        // One that cannot be read is made anew by [look].
        let saved = doc.and_then(|doc| serde_json::from_value::<Cursor>(doc.value).ok());
        if let Some(mut cursor) = saved {
            cursor.in_evt(evt.created);
            // The record has each merge that it passed. What it lacks, because it was made anew,
            // was read here before or came from the last one (hgl-ai#5259).
            self.through = self.through.max(cursor.through);
            for main in cursor.all() {
                if !cursor.names(main) {
                    self.unnamed.insert(main.clone());
                }
            }
            for (main, events) in cursor.events {
                for id in events {
                    self.learn(id, &main);
                }
            }
        }
        let pulls = [PULLS.to_owned()];
        let tail = Place::new(hub::EVENTS, evt.last);
        let mut at = Place::new(hub::EVENTS, self.through);
        for _ in 0..STEPS {
            let step = hub.event_next(&pulls, &at, &tail).await?;
            let Some(place) = step.place().cloned() else {
                break;
            };
            if let EventStep::Event(m) = step
                && is_merge(&m, repo)
                && let Some(main) = m.body["merge"]["resulting_main"].as_str()
            {
                self.learn(m.env.id.clone(), main);
            }
            self.through = place.seq;
            at = place;
        }
        self.whole = self.through >= evt.last;
        Ok(())
    }
}

/// Forge tells only of merges into `main` this way.
fn is_merge(m: &Message, repo: &str) -> bool {
    let of = m.env.about.as_ref().and_then(|a| a.repo.as_deref());
    if m.env.sender != "forge" || m.body["kind"] != "pull-request-merged" || of != Some(repo) {
        return false;
    }
    let about = m.env.about.as_ref();
    let whole = about
        .is_some_and(|a| a.pr.is_some_and(|pr| pr > 0) && a.head.as_deref().is_some_and(full_head))
        && schema::accepts("evt.forge.pr.v1", &m.body);
    if !whole {
        tracing::warn!(
            repo,
            seq = m.place.seq,
            "an invalid merge event is not recorded"
        );
    }
    whole
}

/// State one merge, unless it is stated or, on a served repository, this lander's.
/// `cursor` has `main` after each of the merges recorded before it, and what they named.
async fn record(
    hub: &dyn Hub,
    remotes: &Remotes,
    file: &Value,
    m: &Message,
    cursor: &Cursor,
    by: By,
) -> Result<Recorded> {
    let about = m.env.about.as_ref().context("missing merge target")?;
    let repo = about.repo.as_deref().context("missing repository")?;
    let pr = about.pr.context("missing pull request")?;
    let head = about.head.as_deref().context("missing head")?;
    let sha = |name: &str| m.body["merge"][name].as_str().context("missing merge");
    let (merge, main) = (sha("merge_commit")?, sha("resulting_main")?);
    let id = landed_id(repo, pr, merge);
    if stated(hub, &id, merge).await? {
        let versions = named_by(hub, remotes, cursor, &id).await?;
        return Ok(Recorded::new(main, false, versions));
    }
    let way = match by {
        By::Followed => ": serve the repository again until it is",
        By::Owner => "",
    };
    if own_push(hub, repo, merge).await? {
        return Err(anyhow::Error::msg(Unsettled(format!(
            "#{pr} is on main by this lander's own push, which is not settled{way}"
        ))));
    }
    let ws = &remotes.ws;
    let now = remotes.required_main().await?;
    ensure!(
        ws.is_ancestor(main, &now).await?,
        Unrecordable(format!("the merge of #{pr} is not on main: {main}"))
    );
    let lands = match by {
        By::Owner => {
            ensure!(
                ws.commit_exists(merge).await?,
                Unrecordable(format!("the merge commit of #{pr} is not on main: {merge}"))
            );
            let made = remotes.made(repo, merge).await?;
            if made.is_empty() && stated_member(hub, repo, pr, head, merge).await? {
                return Ok(Recorded::new(main, true, Versions::new()));
            }
            made
        }
        By::Followed => Vec::new(),
    };
    if let Some(land) = lands.first() {
        let Some(mut body) = brought(hub, ws, repo, (pr, head), merge, &lands).await? else {
            // Its own event is gone from EVT, or an operator set the attempt aside as missed.
            tracing::warn!(repo, pr, merge, "this lander's merge has no landed event");
            return Ok(Recorded::new(main, true, Versions::new()));
        };
        body["merge"] = json!({
            "merge_commit": merge,
            "resulting_main": now,
            "previous_main": land.base
        });
        state(hub, m, id, body).await?;
        return Ok(Recorded::new(main, true, Versions::new()));
    }
    // A reader takes the last landing stated for the present `main`. This one can
    // be stated after others that came later, so it names `main` as it is now.
    let shown = now.as_str();
    let (base, previous) = before(ws, main, head, &cursor.mains).await?;
    // Of a stack that came in one merge, the first one recorded names the units.
    let mut steps = match cursor.named.iter().any(|known| known == main) {
        true => Versions::new(),
        false => stepped(ws, (base.as_str(), main), &["units/".into()]).await?,
    };
    // A later merge that Forge told of first can have covered these steps.
    steps.retain(|unit, step| cursor.versions.get(unit) != Some(&*step));
    let mut units = gated(ws, file, repo, (main, shown), &steps).await?;
    // Two landings of one version of a unit are more than deploy can tell apart, so the
    // landing of a later step names it: that one reads its steps in the same way.
    let dirs = units.iter().map(|unit| format!("units/{}/", unit.unit));
    let dirs: Vec<_> = dirs.collect();
    if !dirs.is_empty() {
        let later = stepped(ws, (main, shown), &dirs).await?;
        units.retain(|unit| !later.contains_key(&unit.unit));
    }
    // The base can be below a landing of this lander, as when Forge told late of an older
    // merge. That landing names its units itself.
    let mut own = BTreeSet::new();
    for GateUnit { unit, .. } in &units {
        let step = &steps[unit];
        if step != main && own_landing(hub, remotes, repo, unit, step).await? {
            own.insert(unit.clone());
        }
    }
    units.retain(|unit| !own.contains(&unit.unit));
    steps.retain(|unit, _| units.iter().any(|named| named.unit == *unit));
    let mut body = json!({
        "merge": {"merge_commit": merge, "resulting_main": shown},
        "units": units,
        "mark": by.mark()
    });
    if previous {
        body["merge"]["previous_main"] = json!(base);
    }
    state(hub, m, id, body).await?;
    Ok(Recorded::new(main, true, steps))
}

/// The mark of another pull request that Forge names this lander's merge for. One whose
/// head came onto `main` inside that landing, as an earlier one of a stack (hgl-ai#4366),
/// landed as that one did. Any other was marked by hand. So is one that came with an
/// override whose record is gone, or its task would never end. The units are named by the
/// landing alone. `None`: the merge is its own landing.
async fn brought(
    hub: &dyn Hub,
    ws: &GitWorkspace,
    repo: &str,
    (pr, head): (u64, &str),
    merge: &str,
    lands: &[Made],
) -> Result<Option<Value>> {
    // Forge can report the common tip for another member of the same
    // train. That PR's event always uses its own merge ID.
    if lands.iter().any(|land| land.train.contains(&pr)) {
        return Ok(None);
    }
    let mut landing = None;
    for land in lands.iter().filter(|land| land.pr != pr) {
        let id = landed_id(repo, land.pr, merge);
        if stated(hub, &id, merge).await? {
            landing = Some(hub.fetch(&id).await?.context("lost landing")?);
            break;
        }
    }
    if landing.is_none() && lands.iter().any(|land| land.pr == pr) {
        return Ok(None);
    }
    // Each has the parents of the merge.
    let land = lands.first().context("no landing")?;
    let inside =
        ws.is_ancestor(head, &land.head).await? && !ws.is_ancestor(head, &land.base).await?;
    let by_hand = json!({"units": [], "mark": By::Owner.mark()});
    if !inside {
        return Ok(Some(by_hand));
    }
    let Some(landing) = landing else {
        // Only the mark on the forge tells of the landing.
        if lands.iter().all(|land| land.by == attempt::By::Rules) {
            return Ok(Some(json!({"units": [], "mark": "rules"})));
        }
        tracing::warn!(
            repo,
            pr,
            merge,
            "the override's record is gone: recorded as by hand"
        );
        return Ok(Some(by_hand));
    };
    let mark = landing.body.get("mark").cloned();
    let mut body = json!({"units": [], "mark": mark.unwrap_or(json!("rules"))});
    if let Some(record) = landing.body.get("override") {
        body["override"] = record.clone();
    }
    Ok(Some(body))
}

/// Publish the record of the merge that `m` tells of.
async fn state(hub: &dyn Hub, m: &Message, id: String, body: Value) -> Result<()> {
    let about = m.env.about.as_ref().context("missing merge target")?;
    let merge = body["merge"]["merge_commit"].as_str();
    let merge = merge.context("missing merge")?.to_owned();
    ensure!(
        schema::accepts("evt.lander.landed.v1", &body),
        Unrecordable("invalid landed event".into())
    );
    let event = Draft::new(LANDED, body)
        .id(id.clone())
        .about(hgl_ai_kit::About {
            repo: about.repo.clone(),
            pr: about.pr,
            issue: about.issue,
            head: about.head.clone(),
            ..Default::default()
        });
    if hub.publish(event).await?.duplicate {
        ensure!(stated(hub, &id, &merge).await?, "lost event {id}");
    }
    Ok(())
}

/// The units that one step of `main` changes, against its first parent.
async fn changed(ws: &GitWorkspace, step: &str) -> Result<BTreeSet<String>> {
    let parents = ws.parents_of(step).await?;
    Ok(match parents.first() {
        Some(first) => plan::units(&paths(ws, first, step).await?),
        None => BTreeSet::new(),
    })
}

/// The units that the steps of `main` from `base` to `main` change, of the steps that
/// touch `dirs`, each at the last one that does. That is the builder's version of the
/// unit: one that puts a unit back as it was is a new version of it.
async fn stepped(
    ws: &GitWorkspace,
    (base, main): (&str, &str),
    dirs: &[String],
) -> Result<Versions> {
    let range = format!("{base}..{main}");
    let mut args = vec!["rev-list", "--topo-order", "--first-parent", &range, "--"];
    args.extend(dirs.iter().map(String::as_str));
    let steps = ws.run_checked(&args, None, None).await?;
    let mut units = Versions::new();
    for step in steps.lines() {
        for unit in changed(ws, step).await? {
            units.entry(unit).or_insert_with(|| step.into());
        }
    }
    Ok(units)
}

/// Whether this step of `main` is a landing of this lander that names the unit. Forge need
/// not have told of it yet. One that is not stated is taken to name it: the saved attempt
/// states it, or its event was there and is gone.
async fn own_landing(
    hub: &dyn Hub,
    remotes: &Remotes,
    repo: &str,
    unit: &str,
    step: &str,
) -> Result<bool> {
    let lands = remotes.made(repo, step).await?;
    for land in &lands {
        let id = landed_id(repo, land.pr, step);
        if stated(hub, &id, step).await? {
            let landed = hub.fetch(&id).await?.context("lost landing")?;
            let mut rows = landed.body["units"].as_array().into_iter().flatten();
            return Ok(rows.any(|row| row["unit"] == unit));
        }
    }
    Ok(!lands.is_empty())
}

/// The versions that the recorded landing `id` named, where `cursor` lacks them: it is this
/// lander's own, its place was not saved, or the cursor began anew. The event tells of an
/// own landing also where the mark on the forge is lost, which [own_landing] needs.
async fn named_by(hub: &dyn Hub, remotes: &Remotes, cursor: &Cursor, id: &str) -> Result<Versions> {
    let mut versions = Versions::new();
    let landed = hub.fetch(id).await?.context("lost landing")?;
    let units = landed.body["units"].as_array().into_iter().flatten();
    let units: Vec<_> = units.filter_map(|row| row["unit"].as_str()).collect();
    if units.is_empty() {
        return Ok(versions);
    }
    let main = landed.body["merge"]["resulting_main"].as_str();
    let (main, ws) = (main.context("missing main")?, &remotes.ws);
    if !ws.commit_exists(main).await? {
        ws.fetch_ref_history(&remotes.forge, MAIN, "refs/hgl/main")
            .await?;
        if !ws.commit_exists(main).await? {
            // `main` was rewritten, and no merge on it has this version.
            return Ok(versions);
        }
    }
    for unit in units {
        let dir = format!("units/{unit}/");
        let args = ["rev-list", "--first-parent", main, "--", &dir];
        let steps = ws.run_checked(&args, None, None).await?;
        for step in steps.lines() {
            if !changed(ws, step).await?.contains(unit) {
                continue;
            }
            // Forge can tell again of a merge from before the last one that named it.
            let older = match cursor.versions.get(unit) {
                Some(known) => ws.is_ancestor(step, known).await?,
                None => false,
            };
            if !older {
                versions.insert(unit.into(), step.into());
            }
            break;
        }
    }
    Ok(versions)
}

/// The units that a step from `base` to `main` changed, each with its gate's platforms.
pub(crate) async fn touched(
    ws: &GitWorkspace,
    file: &Value,
    repo: &str,
    (base, main): (&str, &str),
) -> Result<Vec<GateUnit>> {
    let steps = stepped(ws, (base, main), &["units/".into()]).await?;
    gated(ws, file, repo, (main, main), &steps).await
}

/// These units of the merge that left `main`, each with its gate's platforms as the tree
/// of `shown` has them: `main`, or a later one.
/// No gate of this lander has judged their manifests. One that the landed event cannot
/// name does not hold up the others.
async fn gated(
    ws: &GitWorkspace,
    file: &Value,
    repo: &str,
    (main, shown): (&str, &str),
    steps: &Versions,
) -> Result<Vec<GateUnit>> {
    let units = steps.keys().cloned().collect();
    let mut units = required::touched(ws, file, repo, shown, units).await?;
    units.retain(|unit| {
        let body = json!({
            "merge": {"merge_commit": main, "resulting_main": main},
            "units": [unit],
            "mark": "followed"
        });
        let named = schema::accepts("evt.lander.landed.v1", &body);
        if !named {
            tracing::warn!(repo, main, unit = %unit.unit, "a unit of a merge cannot be named");
        }
        named
    });
    Ok(units)
}

/// Whether the merge is recorded, with whatever mark: a landing of this lander
/// keeps its own. The settings can have changed since, so the units are not
/// compared.
async fn stated(hub: &dyn Hub, id: &str, merge: &str) -> Result<bool> {
    let Some(m) = hub.fetch(id).await? else {
        return Ok(false);
    };
    ensure!(
        m.env.sender == "lander"
            && m.env.kind == LANDED
            && m.body["merge"]["merge_commit"] == merge,
        Unrecordable(format!("conflicting event {id}"))
    );
    Ok(true)
}

/// Forge can name the push tip for an earlier member. A replacement
/// primary can lack the v2 mark even after publication finished.
async fn stated_member(hub: &dyn Hub, repo: &str, pr: u64, head: &str, tip: &str) -> Result<bool> {
    let key = crate::journal::train_key(repo, tip)?;
    let Some(doc) = hub.doc_get(&key).await? else {
        return Ok(false);
    };
    let saved = doc.value;
    ensure!(
        saved["repo"] == repo && saved["tip"] == tip,
        "wrong train for {key}"
    );
    let members = saved["members"]
        .as_array()
        .context("missing train members")?;
    let Some(member) = members.iter().find(|m| m["pr"] == pr && m["head"] == head) else {
        return Ok(false);
    };
    let merge = member["merge"].as_str().context("missing member merge")?;
    let id = landed_id(repo, pr, merge);
    let Some(event) = hub.fetch(&id).await? else {
        let receipt = crate::journal::publication_key(repo, tip)?;
        let saved = hub.doc_get(&receipt).await?;
        let proof = saved.context("missing train landing")?;
        let row = json!({"pr":pr,"head":head,"merge":merge});
        let published = proof.value["members"].as_array();
        ensure!(
            proof.value["repo"] == repo
                && proof.value["tip"] == tip
                && published.is_some_and(|rows| rows.contains(&row)),
            "conflicting train publication {receipt}"
        );
        return Ok(true);
    };
    ensure!(
        event.env.sender == "lander"
            && event.env.kind == LANDED
            && event
                .env
                .about
                .as_ref()
                .is_some_and(|a| a.repo.as_deref() == Some(repo)
                    && a.pr == Some(pr)
                    && a.head.as_deref() == Some(head))
            && event.body["mark"] == "rules"
            && event.body["merge"]["merge_commit"] == merge
            && event.body["merge"]["resulting_main"] == tip,
        Unrecordable(format!("conflicting event {id}"))
    );
    Ok(true)
}

/// Whether this lander pushed the merge while it served the repository, and
/// has not stated it. The landing is stated from the saved attempt then.
async fn own_push(hub: &dyn Hub, repo: &str, merge: &str) -> Result<bool> {
    let doc = hub.doc_get(&dispatch_key(repo)?).await?;
    Ok(doc.is_some_and(|doc| {
        let raw = &doc.value;
        let names = |record: &Value| {
            record["staged"]["merge"] == merge
                || record["train"]["prefix"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|m| m["staged"]["merge"] == merge)
        };
        let attempt = &raw["attempt"];
        if names(attempt) && (attempt["state"] == "Dispatched" || attempt["state"] == "Landed") {
            return true;
        }
        // Until renewal settles the push, Forge may report the common
        // tip for any member, even one already published by its own ID.
        let pending = |id: &Value| {
            id.is_string()
                && (raw["dropping"]["request"] == *id
                    || raw["asks"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|a| a["under_way"] == true && a["request"] == *id))
        };
        for gate in [&raw["train_gate"], &raw["train_sent"]["train_gate"]] {
            if let Some(members) = gate["members"].as_array()
                && members.iter().any(|m| pending(&m["request"]))
                && members.iter().any(|m| m["staged"]["merge"] == merge)
            {
                return true;
            }
        }
        raw["drops"].as_array().into_iter().flatten().any(|drop| {
            pending(&drop["ask"]["request"])
                && drop["aside"]["outcome"] == "landed"
                && (drop["aside"]["merge"] == merge || names(&drop["confirmed"]))
        })
    }))
}

/// The commit that the merge is compared with, and whether it is known to be
/// `main` before it: Forge does not say. A merge commit of the head shows it.
/// Of a squash, a rebase or a fast-forward it is not known. Then it is the
/// newest recorded `main` below the merge, so what is named covers all since,
/// also where Forge told of a later merge first. Without one there is only the
/// first parent, which can name too few units: that is logged.
async fn before(
    ws: &GitWorkspace,
    main: &str,
    head: &str,
    mains: &[String],
) -> Result<(String, bool)> {
    let parents = ws.parents_of(main).await?;
    let first = parents.first();
    let first = first.with_context(|| Unrecordable("the merge has no parent".into()))?;
    if parents[1..].iter().any(|p| p == head) {
        return Ok((first.clone(), true));
    }
    for known in mains.iter().rev().filter(|known| *known != main) {
        if ws.is_ancestor(known, main).await? {
            return Ok((known.clone(), false));
        }
    }
    tracing::warn!(
        main,
        "no recorded main is below this merge: only its last commit is read for its units"
    );
    Ok((first.clone(), false))
}

/// The paths that differ, a rename by both names. No gate of ours let them in, so
/// one that is not UTF-8 is read as far as it can be: its unit still shows.
async fn paths(ws: &GitWorkspace, base: &str, main: &str) -> Result<BTreeSet<String>> {
    let args = [
        "diff",
        "-z",
        "--name-only",
        "--no-renames",
        "--ignore-submodules=none",
        "--no-ext-diff",
        base,
        main,
        "--",
    ];
    let out = ws.run_raw(&args, None, None).await?;
    ensure!(out.status.success(), "git diff failed");
    let list = String::from_utf8_lossy(&out.stdout);
    Ok(list.split_terminator('\0').map(String::from).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::HubError;

    /// A skip is for good, so no fault of the lander or of its surroundings offers it.
    #[test]
    fn only_a_fault_of_the_merge_names_the_way_past_it() {
        let example =
            include_bytes!("../../../contracts/forge/evt.forge.pr.v1.examples/ok/merged.json");
        let m = Message::decode(example, Place::new(hub::EVENTS, 1)).unwrap();
        let said = |e| waits(&m, "hgl-ai", e).to_string();
        let command = format!(
            "hgl-ai land override skip-merge hgl-ai#2412 {} --reason TEXT",
            m.env.id
        );
        let shown = said(anyhow::Error::msg(Unrecordable("not on main".into())));
        assert!(shown.starts_with("not on main"), "{shown}");
        assert!(shown.ends_with(&command), "{shown}");
        let denied = HubError::Denied {
            subject: LANDED.into(),
            who: "lander".into(),
        };
        let unreachable = HubError::Unreachable {
            url: "x".into(),
            reason: "y".into(),
        };
        for e in [
            denied.into(),
            unreachable.into(),
            HubError::Invalid("no".into()).into(),
            anyhow::anyhow!("git diff failed"),
            anyhow::Error::msg(Unsettled("an own push".into())),
        ] {
            let why = format!("{e:#}");
            assert_eq!(said(e), why);
        }
    }

    #[test]
    fn only_the_line_of_the_repository_itself_makes_it_followed() {
        let example = include_str!(
            "../../../contracts/lander/file.lander.landing.v1.examples/ok/followed-beside-served.json"
        );
        let mut file: Value = serde_json::from_str(example).unwrap();
        assert!(is_followed(&file, "hgl-ai"));
        assert!(!is_followed(&file, "hgl_std"));
        assert!(!is_followed(&file, "unknown"));
        file["github"]["gate"]["hgl-ai"]["followed"] = json!(false);
        assert!(!is_followed(&file, "hgl-ai"));
    }

    async fn tell(hub: &hgl_ai_kit::hub::memory::MemoryHub, pr: u64, main: &str) {
        let body = json!({"kind": "pull-request-merged",
            "merge": {"merge_commit": main, "resulting_main": main}});
        let about = hgl_ai_kit::About {
            repo: Some("demo".into()),
            pr: Some(pr),
            head: Some("e".repeat(40)),
            ..Default::default()
        };
        let event = Draft::new(PULLS, body).id(format!("pr-{pr}")).about(about);
        hub.connect("forge").publish(event).await.unwrap();
    }

    /// hgl-ai#4815: one read is bounded, and the next goes on where it stopped or failed.
    #[tokio::test]
    async fn the_mains_told_of_are_read_in_bounded_parts_and_none_is_lost() -> Result<()> {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let (first, last) = ("a".repeat(40), "b".repeat(40));
        tell(&hub, 1, &first).await;
        for n in 0..STEPS {
            let other = Draft::new("evt.forge.issue", json!({"number": n}));
            hub.connect("forge").publish(other).await?;
        }
        tell(&hub, 2, &last).await;
        let (own, mended) = (hub.connect("lander"), Mended::default());
        let mut mains = Mains::default();
        mains.read(&own, "demo", &mended).await?;
        assert!(!mains.whole() && mains.known().eq([&*first]));
        hub.cut(&format!("stream:{}", hub::EVENTS), 0);
        assert!(mains.read(&own, "demo", &mended).await.is_err());
        assert!(!mains.whole() && mains.known().eq([&*first]));
        mains.read(&own, "demo", &mended).await?;
        assert!(mains.whole() && mains.known().eq([&*first, &*last]));
        Ok(())
    }

    async fn set_aside(own: &dyn Hub, pr: u64) -> Result<()> {
        let skip = Skip {
            event: format!("pr-{pr}"),
            pr,
            by: "skip-1".into(),
            why: "a test".into(),
        };
        let skips = Skips { events: vec![skip] };
        own.doc_create(&skips_key("demo")?, json!(skips)).await?;
        Ok(())
    }

    fn known(mains: &Mains) -> BTreeSet<&str> {
        mains.known().collect()
    }

    /// hgl-ai#5259: the lander runs on while [look] reads the merges again from the start.
    /// `aged`: EVT no longer has any of them. `caught_up`: the first new record that is seen
    /// has come as far as the old one.
    #[tokio::test]
    async fn a_record_made_anew_hides_no_main_that_was_known() -> Result<()> {
        for (aged, caught_up) in [(false, false), (false, true), (true, false), (true, true)] {
            let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
            let [a, b, c, d] = ["a", "b", "c", "d"].map(|of| of.repeat(40));
            let (own, mended) = (hub.connect("lander"), Mended::default());
            tell(&hub, 1, &a).await;
            tell(&hub, 2, &b).await;
            let evt = own.stream_state("evt.>").await?;
            let mut cursor = Cursor::start(evt.created);
            cursor.add(&a, "pr-1");
            cursor.add(&b, "pr-2");
            cursor.through = evt.last;
            let key = By::Owner.key("demo")?;
            let mut revision = own.doc_create(&key, json!(cursor)).await?;
            // Not recorded yet when the record is lost.
            tell(&hub, 3, &c).await;
            tell(&hub, 4, &d).await;
            let mut mains = Mains::default();
            let all = BTreeSet::from([&*a, &*b, &*c, &*d]);
            mains.read(&own, "demo", &mended).await?;
            assert!(mains.whole() && known(&mains) == all);

            if aged {
                for seq in 1..=4 {
                    hub.remove(&Place::new(hub::EVENTS, seq));
                }
            }
            let mut anew = Cursor::start(evt.created);
            if !caught_up {
                for value in [json!("gone"), json!(anew)] {
                    revision = own.doc_update(&key, value, revision).await?;
                    mains.read(&own, "demo", &mended).await?;
                    assert!(mains.whole() && known(&mains) == all);
                }
            }
            // It has those that EVT still had, and the operator set the last one aside.
            set_aside(&own, 4).await?;
            if !aged {
                for (main, event) in [(&a, "pr-1"), (&b, "pr-2"), (&c, "pr-3")] {
                    anew.add(main, event);
                }
            }
            anew.through = 4;
            own.doc_update(&key, json!(anew), revision).await?;
            mains.read(&own, "demo", &mended).await?;
            assert!(mains.whole(), "{aged} {caught_up}");
            assert_eq!(known(&mains), BTreeSet::from([&*a, &*b, &*c]));
        }
        Ok(())
    }

    /// hgl-ai#5259: the record passes merges that it does not have, as EVT lost them first.
    #[tokio::test]
    async fn no_number_of_merges_that_the_record_lacks_is_forgotten() -> Result<()> {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let (own, mended) = (hub.connect("lander"), Mended::default());
        let mut cursor = Cursor::start(own.stream_state("evt.>").await?.created);
        let key = By::Owner.key("demo")?;
        let revision = own.doc_create(&key, json!(cursor)).await?;
        let main = |n: u64| format!("{n:040x}");
        let count = 2 * TOLD as u64 + 1;
        for n in 1..=count {
            tell(&hub, n, &main(n)).await;
        }
        let mut mains = Mains::default();
        mains.read(&own, "demo", &mended).await?;
        for n in 1..=count {
            hub.remove(&Place::new(hub::EVENTS, n));
        }
        cursor.through = count;
        own.doc_update(&key, json!(cursor), revision).await?;
        mains.read(&own, "demo", &mended).await?;
        assert!(mains.whole());
        let all: Vec<_> = (1..=count).map(main).collect();
        assert_eq!(known(&mains), all.iter().map(String::as_str).collect());
        Ok(())
    }

    /// hgl-ai#5259: the record had it, and cannot take it again, as `main` was rewritten. The
    /// event is gone before the new record is read here. Another one of a stack left the same
    /// `main`, and nobody set that aside.
    #[tokio::test]
    async fn setting_a_recorded_merge_aside_takes_only_what_its_event_told() -> Result<()> {
        let main = "a".repeat(40);
        // `named`: the old record names its events, as one from before does not.
        for (stack, named, stays) in [
            (vec!["pr-1"], true, false),
            (vec!["pr-1", "pr-2"], true, true),
            (vec!["pr-2"], true, true),
            (vec!["pr-1"], false, true),
        ] {
            let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
            let (own, mended) = (hub.connect("lander"), Mended::default());
            tell(&hub, 1, &main).await;
            tell(&hub, 2, &main).await;
            let evt = own.stream_state("evt.>").await?;
            let mut cursor = Cursor::start(evt.created);
            for event in &stack {
                cursor.add(&main, event);
            }
            cursor.through = evt.last;
            let mut old = json!(cursor);
            if !named {
                old.as_object_mut().unwrap().remove("events").unwrap();
            }
            let key = By::Owner.key("demo")?;
            let revision = own.doc_create(&key, old).await?;
            let mut mains = Mains::default();
            mains.read(&own, "demo", &mended).await?;
            assert_eq!(known(&mains), BTreeSet::from([&*main]));

            set_aside(&own, 1).await?;
            for seq in 1..=2 {
                hub.remove(&Place::new(hub::EVENTS, seq));
            }
            // The first look at it is before it has read anything, the next after the gap.
            let mut anew = Cursor::start(evt.created);
            let revision = own.doc_update(&key, json!(anew), revision).await?;
            mains.read(&own, "demo", &mended).await?;
            assert_eq!(!known(&mains).is_empty(), stays, "{stack:?} {named}");
            anew.through = evt.last;
            own.doc_update(&key, json!(anew), revision).await?;
            mains.read(&own, "demo", &mended).await?;
            assert!(mains.whole());
            assert_eq!(!known(&mains).is_empty(), stays, "{stack:?} {named}");
        }
        Ok(())
    }

    /// hgl-ai#5259: such a record can be read, and says less than it seems to.
    #[tokio::test]
    async fn a_damaged_list_of_events_hides_no_main() -> Result<()> {
        let [a, b] = ["a", "b"].map(|of| of.repeat(40));
        // The events of the first record and of the next one.
        for (first, next) in [
            (json!({&a: [], &b: []}), None),
            (json!({&a: ["pr-1"], &b: ["pr-1"]}), None),
            (json!({&a: ["pr-1"]}), Some(json!({&b: ["pr-1"]}))),
        ] {
            let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
            let (own, mended) = (hub.connect("lander"), Mended::default());
            tell(&hub, 1, &a).await;
            let evt = own.stream_state("evt.>").await?;
            let record = |events: &Value| {
                let mut value = json!(Cursor::start(evt.created));
                let mains: Vec<_> = events.as_object().unwrap().keys().collect();
                value["mains"] = json!(mains);
                value["told"] = json!(mains);
                value["through"] = json!(evt.last);
                value["events"] = events.clone();
                value
            };
            let key = By::Owner.key("demo")?;
            let revision = own.doc_create(&key, record(&first)).await?;
            let mut mains = Mains::default();
            mains.read(&own, "demo", &mended).await?;
            if let Some(next) = &next {
                own.doc_update(&key, record(next), revision).await?;
                mains.read(&own, "demo", &mended).await?;
            }
            assert!(mains.whole());
            assert_eq!(known(&mains), BTreeSet::from([&*a, &*b]), "{first}");
            set_aside(&own, 1).await?;
            mains.read(&own, "demo", &mended).await?;
            assert_eq!(known(&mains), BTreeSet::from([&*a, &*b]), "{first}");
        }
        Ok(())
    }

    /// hgl-ai#5259: the hub takes no document above its limit, and the place would stay.
    #[test]
    fn a_record_of_large_stacks_stays_small() {
        let main = |n: usize| format!("{n:040x}");
        for (stacked, named) in [(25, true), (128, false)] {
            let mut cursor = Cursor::start(Time::UNIX_EPOCH);
            for n in 0..TOLD {
                for pr in 0..stacked {
                    cursor.add(&main(n), &format!("{pr:064}"));
                }
            }
            assert_eq!(cursor.told.len(), TOLD);
            assert!((0..TOLD).all(|n| cursor.names(&main(n)) == named));
            assert!(json!(cursor).to_string().len() < 1 << 20);
        }
        // One with a damaged row gets no name by a later event.
        let mut cursor = Cursor::start(Time::UNIX_EPOCH);
        cursor.add(&main(0), "first");
        cursor.events.insert(main(0), BTreeSet::new());
        cursor.add(&main(0), "late");
        assert!(!cursor.names(&main(0)));
    }

    #[test]
    fn a_record_names_the_events_of_each_main_that_it_has() {
        let mut cursor = Cursor::start(Time::UNIX_EPOCH);
        let main = |n: usize| format!("{n:040x}");
        // From a record that named none: a later event does not stand for the first one.
        cursor.told.push(main(0));
        cursor.add(&main(0), "late");
        assert!(cursor.events.is_empty());
        for n in 1..=TOLD {
            cursor.add(&main(n), &format!("pr-{n}"));
        }
        cursor.add(&main(TOLD), "stacked");
        assert_eq!((cursor.told.len(), cursor.events.len()), (TOLD, TOLD));
        let last = BTreeSet::from([format!("pr-{TOLD}"), "stacked".into()]);
        assert_eq!(cursor.events[&main(TOLD)], last);
        cursor.add(&main(TOLD + 1), "next");
        assert!(!cursor.events.contains_key(&main(1)));
        assert_eq!(cursor.events.len(), TOLD);
    }

    /// hgl-ai#4815: more of them than the record of a merge is compared with.
    #[tokio::test]
    async fn a_start_knows_the_main_of_each_of_the_last_merges() -> Result<()> {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let own = hub.connect("lander");
        let mut cursor = Cursor::start(own.stream_state("evt.>").await?.created);
        let main = |n: usize| format!("{:040x}", n + 1);
        for n in 0..=TOLD {
            cursor.add(&main(n), &format!("pr-{n}"));
        }
        assert_eq!((cursor.mains.len(), cursor.told.len()), (MAINS, TOLD));
        own.doc_create(&By::Owner.key("demo")?, json!(cursor))
            .await?;
        let mut mains = Mains::default();
        mains.read(&own, "demo", &Mended::default()).await?;
        assert!(mains.whole());
        let known: BTreeSet<_> = mains.known().map(String::from).collect();
        assert!(!known.contains(&main(0)));
        assert!((1..=TOLD).all(|n| known.contains(&main(n))));
        Ok(())
    }
}
