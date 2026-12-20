//! State is a single writer. The stream position orders all folds, including
//! a delivery restored by unskip. There is no subscription to NOTE.
pub mod command;
mod fleet;
mod pipeline;
mod redact;
mod schema;
mod tasks;
mod thread;

use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    Changed, Ctx, Handled, Hub, HubError, Message, Override, Place, Service, Unit, WayOutcome,
    clock::utc_stamp, hub::EVENTS,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    sync::Arc,
};
use tokio::sync::Mutex;

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn rows(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn pick(v: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .filter_map(|&k| Some((k.to_owned(), v.get(k)?.clone())))
            .collect(),
    )
}
fn remove(v: &mut Value, keys: &[&str]) {
    if let Some(m) = v.as_object_mut() {
        for k in keys {
            m.remove(*k);
        }
    }
}
fn extend(dst: &mut Value, src: Value) {
    if let Value::Object(fields) = src {
        dst.as_object_mut().unwrap().extend(fields);
    }
}
fn list(v: &mut Value, k: &str, a: Vec<Value>) {
    if a.is_empty() {
        remove(v, &[k])
    } else {
        v[k] = Value::Array(a);
    }
}
pub fn token(s: &str) -> String {
    let mut key = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' {
            key.push(char::from(b))
        } else {
            write!(key, "_{b:02x}").unwrap();
        }
    }
    key
}
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct Task {
    repo: String,
    issue: u64,
}
impl Task {
    fn read(v: &Value) -> Option<Self> {
        let repo = v["repo"].as_str()?;
        let issue = v["issue"].as_u64()?;
        (hgl_ai_kit::hub::is_repo(repo) && issue > 0).then(|| Self {
            repo: repo.into(),
            issue,
        })
    }
    fn key(&self) -> String {
        format!("{}.{}", token(&self.repo), self.issue)
    }
    fn value(&self) -> Value {
        json!({"repo":self.repo,"issue":self.issue})
    }
}

struct Event<'a> {
    msg: &'a Message,
    kind: &'a str,
    unit: &'a str,
    b: &'a Value,
    about: Value,
    at: String,
    stamp: String,
    folded: Value,
}
impl<'a> Event<'a> {
    fn new(m: &'a Message, at: String) -> Self {
        Self {
            msg: m,
            kind: &m.env.kind,
            unit: m.env.kind.split('.').nth(1).unwrap(),
            b: &m.body,
            about: serde_json::to_value(&m.env.about).unwrap(),
            at,
            stamp: utc_stamp(m.env.time),
            folded: json!({"id":m.env.id,"place":m.place.seq}),
        }
    }
    fn task(&self) -> Option<Task> {
        if self.kind == "evt.forge.issue"
            || (self.kind == "evt.forge.comment" && self.about["pr"].is_null())
        {
            return Task::read(&json!({"repo":self.about["repo"],"issue":self.b["number"]}));
        }
        Task::read(&self.b["task"])
            .or_else(|| Task::read(&self.about))
            .or_else(|| Task::read(&self.b["seat"]))
    }
    fn pr(&self) -> Option<(String, u64)> {
        let repo = self.about["repo"].as_str().or(self.b["repo"].as_str())?;
        let pr = self.about["pr"].as_u64().or(self.b["pr"].as_u64())?;
        Some((repo.to_owned(), pr))
    }
    fn valid(&self) -> bool {
        let name = match self.kind.rsplit('.').next() {
            Some("up") => "up",
            Some("override") => "override-record",
            _ => self.kind,
        };
        if self.msg.place.stream != EVENTS
            || self.msg.place.seq == 0
            || !self.kind.starts_with("evt.")
            || !schema::accepts(&format!("{name}.v{}", self.msg.env.v), self.b)
        {
            return false;
        }
        if self.kind == "evt.lander.landed" {
            let good = |s: &str| hgl_ai_kit::hub::is_head(s) && s.bytes().any(|b| b != b'0');
            if !good(text(&self.about["head"]))
                || ["merge_commit", "previous_main", "resulting_main"]
                    .iter()
                    .filter_map(|k| self.b["merge"].get(k))
                    .any(|v| !good(text(v)))
            {
                return false;
            }
        }
        self.unit != "forge"
            || (text(&self.b["title"]).len() <= 1024 && text(&self.b["body"]).len() <= 262144)
    }
}

