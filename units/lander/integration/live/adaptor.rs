//! The forge adaptor, played: it writes the risk evidence of a pull request
//! from the forge's events and answers `req.forge.refresh-risk`.
use super::*;
use futures::StreamExt;
use hgl_ai_kit::{Reply, hub};
use std::sync::Mutex;

type Change<T> = Arc<Mutex<Box<dyn FnMut(&mut T) + Send>>>;

fn unchanged<T>() -> Change<T> {
    Arc::new(Mutex::new(Box::new(|_| {})))
}

/// Where the adaptor finds what it published.
#[derive(Clone)]
pub(super) enum Events {
    Hub,
    /// Of a test that hands the lander its events without a hub.
    Given(Arc<Mutex<Vec<Message>>>),
}

#[derive(Clone)]
pub(super) struct Adaptor {
    pub hub: Arc<dyn Hub>,
    events: Events,
    pub asks: Arc<Mutex<Vec<Message>>>,
    /// Applied to each result before it is committed.
    pub result: Change<Value>,
    /// Applied to each reply. `None`: it is not sent.
    pub reply: Change<Option<Reply>>,
    attempts: Arc<Mutex<u64>>,
}

pub(super) struct Playing(tokio::task::JoinHandle<()>);

impl Drop for Playing {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) fn key(pr: u64) -> String {
    format!("doc.forge.risk.demo.{pr}")
}

pub(super) fn subject(repo: &str, number: u64, names: &[&str]) -> Value {
    json!({"full_repo":repo,"number":number,"labels":{"state":"known","names":names},
        "transitions":{"state":"known","latest":[]}})
}

/// The pull request closes the issue by this name, and it has moved since.
pub(super) fn closes_moved(doc: &mut Value, name: (&str, u64), issue: Value) {
    closes(doc, issue);
    let references = doc["read"]["closing"]["references"].as_array_mut().unwrap();
    let id = json!({"full_repo":name.0,"number":name.1});
    references.last_mut().unwrap()["named"] = id;
}

/// The task has moved and is this issue now.
pub(super) fn moves_task(doc: &mut Value, issue: Value) {
    let id = json!({"full_repo":issue["full_repo"],"number":issue["number"]});
    doc["read"]["task"]["to"] = id;
    doc["read"]["subjects"][1] = issue;
}

/// Make this issue one that the pull request closes.
pub(super) fn closes(doc: &mut Value, issue: Value) {
    let id = json!({"full_repo":issue["full_repo"],"number":issue["number"]});
    let read = &mut doc["read"];
    read["closing"]["references"]
        .as_array_mut()
        .unwrap()
        .push(json!({"named":id,"is":"issue","to":id}));
    read["subjects"].as_array_mut().unwrap().push(issue);
}

/// The result of one read, by the last of each fact in the events.
pub(super) fn document(repo: &str, pr: u64, head: &str, events: &[Message]) -> Value {
    let of = |m: &&Message| {
        let a = m.env.about.as_ref().unwrap();
        m.env.kind == "evt.forge.pr" && a.pr == Some(pr) && a.repo.as_deref() == Some(repo)
    };
    let mut forge: Vec<_> = events.iter().filter(|m| m.env.sender == "forge").collect();
    forge.sort_by_key(|m| m.place.seq);
    let full = format!("acme/{repo}");
    let pull = || forge.iter().copied().filter(of);
    let task = pull()
        .filter(|m| m.body["whole"].is_boolean())
        .filter_map(|m| m.env.about.as_ref()?.issue)
        .next_back();
    let push = pull().filter_map(|m| m.body["push"].as_u64()).max();
    // With no record of who removed it, a risk-high once seen stays unknown.
    let labels = |number: u64, sets: Vec<Vec<String>>| {
        let high = |names: &Vec<String>| names.iter().any(|n| n.eq_ignore_ascii_case("risk-high"));
        let now = sets.last().cloned().unwrap_or_default();
        let mut s = subject(&full, number, &[]);
        s["labels"]["names"] = json!(now);
        if sets.iter().any(high) && !high(&now) {
            s["transitions"] = json!({"state":"unknown","reason":"no record of a seen label"});
        }
        s
    };
    let sets = |ms: Vec<&Message>| {
        ms.iter()
            .filter_map(|m| serde_json::from_value(m.body["names"].clone()).ok())
            .collect::<Vec<Vec<String>>>()
    };
    let mut subjects = vec![labels(pr, sets(pull().collect()))];
    let mut bound = Value::Null;
    if let Some(n) = task {
        let id = json!({"full_repo":full,"number":n});
        bound = json!({"named":id,"is":"issue","to":id});
        let events = forge.iter().copied();
        let events = events.filter(|m| m.env.kind == "evt.forge.issue" && m.body["number"] == n);
        subjects.push(labels(n, sets(events.collect())));
    }
    let complete = |s: &Value| s["transitions"]["state"] == "known";
    // The tail of the whole stream, whoever published there.
    let through = events.iter().map(|m| m.place.seq).max().unwrap_or(0);
    json!({"repo":repo,"pr":pr,"state":"read","read":{
        "refresh":{"id":"rf-0","through":through,"causes":["event"]},
        "complete":task.is_some() && subjects.iter().all(complete),
        "full_repo":full,"head":head,
        "visit":push.map_or(json!({"by":"opened"}), |push| json!({"by":"push","push":push})),
        "revision":{"updated_at":"2026-12-22T08:00:00Z","fingerprint":"a".repeat(64)},
        "task":bound,"closing":{"state":"known","references":[]},"subjects":subjects}})
}

impl Adaptor {
    pub fn play(hub: Arc<dyn Hub>, events: Events) -> (Self, Playing) {
        let this = Self {
            hub,
            events,
            asks: Default::default(),
            result: unchanged(),
            reply: unchanged(),
            attempts: Default::default(),
        };
        let played = this.clone();
        let task = tokio::spawn(async move { played.answer().await.expect("played adaptor") });
        (this, Playing(task))
    }

    pub fn on_result(&self, f: impl FnMut(&mut Value) + Send + 'static) {
        *self.result.lock().unwrap() = Box::new(f);
    }

    pub fn on_reply(&self, f: impl FnMut(&mut Option<Reply>) + Send + 'static) {
        *self.reply.lock().unwrap() = Box::new(f);
    }

    pub fn asked(&self) -> usize {
        self.asks.lock().unwrap().len()
    }

    async fn events(&self) -> Result<Vec<Message>> {
        if let Events::Given(events) = &self.events {
            return Ok(events.lock().unwrap().clone());
        }
        let tail = self.hub.events_tail().await?.seq;
        let mut events = Vec::new();
        for seq in 1..=tail {
            events.extend(self.hub.read_at(&Place::new(hub::EVENTS, seq)).await?);
        }
        Ok(events)
    }

    /// One attempt: `refreshing`, the read, its result. Gives the revision
    /// and the refresh.
    pub async fn refresh(&self, pr: u64, head: &str, ask: Option<&str>) -> Result<(u64, String)> {
        let id = {
            let mut n = self.attempts.lock().unwrap();
            *n += 1;
            format!("rf-{n}")
        };
        let mut doc = document("demo", pr, head, &self.events().await?);
        let refresh = &mut doc["read"]["refresh"];
        refresh["id"] = json!(id);
        if let Some(ask) = ask {
            refresh["causes"] = json!(["asked"]);
            refresh["asks"] = json!([ask]);
        }
        let key = key(pr);
        let mut begun = json!({"repo":"demo","pr":pr,"state":"refreshing","refreshing":refresh});
        let revision = match self.hub.doc_get(&key).await? {
            None => self.hub.doc_create(&key, begun).await?,
            Some(old) => {
                begun["read"] = old.value["read"].clone();
                if !old.value["kept"].is_null() {
                    begun["kept"] = old.value["kept"].clone();
                }
                self.hub.doc_update(&key, begun, old.revision).await?
            }
        };
        (self.result.lock().unwrap())(&mut doc);
        let revision = self.hub.doc_update(&key, doc, revision).await?;
        Ok((revision.0, id))
    }

    async fn answer(&self) -> Result<()> {
        let mut requests = self.hub.requests("forge").await?;
        while let Some(delivery) = requests.next().await {
            let delivery = delivery?;
            let m = delivery.message.clone().unwrap();
            assert_eq!(m.env.kind, "req.forge.refresh-risk");
            let about = m.env.about.clone().unwrap();
            let (pr, head) = (about.pr.unwrap(), about.head.unwrap());
            let (revision, refresh) = self.refresh(pr, &head, Some(&m.env.id)).await?;
            let value = json!({"revision":revision,"refresh":refresh});
            let mut reply = Some(Reply::value(value));
            (self.reply.lock().unwrap())(&mut reply);
            self.asks.lock().unwrap().push(m.clone());
            if let Some(reply) = reply {
                self.hub.answer(&m, reply.body(&m.env.id)).await?;
            }
            delivery.ack().await?;
        }
        Ok(())
    }
}