#[derive(Default)]
struct Picture {
    through: u64,
    ids: BTreeMap<String, u64>,
    docs: BTreeMap<String, Value>,
    dirty: BTreeSet<String>,
    work: BTreeMap<Task, tasks::Work>,
    table: pipeline::Table,
    fleet: fleet::Fleet,
    threads: BTreeMap<Task, thread::Thread>,
    running: BTreeMap<(String, String), Task>,
}
impl Picture {
    fn publish(&mut self, key: String, v: Value) {
        if self.docs.get(&key) != Some(&v) {
            self.dirty.insert(key.clone());
            self.docs.insert(key, v);
        }
    }
    async fn fold(&mut self, hub: &dyn Hub, e: &Event<'_>) -> Result<()> {
        self.through = e.msg.place.seq;
        if self.ids.contains_key(&e.msg.env.id) {
            return Ok(());
        }
        self.ids.insert(e.msg.env.id.clone(), self.through);
        let mut changes = BTreeMap::new();
        if e.kind.ends_with(".override")
            && e.b["way"] == "skip"
            && e.b["outcome"] == "done"
            && let Some(seq) = self.ids.get(text(&e.b["item"]["id"]))
            && let Some(doc) = hub.doc_get(&format!("doc.state.event.{seq:020}")).await?
        {
            self.fleet.skip(e, *seq, doc.value);
        }
        let mut tasks = self.fleet.fold(e, &mut changes);
        if let Some(t) = e.task() {
            tasks.insert(t);
        }
        if let Some(t) = self.table.fold(e, &mut changes) {
            tasks.insert(t);
        }
        // A completion need only name the work. The earlier progress
        // or start already associated it with the task.
        match e.kind {
            "evt.builder.progress" | "evt.tester.progress" | "evt.tester.run" => {
                let id = e.b["run"].as_str().unwrap_or(text(&e.b["work"]["id"]));
                let key = (e.unit.to_owned(), id.to_owned());
                if e.b["event"] == "ended" {
                    tasks.extend(self.running.remove(&key));
                } else if let Some(t) = e.task() {
                    self.running.insert(key, t);
                }
            }
            "evt.builder.built"
            | "evt.builder.not_run"
            | "evt.tester.verdict"
            | "evt.tester.not_run" => {
                for id in [&e.b["id"], &e.b["replaces"]]
                    .into_iter()
                    .filter_map(Value::as_str)
                {
                    tasks.extend(self.running.remove(&(e.unit.to_owned(), id.to_owned())));
                }
            }
            _ => {}
        }
        for t in tasks {
            let work = self.work.entry(t.clone()).or_default();
            work.fold(&t, e, &self.fleet, &self.table, &mut changes);
            if e.unit == "forge" {
                self.threads
                    .entry(t.clone())
                    .or_default()
                    .fold(&t, e, &mut changes);
            }
        }
        for (key, doc) in changes {
            self.publish(key, doc)
        }
        Ok(())
    }
}

// v2 cap::lifecycle::restore. The kit gives a durable stream and fetch by
// id, but no bounded history scan. An immutable place index survives the
// consumer's acknowledgement and gives rebuild its finite replay boundary.
async fn restore(hub: &dyn Hub) -> Result<Picture> {
    let mut picture = Picture::default();
    let mut keys = hub.doc_keys("doc.state.event.").await?;
    keys.sort();
    let mut history = Vec::new();
    for key in keys {
        let seq = key.rsplit('.').next().unwrap().parse()?;
        let doc = hub.doc_get(&key).await?.context("missing event")?;
        let msg = Message::decode(&serde_json::to_vec(&doc.value)?, Place::new(EVENTS, seq))
            .map_err(anyhow::Error::msg)?;
        let event = Event::new(&msg, utc_stamp(doc.created));
        // A review may predate the first event naming both numbers.
        if let (Some(k), Some(t)) = (event.pr(), event.task())
            && k.0 == t.repo
        {
            picture.table.links.entry(k).or_insert(t);
        }
        history.push((event.at, msg));
    }
    for (at, msg) in history {
        picture.fold(hub, &Event::new(&msg, at)).await?;
    }
    Ok(picture)
}

// v2 tasks::keep and coord::publish. Publish the timeline before its task,
// and parts before their count. A restart repairs any interrupted prefix.
async fn publish(hub: &dyn Hub, picture: &mut Picture) -> Result<()> {
    let mut keys: Vec<_> = picture.dirty.iter().collect();
    keys.sort_by_key(|k| {
        (
            k.starts_with("doc.state.task."),
            std::cmp::Reverse(k.matches('.').count()),
        )
    });
    for k in keys {
        let new = &picture.docs[k];
        match hub.doc_get(k).await? {
            Some(old) if old.value == *new => continue,
            Some(old) => {
                ensure!(
                    old.value["folded"]["place"].as_u64() <= new["folded"]["place"].as_u64(),
                    "newer fold already published"
                );
                hub.doc_update(k, new.clone(), old.revision).await?;
            }
            None => {
                hub.doc_create(k, new.clone()).await?;
            }
        }
    }
    picture.dirty.clear();
    Ok(())
}

#[derive(Default)]
pub struct Projector(Mutex<Option<Picture>>);

impl Projector {
    async fn apply(&self, hub: &dyn Hub, msg: &Message) -> Result<()> {
        let mut slot = self.0.lock().await;
        let key = format!("doc.state.event.{:020}", msg.place.seq);
        let rev = match hub.doc_create(&key, msg.to_json()).await {
            Ok(rev) => Some(rev),
            Err(HubError::Conflict { .. }) => {
                let indexed = hub.doc_get(&key).await?.context("missing event")?;
                ensure!(
                    indexed.value == msg.to_json(),
                    "EVT place reused by a different event"
                );
                None
            }
            Err(e) => return Err(e.into()),
        };
        let e = Event::new(msg, String::new());
        let mut picture = match slot.take() {
            Some(mut p)
                if msg.place.seq > p.through
                    && rev.is_some()
                    && !(e.task().is_some()
                        && e.pr().is_some_and(|k| p.table.orphans.contains(&k))) =>
            {
                let saved = hub.doc_get(&key).await?.context("event disappeared")?;
                p.fold(hub, &Event::new(msg, utc_stamp(saved.created)))
                    .await?;
                p
            }
            _ => restore(hub).await?,
        };
        publish(hub, &mut picture).await?;
        *slot = Some(picture);
        Ok(())
    }
    async fn rebuild(&self, hub: &dyn Hub, key: &str) -> Result<Changed> {
        let _guard = self.0.lock().await;
        let mut p = restore(hub).await?;
        let value = p.docs.remove(key).context("no events for that key")?;
        let old = hub.doc_get(key).await?;
        let revision = match &old {
            Some(d) if d.value == value => d.revision,
            Some(d) => hub.doc_update(key, value.clone(), d.revision).await?,
            None => hub.doc_create(key, value.clone()).await?,
        };
        Ok(Changed {
            before: old.map(|d| d.value),
            after: Some(value),
            revision: Some(revision.0),
            ..Default::default()
        })
    }
}
#[async_trait::async_trait]
impl Unit for Projector {
    async fn handle(&self, ctx: &Ctx, msg: &Message) -> Handled {
        if !Event::new(msg, String::new()).valid() {
            return Handled::Refused("invalid event".into());
        }
        match self.apply(ctx.hub.as_ref(), msg).await {
            Ok(()) => Handled::Done,
            Err(e) => Handled::Stuck(e.to_string()),
        }
    }
    async fn way(&self, ctx: &Ctx, req: &Message, ov: &Override) -> WayOutcome {
        if !schema::accepts("override.state.v1", &req.body) {
            return WayOutcome::Refused("invalid rebuild".into());
        }
        match self
            .rebuild(ctx.hub.as_ref(), ov.item.id.as_deref().unwrap_or_default())
            .await
        {
            Ok(c) => WayOutcome::Done(c),
            Err(e) => WayOutcome::Refused(e.to_string()),
        }
    }
}
pub async fn start(hub: Arc<dyn Hub>) -> hgl_ai_kit::hub::Result<hgl_ai_kit::Running> {
    // Repair interrupted writes even on a quiet stream. Do this before
    // announcing up so a deployed reader never races startup recovery.
    let mut picture = restore(hub.as_ref()).await.map_err(start_error)?;
    publish(hub.as_ref(), &mut picture)
        .await
        .map_err(start_error)?;
    Service::new("state", env!("CARGO_PKG_VERSION"), hub)
        .consume(&schema::events())
        .ways(&["rebuild"])
        .start(Projector(Mutex::new(Some(picture))))
        .await
}
fn start_error(e: anyhow::Error) -> HubError {
    e.downcast::<HubError>()
        .unwrap_or_else(|e| HubError::Invalid(e.to_string()))
}
