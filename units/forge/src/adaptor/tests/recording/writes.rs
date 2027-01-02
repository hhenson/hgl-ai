//! `req.forge.write`: v2's cases of `forge/write/conformance.rs` for the five writes that
//! it has, and what the key, the sender and a lost answer add.
use super::*;
use crate::http::{Method, Reply as Answered};
use futures::{FutureExt, future::BoxFuture};
use hgl_ai_kit::{Answer, Clock, Draft, Message, Place, Reply, ScriptedClock, State};
use std::collections::VecDeque;
use std::sync::Mutex as StdMutex;

const API: &str = "https://forge.example/api/v1/";
const FIRST: &str = "2026-12-18T00:00:00Z";
const WRITER: u64 = 7;

mod close;

/// What becomes of the next write.
#[derive(Clone, Copy)]
enum Fault {
    /// This answer, and nothing is made.
    Status(u16),
    /// It is made, and the answer is lost.
    Done,
    /// It never arrives.
    Lost,
    /// None: the fault is of a later write.
    Fine,
}

/// One repository on the forge.
pub(super) struct Board {
    writer: u64,
    issues: BTreeMap<u64, Value>,
    comments: BTreeMap<u64, Vec<Value>>,
    timeline: BTreeMap<u64, Vec<Value>>,
    waits: BTreeMap<u64, Vec<(String, u64)>>,
    /// What each issue of the repository `other` waits on. Any other number has no list
    /// there, as if dependencies were turned off.
    others: BTreeMap<u64, Vec<(String, u64)>>,
    labels: Vec<(u64, String)>,
    next: u64,
    /// The path of each read, and each write that came with its body.
    reads: Vec<String>,
    writes: Vec<(String, Value)>,
    faults: VecDeque<Fault>,
    /// Reads of what starts so fail.
    down: Option<&'static str>,
    /// A timeline answer with more rows than this is too large.
    largest: usize,
    /// The account may not set labels on a new issue.
    unlabelled: bool,
}

type Shared = Arc<StdMutex<Board>>;

impl Board {
    pub fn shared(issues: &[u64]) -> Shared {
        let names = [
            "ready",
            "priority",
            "triage",
            "codex",
            "risk:low",
            "risk:ordinary",
            "risk:sensitive",
            "risk-high",
        ];
        let labels = (1..).zip(names.map(String::from)).collect();
        Arc::new(StdMutex::new(Self {
            writer: WRITER,
            issues: issues.iter().map(|n| (*n, issue(*n))).collect(),
            comments: BTreeMap::new(),
            timeline: BTreeMap::new(),
            waits: BTreeMap::new(),
            others: issues.iter().map(|n| (*n, vec![])).collect(),
            labels,
            next: 100,
            reads: vec![],
            writes: vec![],
            faults: VecDeque::new(),
            down: None,
            largest: usize::MAX,
            unlabelled: false,
        }))
    }

    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn label(&self, id: &Value) -> Value {
        let own = self.labels.iter().find(|(own, _)| *id == *own).unwrap();
        json!({"id":own.0,"name":own.1})
    }

    fn names(&self, number: u64) -> Vec<String> {
        let labels = self.issues[&number]["labels"].as_array().unwrap();
        let name = |l: &Value| l["name"].as_str().unwrap().to_owned();
        labels.iter().map(name).collect()
    }

    /// The number of the newest issue.
    fn newest(&self) -> u64 {
        *self.issues.keys().next_back().unwrap()
    }

    fn set_labels(&mut self, number: u64, names: &[&str]) {
        let id = |name: &&str| self.labels.iter().find(|(_, n)| n == name).unwrap().0;
        let rows = names.iter().map(|n| json!({"id":id(n),"name":n}));
        let rows = rows.collect::<Vec<_>>();
        self.issues.get_mut(&number).unwrap()["labels"] = json!(rows);
    }

    fn record(&mut self, number: u64, mut row: Value) {
        row["id"] = json!(self.id());
        row["user"] = json!({"id":self.writer,"login":"writer"});
        self.timeline.entry(number).or_default().push(row);
    }

    fn read(&mut self, path: &str) -> Answered {
        self.reads.push(path.to_owned());
        if self.down.is_some_and(|down| path.starts_with(down)) {
            return Answered::new(503, "");
        }
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let parts = path.split('/').collect::<Vec<_>>();
        let number = |s: &str| s.parse::<u64>().unwrap();
        let rows = |rows: Vec<Value>| {
            Answered::new(200, json!(rows).to_string())
                .with_header("x-total-count", rows.len().to_string())
        };
        let one = |row: Option<&Value>| match row {
            Some(row) => Answered::new(200, row.to_string()),
            None => Answered::new(404, ""),
        };
        match parts[..] {
            ["labels"] => rows(
                self.labels
                    .iter()
                    .map(|(id, name)| json!({"id":id,"name":name}))
                    .collect(),
            ),
            ["issues"] => {
                assert!(query.starts_with("state=all&type=issues&since="), "{query}");
                rows(self.issues.values().cloned().collect())
            }
            ["issues", "comments", id] => {
                let id = number(id);
                one(self.comments.values().flatten().find(|c| c["id"] == id))
            }
            ["issues", n] => one(self.issues.get(&number(n))),
            ["issues", n, _] if !self.issues.contains_key(&number(n)) => Answered::new(404, ""),
            ["issues", n, "comments"] => {
                rows(self.comments.get(&number(n)).cloned().unwrap_or_default())
            }
            ["issues", n, "timeline"] => {
                // A row with no time is of now, and so after each `before`.
                let field = |name: &str| query.split('&').find_map(|part| part.strip_prefix(name));
                let (since, before) = (field("since="), field("before="));
                let recent = |row: &&Value| {
                    let at = row["updated_at"].as_str();
                    at.zip(since).is_none_or(|(at, since)| at >= since)
                        && before.is_none_or(|before| at.is_some_and(|at| at <= before))
                };
                let all = self.timeline.get(&number(n)).into_iter().flatten();
                timeline_page(&all.filter(recent).cloned().collect::<Vec<_>>(), query)
            }
            // As Forgejo: no count, and an empty page at the end.
            ["issues", n, "dependencies"] => dependencies(
                self.waits
                    .get(&number(n))
                    .map(Vec::as_slice)
                    .unwrap_or_default(),
                query,
            ),
            _ => panic!("unexpected read {path}"),
        }
    }

    fn write(&mut self, method: Method, path: &str, body: Value) -> crate::Result<Answered> {
        let what = format!("{} {path}", method.as_str());
        self.writes.push((what, body.clone()));
        let fault = self.faults.pop_front();
        let fault = fault.filter(|fault| !matches!(fault, Fault::Fine));
        match fault {
            Some(Fault::Status(status)) => return Ok(Answered::new(status, "")),
            Some(Fault::Lost) => return Err(crate::resp("write", "lost")),
            Some(Fault::Done | Fault::Fine) | None => (),
        }
        let reply = self.make(method, path, &body);
        match fault {
            Some(_) => Err(crate::resp("write", "lost reply")),
            None => Ok(reply),
        }
    }

    fn make(&mut self, method: Method, path: &str, body: &Value) -> Answered {
        let parts = path.split('/').collect::<Vec<_>>();
        let number = |s: &str| s.parse::<u64>().unwrap();
        let user = json!({"id":self.writer,"login":"writer"});
        match (method, &parts[..]) {
            (Method::Post, ["issues"]) => {
                let n = self.id();
                let ids = body["labels"].as_array().unwrap();
                let labels = ids.iter().filter(|_| !self.unlabelled);
                let labels = labels.map(|id| self.label(id)).collect::<Vec<_>>();
                let row = json!({"id":n,"number":n,"title":body["title"],"body":body["body"],
                    "state":"open","labels":labels,"user":user});
                self.issues.insert(n, row.clone());
                for label in labels {
                    self.record(n, json!({"type":"label","body":"1","label":label}));
                }
                Answered::new(201, row.to_string())
            }
            (Method::Post, ["issues", n, "comments"]) => {
                let n = number(n);
                // The forge writes the time in its own zone.
                let row = json!({"id":self.id(),"body":body["body"],"user":user,
                    "created_at":"2026-12-18T02:00:00+01:00"});
                self.comments.entry(n).or_default().push(row.clone());
                Answered::new(201, row.to_string())
            }
            (Method::Post, ["issues", n, "labels"]) => {
                let n = number(n);
                for id in body["labels"].as_array().unwrap() {
                    let label = self.label(id);
                    let row = self.issues.get_mut(&n).unwrap();
                    row["labels"].as_array_mut().unwrap().push(label.clone());
                    self.record(n, json!({"type":"label","body":"1","label":label}));
                }
                Answered::new(200, "[]")
            }
            (Method::Delete, ["issues", n, "labels", id]) => {
                let n = number(n);
                // As Forgejo: a name first.
                let named = self.labels.iter().find(|(_, name)| name == id);
                let id = named.map_or_else(|| number(id), |(id, _)| *id);
                let label = self.label(&json!(id));
                let row = self.issues.get_mut(&n).unwrap();
                let labels = row["labels"].as_array_mut().unwrap();
                labels.retain(|l| l["id"] != label["id"]);
                self.record(n, json!({"type":"label","body":"","label":label}));
                Answered::new(204, "")
            }
            (Method::Patch, ["issues", n]) => {
                let n = number(n);
                assert_eq!(*body, json!({"state":"closed"}));
                let row = self.issues.get_mut(&n).unwrap();
                // As Forgejo: one that is closed gets no second record.
                if row["state"] == "open" {
                    row["state"] = json!("closed");
                    self.record(n, json!({"type":"close"}));
                }
                Answered::new(201, self.issues[&n].to_string())
            }
            (Method::Patch, ["labels", id]) => {
                let id = number(id);
                let own = self.labels.iter_mut().find(|(own, _)| *own == id);
                own.unwrap().1 = body["name"].as_str().unwrap().to_owned();
                Answered::new(200, "{}")
            }
            (Method::Post | Method::Delete, ["issues", n, "dependencies"]) => {
                assert_eq!(body["owner"], "Owner");
                let on = (
                    body["repo"].as_str().unwrap().to_owned(),
                    body["index"].as_u64().unwrap(),
                );
                let other = json!({"number":on.1,
                    "repository":{"full_name":format!("Owner/{}", on.0)}});
                let set = method == Method::Post;
                let waits = self.waits.entry(number(n)).or_default();
                waits.retain(|w| *w != on);
                if set {
                    waits.push(on);
                }
                let kind = if set {
                    "add_dependency"
                } else {
                    "remove_dependency"
                };
                self.record(number(n), json!({"type":kind,"dependent_issue":other}));
                Answered::new(if set { 201 } else { 200 }, "{}")
            }
            _ => panic!("unexpected write {path}"),
        }
    }
}

fn dependencies(waits: &[(String, u64)], query: &str) -> Answered {
    let row = |(repo, n): &(String, u64)| json!({"id":n + 9000,"number":n,"repository":{"full_name":format!("Owner/{repo}")}});
    let page = query.ends_with("page=1");
    let own = waits.iter().filter(|_| page).map(row).collect::<Vec<_>>();
    Answered::new(200, json!(own).to_string())
}

/// The repository `name`, as this board has it.
pub(super) fn repository(name: &str, board: &Shared) -> ForgejoForge {
    let (own, board) = (format!("repos/Owner/{name}/"), board.clone());
    let script = Scripted::handler(API, move |req| {
        let mut board = board.lock().unwrap();
        assert!(req.authorization.is_some());
        let path = req.url.strip_prefix(API).unwrap();
        if path == "user" {
            return Ok(Answered::new(200, json!({"id":board.writer}).to_string()));
        }
        let Some(path) = path.strip_prefix(&own) else {
            // An issue of another repository is only read, for what it waits on.
            assert_eq!(req.method, Method::Get);
            let (path, query) = path.split_once('?').unwrap();
            let number = path.strip_suffix("/dependencies").unwrap();
            let number = number.rsplit('/').next().unwrap().parse::<u64>().unwrap();
            return Ok(match board.others.get(&number) {
                Some(waits) => dependencies(waits, query),
                None => Answered::new(404, ""),
            });
        };
        match req.method {
            Method::Get => {
                let reply = board.read(path);
                let rows = reply.header("x-total-count").map(|n| n.parse::<usize>());
                let rows = rows.map_or(0, |n| n.unwrap());
                if path.contains("/timeline?") && rows > board.largest {
                    return Err(crate::Error::ResponseTooLarge);
                }
                Ok(reply)
            }
            method => board.write(method, path, req.body.cloned().unwrap_or_default()),
        }
    });
    let mut repo = provider(Arc::new(script));
    repo.repo = name.into();
    repo
}

struct Rig {
    bus: MemoryHub,
    clock: ScriptedClock,
    board: Shared,
    ingress: Arc<Ingress>,
}

type Asked = BoxFuture<'static, Reply>;

/// Run it until it waits for the clock or the queue. The hub and the forge answer at once.
fn poll(asked: &mut Asked) -> Option<Reply> {
    tokio::task::unconstrained(asked.as_mut()).now_or_never()
}

impl Rig {
    fn new() -> Self {
        let (bus, clock) = MemoryHub::scripted();
        let board = Board::shared(&[12, 13]);
        let ingress = Self::service(&bus, &board, &["demo"]);
        Self {
            bus,
            clock,
            board,
            ingress,
        }
    }

    fn service(bus: &MemoryHub, board: &Shared, rows: &[&str]) -> Arc<Ingress> {
        let repo = repository("demo", board);
        let mut ingress = fixture(Arc::new(bus.connect(ROLE)), repo);
        Arc::get_mut(&mut ingress).unwrap().rows = binding::rows(rows);
        ingress
    }

    /// The program stops and starts again.
    fn restart(&mut self) {
        self.ingress = Self::service(&self.bus, &self.board, &["demo"]);
    }

    fn board<T>(&self, f: impl FnOnce(&mut Board) -> T) -> T {
        f(&mut self.board.lock().unwrap())
    }

    /// A request that waits five minutes.
    fn message(&self, id: &str, sender: &str, body: &Value) -> Message {
        let draft = Draft::new(write::KIND, body.clone()).v(2).id(id);
        let (mut env, body) = draft.stamp(sender, &self.clock);
        env.until = Some(self.clock.now() + chrono::Duration::minutes(5));
        let place = Place::new("REQ", 1);
        Message { env, body, place }
    }

    fn begin(&self, msg: Message) -> Asked {
        let ingress = self.ingress.clone();
        async move { write::answer(&ingress, ingress.hub.as_ref(), &msg).await }.boxed()
    }

    /// Its answer, with the clock moved for as long as it waits.
    fn end(&self, mut asked: Asked) -> Reply {
        for _ in 0..100 {
            if let Some(reply) = poll(&mut asked) {
                return reply;
            }
            self.clock.advance(chrono::Duration::seconds(5));
        }
        panic!("no answer after the request's time");
    }

    fn ask(&self, id: &str, sender: &str, body: &Value) -> Reply {
        self.end(self.begin(self.message(id, sender, body)))
    }

    fn done(&self, id: &str, sender: &str, body: &Value) -> Value {
        let reply = self.ask(id, sender, body);
        assert_eq!(reply.state, State::Done, "{body}: {reply:?}");
        reply.value.unwrap()
    }

    fn refused(&self, id: &str, sender: &str, body: &Value) -> String {
        let reply = self.ask(id, sender, body);
        assert_eq!(reply.state, State::Refused, "{body}: {reply:?}");
        reply.reason.unwrap()
    }

    fn writes(&self) -> Vec<String> {
        self.board(|b| b.writes.iter().map(|(what, _)| what.clone()).collect())
    }

    fn waited(&self) -> i64 {
        let start = ScriptedClock::at_epoch().now();
        (self.clock.now() - start).num_seconds()
    }
}

fn new_issue(key: &str, labels: &[&str]) -> Value {
    json!({"op":"create_issue","key":key,"repo":"demo","title":"Follow up","body":"details",
        "first_attempt":FIRST,"labels":labels})
}

fn comment(key: &str, number: u64) -> Value {
    json!({"op":"post_comment","key":key,"repo":"demo","number":number,"body":"findings"})
}

fn label(op: &str, key: &str, label: &str) -> Value {
    json!({"op":op,"key":key,"repo":"demo","number":12,"label":label})
}

fn rename(key: &str, from: &str, to: &str) -> Value {
    json!({"op":"rename_label","key":key,"repo":"demo","from":from,"to":to})
}

fn wait(op: &str, key: &str) -> Value {
    json!({"op":op,"key":key,"issue":{"repo":"demo","number":12},
        "waits_on":{"repo":"other","number":12}})
}

fn on_other() -> (String, u64) {
    ("other".into(), 12)
}

/// Each op, with the one write that makes it.
fn each() -> [(Value, &'static str); 7] {
    [
        (new_issue("k", &["triage"]), "POST issues"),
        (comment("k", 12), "POST issues/12/comments"),
        (label("add_label", "k", "priority"), "POST issues/12/labels"),
        (
            label("remove_label", "k", "ready"),
            "DELETE issues/12/labels/1",
        ),
        (rename("k", "codex", "Up next"), "PATCH labels/4"),
        (wait("set_dependency", "k"), "POST issues/12/dependencies"),
        (
            wait("remove_dependency", "k"),
            "DELETE issues/12/dependencies",
        ),
    ]
}

/// A forge where each of [`each`] changes something.
fn prepared(op: &Value) -> Rig {
    let rig = Rig::new();
    rig.board(|b| {
        b.set_labels(12, &["ready"]);
        if op["op"] == "remove_dependency" {
            b.waits.insert(12, vec![on_other()]);
        }
    });
    rig
}

fn is_result(value: &Value) {
    let dir = contracts();
    let errors = contract::check(&[dir.path().to_owned()], "forge-write-result.v1", value);
    assert!(errors.is_empty(), "{value}: {errors:?}");
}

#[tokio::test(start_paused = true)]
async fn each_write_is_made_once_for_its_key_and_read_back() {
    for (body, write) in each() {
        let mut rig = prepared(&body);
        let value = rig.done("a", "operator", &body);
        is_result(&value);
        assert_eq!((&value["op"], &value["key"]), (&body["op"], &json!("k")));
        assert_eq!(rig.writes(), [write]);
        // The copy of the issues reads what was written on, whether a webhook comes or not.
        let on = match body["op"].as_str().unwrap() {
            "create_issue" => value["number"].as_u64(),
            "rename_label" => None,
            _ => Some(12),
        };
        let on: Vec<_> = on.into_iter().map(|n| ("demo".to_owned(), n)).collect();
        assert_eq!(rig.ingress.find.take_heard(), on, "{body}");
        // The same request again, also after a restart.
        rig.restart();
        let again = rig.ask("a", "operator", &body);
        assert!(again.repeated, "{body}");
        assert_eq!(again.value.as_ref(), Some(&value));
        // The same write under another request id, and in version 1.
        let mut other = value.clone();
        if body["op"] == "create_issue" {
            assert_eq!(value["created"], true);
            other["created"] = json!(false);
        }
        let mut msg = rig.message("b", "operator", &body);
        if body.get("waits_on").is_none() {
            msg.env.v = 1;
        }
        let again = rig.end(rig.begin(msg));
        assert_eq!((again.repeated, again.value), (false, Some(other)));
        assert_eq!(rig.writes(), [write]);
        assert_eq!(rig.waited(), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn each_write_is_on_the_forge_as_asked() {
    let rig = Rig::new();
    let made = rig.done("a", "release", &new_issue("rel:1", &["triage"]));
    let number = made["number"].as_u64().unwrap();
    rig.board(|b| {
        let row = &b.issues[&number];
        assert_eq!(row["title"], "Follow up");
        assert_eq!(row["body"], "details\n\n<!-- hgl-ai-key:rel:1 -->\n");
        assert_eq!(b.names(number), ["triage"]);
    });
    let posted = rig.done("b", "bridge.host-a", &comment("c", 12));
    assert_eq!(posted["outcome"], "posted");
    assert_eq!(posted["created_at"], "2026-12-18T01:00:00Z");
    rig.board(|b| {
        let text = "findings\n\n<!-- hgl-ai-key:c -->\n";
        assert_eq!(b.comments[&12][0]["body"], text);
    });
    let add = label("add_label", "l", "priority");
    rig.done("c", "bridge.host-a", &add);
    rig.done("d", "bridge.host-a", &rename("r", "codex", "Up next"));
    let set = rig.done("e", "operator", &wait("set_dependency", "w"));
    assert_eq!(set["present"], true);
    assert_eq!(set["waits_on"], json!({"repo":"other","number":12}));
    rig.board(|b| {
        assert!(b.names(12).contains(&"priority".to_owned()));
        assert_eq!(b.labels[3].1, "Up next");
        assert_eq!(b.waits[&12], [on_other()]);
    });
    let taken = rig.done("f", "operator", &wait("remove_dependency", "w2"));
    assert_eq!(taken["present"], false);
    // What is so already is written by nobody.
    let writes = rig.writes().len();
    rig.done("g", "bridge.host-a", &label("add_label", "l2", "priority"));
    rig.done("h", "bridge.host-a", &label("remove_label", "l3", "codex"));
    rig.done("i", "operator", &wait("remove_dependency", "w3"));
    assert_eq!(rig.writes().len(), writes);
}

#[tokio::test(start_paused = true)]
async fn another_write_under_a_key_is_refused_and_nothing_is_written() {
    let rig = Rig::new();
    let first = comment("k", 12);
    rig.done("a", "bridge.host-a", &first);
    let mut text = first.clone();
    text["body"] = json!("other findings");
    let mut field = first.clone();
    field["note"] = json!("a field that no contract names");
    for (sender, body) in [
        ("bridge.host-a", text),
        ("bridge.host-a", field),
        ("bridge.host-a", comment("k", 13)),
        ("bridge.host-a", new_issue("k", &[])),
        ("bridge.host-b", first.clone()),
        ("operator", first),
    ] {
        let why = rig.refused("b", sender, &body);
        assert!(why.contains("the key names another write"), "{why}");
    }
    assert_eq!(rig.writes().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_sender_is_refused_before_its_key_is_looked_up() {
    let set = wait("set_dependency", "k");
    let owners = |body: &Value| ("owner", body.clone());
    let mut cases = vec![
        ("lander", comment("k", 12)),
        ("coordinator", new_issue("k", &[])),
        ("bridge", comment("k", 12)),
        ("release", set.clone()),
        ("bridge.host-a", set.clone()),
        ("bridge.host-a", wait("remove_dependency", "k")),
        owners(&set),
        owners(&new_issue("k", &["Ready"])),
        owners(&new_issue("k", &["triage", "priority"])),
        owners(&new_issue("k", &["risk:low"])),
        owners(&label("add_label", "k", "ready")),
        owners(&label("remove_label", "k", "codex")),
        owners(&rename("k", "codex", "Up next")),
    ];
    // Neither lowers a risk without the owner's thread, whoever asks.
    for sender in ["operator", "release", "bridge.host-a"] {
        for body in [
            new_issue("k", &["Risk:Low"]),
            label("add_label", "k", "risk:low"),
            label("remove_label", "k", "risk-high"),
            label("remove_label", "k", "Risk:Sensitive"),
            label("remove_label", "k", "tier-3"),
            rename("k", "risk-high", "codex-high"),
            rename("k", "codex", "risk:low"),
        ] {
            cases.push((sender, body));
        }
    }
    let rig = Rig::new();
    for (sender, body) in &cases {
        let mut msg = rig.message("a", sender, body);
        // What the envelope claims of a role changes nothing.
        msg.env.role = Some("controller".into());
        let reply = rig.end(rig.begin(msg));
        assert_eq!(reply.state, State::Refused, "{sender} {body}");
    }
    assert!(rig.board(|b| b.reads.is_empty() && b.writes.is_empty()));
    let keys = rig.ingress.hub.doc_keys("doc.forge.write.").await.unwrap();
    assert!(keys.is_empty());
}

#[tokio::test(start_paused = true)]
async fn owner_has_its_three_writes_and_a_thread_lowers_a_risk() {
    let rig = Rig::new();
    rig.board(|b| b.set_labels(12, &["risk-high"]));
    rig.done("a", "owner", &new_issue("k1", &["triage"]));
    rig.done("b", "owner", &comment("k2", 12));
    rig.done("c", "owner", &label("add_label", "k3", "priority"));
    rig.done("d", "owner", &label("remove_label", "k4", "priority"));
    for (key, body) in [
        ("k5", label("remove_label", "k5", "risk-high")),
        ("k6", label("add_label", "k6", "risk:low")),
    ] {
        let mut body = body;
        body["thread"] = json!("q-1");
        rig.done(key, "bridge.host-a", &body);
    }
    assert_eq!(rig.board(|b| b.names(12)), ["risk:low"]);
    // Blanks name no thread.
    for (key, op, name) in [
        ("k8", "remove_label", "risk-high"),
        ("k9", "add_label", "risk:low"),
    ] {
        let mut body = label(op, key, name);
        body["thread"] = json!(" \t ");
        let why = rig.refused(key, "bridge.host-a", &body);
        assert!(why.contains("name the thread"), "{why}");
    }
    // To raise it needs no word of the owner.
    let raise = label("add_label", "k7", "risk:sensitive");
    rig.done("k7", "bridge.host-a", &raise);
}

#[tokio::test(start_paused = true)]
async fn integration_makes_only_an_unlabelled_issue() {
    let rig = Rig::new();
    let close = json!({"op":"close_issue","key":"k","repo":"demo","number":12,"comment":"no"});
    let refused = [
        (2, new_issue("k", &["triage"])),
        (2, new_issue("k", &["ready"])),
        (2, new_issue("k", &[""])),
        (2, comment("k", 12)),
        (2, label("add_label", "k", "priority")),
        (2, label("remove_label", "k", "ready")),
        (2, rename("k", "codex", "Up next")),
        (2, wait("set_dependency", "k")),
        (2, wait("remove_dependency", "k")),
        (3, close),
    ];
    for (v, body) in &refused {
        let mut msg = rig.message("a", "integration", body);
        msg.env.v = *v;
        msg.env.role = Some("triage".into());
        let reply = rig.end(rig.begin(msg));
        assert_eq!(reply.state, State::Refused, "{body}");
    }
    assert!(rig.board(|b| b.reads.is_empty() && b.writes.is_empty()));
    let keys = rig.ingress.hub.doc_keys("doc.forge.write.").await.unwrap();
    assert!(keys.is_empty());

    let unlabelled = new_issue("k1", &[]);
    let made = rig.done("a", "integration", &unlabelled);
    is_result(&made);
    assert_eq!(made["created"], true);
    let number = made["number"].as_u64().unwrap();
    assert!(rig.board(|b| b.names(number).is_empty()));
    let again = rig.done("b", "integration", &unlabelled);
    assert_eq!(again["number"], made["number"]);
    assert_eq!(again["created"], false);
    assert_eq!(rig.writes(), ["POST issues"]);

    // Absent `labels` is also empty.
    let mut omitted = new_issue("k2", &[]);
    omitted.as_object_mut().unwrap().remove("labels");
    let second = rig.done("c", "integration", &omitted);
    assert_eq!(second["created"], true);
    assert_eq!(rig.writes(), ["POST issues", "POST issues"]);

    // Even for a bound key, a refused op is checked before the key is looked up.
    let why = rig.refused("d", "integration", &new_issue("k1", &["ready"]));
    assert!(why.contains("a new issue a label"), "{why}");
    let why = rig.refused("e", "integration", &comment("k1", 12));
    assert!(why.contains("a new issue only"), "{why}");
    assert_eq!(rig.writes(), ["POST issues", "POST issues"]);
}

#[tokio::test(start_paused = true)]
async fn what_is_no_valid_write_is_refused_before_anything_is_read() {
    let rig = Rig::new();
    let mut cases = vec![
        json!({"op":"close_issue","key":"k","repo":"demo","number":12}),
        json!({"op":"post_comment","key":"a b","repo":"demo","number":12,"body":"x"}),
        json!({"op":"set_dependency","key":"k","issue":{"repo":"demo","number":12},
            "waits_on":{"repo":"Demo","number":12}}),
    ];
    let mut elsewhere = comment("k", 12);
    elsewhere["repo"] = json!("unknown");
    cases.push(elsewhere);
    let mut time = new_issue("k", &[]);
    time["first_attempt"] = json!("2026-13-41T00:00:00Z");
    cases.push(time);
    // A name that would change which request is made (v2's conformance case).
    for bad in ["a/b", "a?b", "a#b", "a%2Fb", "..", ".", "a\nb", "a\\b"] {
        cases.push(label("add_label", "k", bad));
        cases.push(label("remove_label", "k", bad));
        cases.push(rename("k", bad, "x"));
        cases.push(rename("k", "codex", bad));
    }
    for body in &cases {
        rig.refused("a", "operator", body);
    }
    let mut msg = rig.message("a", "operator", &comment("k", 12));
    msg.env.v = 4;
    assert_eq!(rig.end(rig.begin(msg)).state, State::Refused);
    // A dependency is not in version 1.
    let mut msg = rig.message("a", "operator", &wait("set_dependency", "k"));
    msg.env.v = 1;
    assert_eq!(rig.end(rig.begin(msg)).state, State::Refused);
    assert!(rig.board(|b| b.reads.is_empty() && b.writes.is_empty()));
}

#[tokio::test(start_paused = true)]
async fn a_lost_answer_is_read_from_the_forge() {
    for (body, write) in each() {
        let rig = prepared(&body);
        rig.board(|b| b.faults.push_back(Fault::Done));
        let value = rig.done("a", "operator", &body);
        is_result(&value);
        assert_eq!(rig.writes(), [write]);
        assert_eq!(rig.waited(), 5);
    }
}

#[tokio::test(start_paused = true)]
async fn a_write_that_never_arrived_is_made_again_only_once_it_cannot_arrive() {
    for (body, write) in each() {
        // An error of the forge can follow a write, so it proves nothing either.
        for fault in [Fault::Lost, Fault::Status(502)] {
            let rig = prepared(&body);
            rig.board(|b| b.faults.push_back(fault));
            let mut asked = rig.begin(rig.message("a", "operator", &body));
            for _ in 0..24 {
                assert!(poll(&mut asked).is_none());
                assert_eq!(rig.writes(), [write]);
                rig.clock.advance(chrono::Duration::seconds(5));
            }
            assert_eq!(rig.end(asked).state, State::Done);
            assert_eq!(rig.writes(), [write, write]);
            assert_eq!(rig.waited(), 120);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_at_any_point_makes_no_second_write() {
    for (body, write) in each() {
        // The key is bound by the first write of the document. Then come: about to be
        // sent, taken by the forge, and confirmed.
        for at in 1..=3 {
            let mut rig = prepared(&body);
            let key = format!("doc.forge.write.{}", crate::fact::digest("k"));
            rig.bus.cut(&key, at);
            let msg = rig.message("a", "operator", &body);
            let mut asked = rig.begin(msg.clone());
            assert!(poll(&mut asked).is_none(), "{body} {at}");
            assert_eq!(rig.writes().len(), usize::from(at > 1));
            drop(asked);
            rig.restart();
            // The hub gives the request again.
            let reply = rig.end(rig.begin(msg));
            assert_eq!(reply.state, State::Done, "{body} {at}: {reply:?}");
            let value = reply.value.unwrap();
            is_result(&value);
            if body["op"] == "create_issue" {
                // This request made it, though the program stopped since.
                assert_eq!(value["created"], true, "{at}");
            }
            assert_eq!(rig.writes(), [write], "{body} {at}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_change_that_somebody_took_back_since_is_not_made_again() {
    for (body, write) in each() {
        let op = body["op"].as_str().unwrap();
        if !op.ends_with("_label") && !op.ends_with("_dependency") || op == "rename_label" {
            continue;
        }
        let mut rig = prepared(&body);
        // More than one page of the timeline came before it.
        rig.board(|b| {
            for _ in 0..60 {
                b.record(12, json!({"type":"comment"}));
            }
        });
        let key = format!("doc.forge.write.{}", crate::fact::digest("k"));
        rig.bus.cut(&key, 2);
        let msg = rig.message("a", "operator", &body);
        assert!(poll(&mut rig.begin(msg.clone())).is_none());
        rig.board(|b| match op {
            "add_label" | "remove_label" => b.set_labels(12, &["ready"]),
            "set_dependency" => b.waits.clear(),
            _ => drop(b.waits.insert(12, vec![on_other()])),
        });
        rig.restart();
        let reply = rig.end(rig.begin(msg));
        assert_eq!(reply.state, State::Done, "{op}: {reply:?}");
        assert_eq!(rig.writes(), [write]);
        if op.ends_with("_dependency") {
            assert_eq!(reply.value.unwrap()["present"], op == "remove_dependency");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_set_that_is_asked_again_after_a_remove_says_that_the_wait_is_gone() {
    let rig = Rig::new();
    let set = wait("set_dependency", "k1");
    assert_eq!(rig.done("a", "operator", &set)["present"], true);
    rig.done("b", "operator", &wait("remove_dependency", "k2"));
    assert_eq!(rig.done("c", "operator", &set)["present"], false);
    assert_eq!(rig.writes().len(), 2);
    let new = wait("set_dependency", "k3");
    assert_eq!(rig.done("d", "operator", &new)["present"], true);
}

#[tokio::test(start_paused = true)]
async fn a_forge_that_fails_holds_back_the_writes_on_that_issue_only() {
    let rig = Rig::new();
    rig.board(|b| b.down = Some("issues/12/"));
    let begin = |id: &str, body: &Value| rig.begin(rig.message(id, "operator", body));
    let mut first = begin("a", &comment("k1", 12));
    let mut second = begin("b", &label("add_label", "k2", "priority"));
    assert!(poll(&mut first).is_none());
    assert!(poll(&mut second).is_none());
    // Another issue, a new one and the repository's labels do not wait.
    for (id, body) in [
        ("c", comment("k3", 13)),
        ("d", new_issue("k4", &[])),
        ("e", rename("k5", "codex", "Up next")),
    ] {
        let reply = poll(&mut begin(id, &body)).expect("it waits");
        assert_eq!(reply.state, State::Done);
    }
    let check = rig.ingress.writes.check();
    assert_eq!(check.level, hgl_ai_kit::Level::Warn);
    assert!(
        check.detail.contains("post_comment on demo#12 waits"),
        "{}",
        check.detail
    );
    rig.board(|b| b.down = None);
    let made = rig.writes().len();
    // The second one keeps its place.
    assert!(poll(&mut second).is_none());
    rig.clock.advance(chrono::Duration::seconds(5));
    assert!(poll(&mut second).is_none());
    assert_eq!(poll(&mut first).unwrap().state, State::Done);
    assert_eq!(poll(&mut second).unwrap().state, State::Done);
    let writes = rig.writes()[made..].to_vec();
    assert_eq!(writes, ["POST issues/12/comments", "POST issues/12/labels"]);
    assert_eq!(rig.ingress.writes.check().level, hgl_ai_kit::Level::Ok);
}

#[tokio::test(start_paused = true)]
async fn a_request_ends_with_its_time_and_the_same_key_goes_on() {
    let rig = Rig::new();
    let body = comment("k", 12);
    rig.board(|b| {
        b.faults.push_back(Fault::Done);
        b.down = Some("issues/12/");
    });
    // Nothing can be read, so nothing is written.
    let why = rig.refused("a", "operator", &body);
    assert!(why.contains("Ask again under the same key"), "{why}");
    assert!(rig.writes().is_empty());
    // One that is behind it in the queue ends too.
    let mut first = rig.begin(rig.message("b", "operator", &body));
    assert!(poll(&mut first).is_none());
    let mut late = rig.message("c", "operator", &comment("k2", 12));
    late.env.until = Some(rig.clock.now() + chrono::Duration::seconds(5));
    let mut behind = rig.begin(late);
    assert!(poll(&mut behind).is_none());
    rig.clock.advance(chrono::Duration::seconds(5));
    assert_eq!(poll(&mut behind).unwrap().state, State::Refused);
    drop(first);
    rig.board(|b| b.down = None);
    assert_eq!(rig.done("d", "operator", &body)["outcome"], "posted");
    assert_eq!(rig.writes().len(), 1);
    // Given again after a stop, late, and nothing was begun under its key.
    let mut over = rig.message("e", "operator", &comment("k3", 12));
    over.env.until = Some(rig.clock.now());
    assert_eq!(rig.end(rig.begin(over)).state, State::Refused);
    assert_eq!(rig.writes().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_proves_no_write_is_told_apart() {
    // Put off: made at the next look, with no wait for one in flight.
    for status in [421, 425, 429] {
        let rig = Rig::new();
        rig.board(|b| b.faults.push_back(Fault::Status(status)));
        rig.done("a", "operator", &comment("k", 12));
        assert_eq!((rig.writes().len(), rig.waited()), (2, 5));
    }
    // Refused: the same again is asked of the forge again.
    let rig = Rig::new();
    rig.board(|b| b.faults.push_back(Fault::Status(422)));
    let body = new_issue("k", &[]);
    let why = rig.refused("a", "operator", &body);
    assert!(why.contains("HTTP 422"), "{why}");
    assert_eq!(rig.done("b", "operator", &body)["created"], true);
    assert_eq!((rig.writes().len(), rig.waited()), (2, 0));
    // v2: a comment that the account may not make is no error.
    for status in [401, 403, 404, 423] {
        let rig = Rig::new();
        rig.board(|b| b.faults.push_back(Fault::Status(status)));
        for id in ["a", "b"] {
            let value = rig.done(id, "operator", &comment("k", 12));
            is_result(&value);
            assert_eq!(value["outcome"], "declined");
        }
        assert_eq!(rig.writes().len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn the_request_that_made_an_issue_says_so_also_after_another_was_answered() {
    let mut rig = Rig::new();
    let body = new_issue("k", &["triage"]);
    // It is made, and the program stops before that is saved.
    rig.bus
        .cut(&format!("doc.forge.write.{}", crate::fact::digest("k")), 2);
    let first = rig.message("a", "operator", &body);
    assert!(poll(&mut rig.begin(first.clone())).is_none());
    rig.restart();
    assert_eq!(rig.done("b", "operator", &body)["created"], false);
    let reply = rig.end(rig.begin(first));
    assert_eq!(reply.value.unwrap()["created"], true);
    assert_eq!(rig.done("b", "operator", &body)["created"], false);
    assert_eq!(rig.writes(), ["POST issues"]);
}

#[tokio::test(start_paused = true)]
async fn a_write_that_arrives_after_a_later_one_was_put_off_is_this_requests() {
    let rig = Rig::new();
    rig.board(|b| b.faults.extend([Fault::Lost, Fault::Status(429)]));
    let mut asked = rig.begin(rig.message("a", "operator", &new_issue("k", &[])));
    assert!(poll(&mut asked).is_none());
    assert_eq!(rig.writes(), ["POST issues"]);
    let settle = write::Figures::default().settle_s.into();
    rig.clock.advance(chrono::Duration::seconds(settle));
    assert!(poll(&mut asked).is_none());
    assert_eq!(rig.writes(), ["POST issues", "POST issues"]);
    // The first one is there after all.
    rig.board(|b| {
        let body = b.writes[0].1.clone();
        b.make(Method::Post, "issues", &body);
    });
    let reply = rig.end(asked);
    assert_eq!(reply.value.unwrap()["created"], true);
    assert_eq!(rig.writes().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn an_issue_is_found_by_its_author_and_its_last_line_alone() {
    let line = "<!-- hgl-ai-key:k -->";
    let other = "<!-- hgl-ai-key:other -->";
    for (user, body, found) in [
        (WRITER, format!("details\n\n{line}\n"), true),
        (8, format!("details\n\n{line}\n"), false),
        (WRITER, format!("it ends with {line}"), false),
        (WRITER, format!("{line}\n\n{other}\n"), false),
    ] {
        let rig = Rig::new();
        rig.board(|b| {
            let row = b.issues.get_mut(&13).unwrap();
            row["user"] = json!({"id":user});
            row["body"] = json!(body);
        });
        let value = rig.done("a", "release", &new_issue("k", &[]));
        assert_eq!(value["created"], !found, "{body}");
        assert_eq!(value["number"] == 13, found);
        assert_eq!(rig.writes().len(), usize::from(!found));
    }
}

#[tokio::test(start_paused = true)]
async fn secrets_and_private_paths_are_masked() {
    let rig = Rig::new();
    let secret = "abcdef0123456789";
    let mut body = new_issue("k1", &[]);
    body["title"] = json!(format!("it fails with token={secret}"));
    body["body"] = json!(format!("see /{}/someone/notes", "home"));
    rig.done("a", "operator", &body);
    let mut body = comment("ghp_abcdefghijklmnop0123", 12);
    body["body"] = json!(format!("password: {secret}"));
    let value = rig.done("b", "operator", &body);
    // The result has the key as asked. The forge does not.
    assert_eq!(value["key"], body["key"]);
    let sent = rig.board(|b| format!("{:?}", b.writes));
    for hidden in [secret, "someone", "ghp_abc"] {
        assert!(!sent.contains(hidden), "{sent}");
    }
    assert_eq!(sent.matches("[redacted]").count(), 3);
    assert_eq!(rig.done("c", "operator", &body)["outcome"], "posted");
    assert_eq!(rig.writes().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_key_that_reads_as_the_marker_of_another_is_a_write_of_its_own() {
    let secret = "ghp_abcdefghijklmnop0123";
    let named = format!("sha256:{}", crate::fact::digest(&secret));
    for keys in [[secret, named.as_str()], [named.as_str(), secret]] {
        let rig = Rig::new();
        for (n, key) in keys.into_iter().enumerate() {
            let value = rig.done(&format!("a{n}"), "operator", &comment(key, 12));
            assert_eq!(value["outcome"], "posted");
            assert_eq!(rig.writes().len(), n + 1, "{key}");
        }
        // Neither has the line that both had before.
        let line = format!("<!-- hgl-ai-key:{named} -->");
        let own = |row: &Value| row["body"].as_str().unwrap().contains(&line);
        assert!(!rig.board(|b| b.comments[&12].iter().any(own)));
    }
}

impl Rig {
    /// Issue 12 has this comment of the adaptor from before #4633.
    fn old_comment(&self, text: &str, line: &str) {
        let row = json!({"id":50,"user":{"id":WRITER},"created_at":FIRST,
            "body":format!("{text}\n\n<!-- hgl-ai-key:{line} -->\n")});
        self.board(|b| b.comments.entry(12).or_default().push(row));
    }

    /// The document of a write from before #4633 that went out. `made`: what the forge
    /// answered, if it did.
    async fn old_document(&self, body: &Value, made: Option<u64>) {
        let now = self.clock.now();
        let key = &body["key"];
        let bound = crate::fact::digest(&("operator", &body["op"], body));
        let mut record = json!({"key":hgl_ai_kit::redact::redact(key.as_str().unwrap()),
            "bound":bound,"sender":"operator","op":body["op"],
            "at":now,"sent":{"at":now,"after":0,"answered":made.is_some()}});
        if let Some(made) = made {
            record["sent"]["made"] = json!(made);
        }
        let name = format!("doc.forge.write.{}", crate::fact::digest(key));
        let hub = self.bus.connect(ROLE);
        hub.doc_create(&name, record).await.unwrap();
    }
}

/// A key that is masked, and the literal one that had the same marker.
fn clashing() -> [String; 2] {
    let secret = "ghp_abcdefghijklmnop0123".to_owned();
    let named = format!("sha256:{}", crate::fact::digest(&secret));
    [secret, named]
}

#[tokio::test(start_paused = true)]
async fn a_write_from_before_the_separate_markers_is_not_made_again() {
    let [secret, named] = clashing();
    for (key, line, sure) in [
        ("sha256:demo", "sha256:demo", true),
        ("k", "k", true),
        (secret.as_str(), named.as_str(), false),
        (named.as_str(), named.as_str(), false),
    ] {
        // Somebody has changed the text since, and the marker stands.
        let rig = Rig::new();
        rig.old_comment("findings, and more", line);
        let body = comment(key, 12);
        rig.old_document(&body, None).await;
        if sure {
            assert_eq!(rig.done("a", "operator", &body)["outcome"], "posted");
        } else {
            // The other key can have made it without a document here.
            let why = rig.refused("a", "operator", &body);
            assert!(why.contains("comment 50 on the forge"), "{why}");
        }
        assert_eq!((rig.writes().len(), rig.waited()), (0, 0), "{key}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_issue_with_an_old_marker_is_found_or_refused_and_not_made_again() {
    let [secret, named] = clashing();
    let old = |line: &str| {
        let rig = Rig::new();
        rig.board(|b| {
            let row = b.issues.get_mut(&13).unwrap();
            row["user"] = json!({"id":WRITER});
            row["body"] = json!(format!("details\n\n<!-- hgl-ai-key:{line} -->\n"));
        });
        rig
    };
    let rig = old("sha256:demo");
    let value = rig.done("a", "operator", &new_issue("sha256:demo", &[]));
    assert_eq!(value["number"], 13);
    assert_eq!(value["created"], false);
    assert!(rig.writes().is_empty());
    for (key, other) in [(&secret, &named), (&named, &secret)] {
        let (body, theirs) = (new_issue(key, &[]), new_issue(other, &[]));
        // Whether this key's write went out, and what is known of the other key's: no
        // document, no answer, or issue 13, which can be of another repository.
        for own in [false, true] {
            for known in [None, Some(None), Some(Some(13))] {
                let rig = old(&named);
                if own {
                    rig.old_document(&body, None).await;
                }
                if let Some(made) = known {
                    rig.old_document(&theirs, made).await;
                }
                let why = rig.refused("a", "operator", &body);
                assert!(why.contains("issue 13 on the forge"), "{why}");
                assert!(rig.writes().is_empty(), "{key} {own} {known:?}");
            }
        }
        // The other one was settled by the row that it found, and made none.
        let rig = old(&named);
        rig.old_document(&body, None).await;
        rig.old_document(&theirs, None).await;
        let name = format!("doc.forge.write.{}", crate::fact::digest(other));
        let hub = rig.bus.connect(ROLE);
        let mut doc = hub.doc_get(&name).await.unwrap().unwrap();
        doc.value.as_object_mut().unwrap().remove("sent");
        doc.value["settled"] = json!({"request":"b","value":{"number":13,"created":false}});
        hub.doc_update(&name, doc.value, doc.revision)
            .await
            .unwrap();
        let why = rig.refused("a", "operator", &body);
        assert!(why.contains("issue 13 on the forge"), "{why}");
        assert!(rig.writes().is_empty(), "{key}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_comment_that_the_forge_named_to_another_key_settles_no_write() {
    let [secret, named] = clashing();
    for (key, other) in [(&secret, &named), (&named, &secret)] {
        for old in [false, true] {
            // It has the same text and the line that both had.
            let rig = Rig::new();
            rig.old_comment("findings", &named);
            rig.old_document(&comment(other, 12), Some(50)).await;
            let body = comment(key, 12);
            if old {
                rig.old_document(&body, None).await;
            }
            assert_eq!(rig.done("a", "operator", &body)["outcome"], "posted");
            assert_eq!(rig.writes().len(), 1, "{key} {old}");
            // An old one can still arrive until it is settled.
            assert_eq!(rig.waited() > 0, old, "{key}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn two_old_writes_with_one_marker_never_settle_from_one_comment() {
    let keys = clashing();
    // Neither arrived: each is made, though the texts are the same.
    let rig = Rig::new();
    for key in &keys {
        rig.old_document(&comment(key, 12), None).await;
    }
    for (n, key) in keys.iter().enumerate() {
        let value = rig.done(&format!("a{n}"), "operator", &comment(key, 12));
        assert_eq!(value["outcome"], "posted");
        assert_eq!(rig.writes().len(), n + 1, "{key}");
    }
    // One did, and nothing shows which.
    let rig = Rig::new();
    rig.old_comment("findings", &keys[1]);
    for key in &keys {
        rig.old_document(&comment(key, 12), None).await;
    }
    for (n, key) in keys.iter().enumerate() {
        let why = rig.refused(&format!("a{n}"), "operator", &comment(key, 12));
        assert!(why.contains("comment 50 on the forge"), "{why}");
        assert!(!why.contains("ghp_"), "{why}");
    }
    assert!(rig.writes().is_empty());
}

#[tokio::test(start_paused = true)]
async fn labels_that_are_not_there_or_are_ambiguous_are_refused_and_not_guessed_at() {
    let rig = Rig::new();
    rig.board(|b| b.labels.push((50, "Codex".into())));
    for (id, body, why) in [
        ("a", new_issue("k1", &["absent"]), "no label absent"),
        ("b", label("add_label", "k2", "absent"), "no label absent"),
        ("c", rename("k3", "absent", "x"), "no label absent"),
        ("d", rename("k4", "codex", "x"), "more than one label"),
        (
            "e",
            rename("k5", "triage", "Ready"),
            "a label Ready already",
        ),
    ] {
        let told = rig.refused(id, "operator", &body);
        assert!(told.contains(why), "{told}");
    }
    let mut nowhere = label("add_label", "k6", "ready");
    nowhere["number"] = json!(99);
    let told = rig.refused("f", "operator", &nowhere);
    assert!(told.contains("no issue #99"), "{told}");
    assert!(rig.writes().is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_issue_that_the_forge_makes_without_its_labels_is_not_done() {
    // Also where its answer is lost.
    for fault in [None, Some(Fault::Done)] {
        let rig = Rig::new();
        rig.board(|b| {
            b.unlabelled = true;
            b.faults.extend(fault);
        });
        let body = new_issue("k", &["triage"]);
        for id in ["a", "a", "b"] {
            let why = rig.refused(id, "operator", &body);
            assert!(why.contains("was made without triage"), "{why}");
        }
        assert_eq!(rig.writes().len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_label_that_a_new_issue_had_and_lost_since_does_not_refuse_it() {
    let rig = Rig::new();
    rig.board(|b| b.faults.push_back(Fault::Done));
    let mut asked = rig.begin(rig.message("a", "operator", &new_issue("k", &["triage"])));
    assert!(poll(&mut asked).is_none());
    rig.board(|b| {
        let made = b.newest();
        b.set_labels(made, &[]);
    });
    assert_eq!(rig.end(asked).state, State::Done);
    assert_eq!(rig.writes().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_wait_in_a_circle_is_refused_before_it_is_sent() {
    let rig = Rig::new();
    let set = wait("set_dependency", "k");
    let back = vec![("demo".to_owned(), 12)];
    rig.board(|b| b.others.insert(12, back));
    let why = rig.refused("a", "operator", &set);
    assert!(why.contains("other#12 waits on demo#12 already"), "{why}");
    assert_eq!((rig.writes().len(), rig.waited()), (0, 0));
    // Once the other wait is off, the same key goes on.
    rig.board(|b| b.others.insert(12, vec![]));
    assert_eq!(rig.done("b", "operator", &set)["present"], true);
}

#[tokio::test(start_paused = true)]
async fn a_wait_on_an_issue_with_no_list_of_its_own_is_the_forges_to_judge() {
    let on_99 = |key: &str| {
        let mut body = wait("set_dependency", key);
        body["waits_on"]["number"] = json!(99);
        body
    };
    // Its repository has dependencies turned off: the forge takes the wait.
    let rig = Rig::new();
    assert_eq!(rig.done("a", "operator", &on_99("k1"))["present"], true);
    assert_eq!(rig.writes().len(), 1);
    // The issue is not there: the forge says so to the write.
    let rig = Rig::new();
    rig.board(|b| b.faults.push_back(Fault::Status(404)));
    let why = rig.refused("a", "operator", &on_99("k2"));
    assert!(why.contains("HTTP 404"), "{why}");
    assert_eq!((rig.writes().len(), rig.waited()), (1, 0));
}

#[tokio::test(start_paused = true)]
async fn a_label_named_like_the_id_of_another_is_not_taken_off_for_it() {
    let rig = Rig::new();
    rig.board(|b| {
        b.set_labels(12, &["ready"]);
        b.labels.push((60, "1".into()));
    });
    let body = label("remove_label", "k", "ready");
    let why = rig.refused("a", "operator", &body);
    assert!(why.contains("a label named 1"), "{why}");
    assert!(rig.writes().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_followed_repository_takes_only_a_new_issue_and_another_writer_nothing() {
    let mut rig = Rig::new();
    rig.ingress = Rig::service(&rig.bus, &rig.board, &[]);
    rig.done("a", "operator", &new_issue("k1", &[]));
    let why = rig.refused("b", "operator", &comment("k2", 12));
    assert!(why.contains("no [[forge.ready]] row"), "{why}");
    rig.restart();
    rig.board(|b| b.writer = 8);
    let why = rig.refused("c", "operator", &comment("k2", 12));
    assert!(why.contains("writer_id"), "{why}");
    assert_eq!(rig.writes(), ["POST issues"]);
}

#[tokio::test(start_paused = true)]
async fn a_followed_repository_with_a_row_takes_only_a_new_issue_too() {
    let mut rig = Rig::new();
    let service = Arc::get_mut(&mut rig.ingress).unwrap();
    service.rows = binding::following(&["demo"]);
    rig.done("a", "operator", &new_issue("k1", &["triage"]));
    for (i, (body, write)) in each().iter().enumerate() {
        if *write != "POST issues" {
            let why = rig.refused(&format!("b{i}"), "operator", body);
            assert!(why.contains("only follows demo"), "{why}");
        }
    }
    // The account of its row still counts.
    rig.board(|b| b.writer = 8);
    let why = rig.refused("c", "operator", &new_issue("k2", &[]));
    assert!(why.contains("writer_id"), "{why}");
    assert_eq!(rig.writes(), ["POST issues"]);
}

#[test]
fn figures_that_could_make_a_write_twice_are_refused() {
    assert!(WriteFigures::default().valid().is_ok());
    assert!(HttpFigures::default().valid().is_ok());
    assert!(HttpFigures { timeout_s: 0 }.valid().is_err());
    for (retry_s, settle_s, limit_s, skew_s) in [
        (0, 120, 300, 600),
        (5, 30, 300, 600),
        (5, 120, 0, 600),
        (5, 120, 300, 0),
    ] {
        let figures = WriteFigures {
            retry_s,
            settle_s,
            limit_s,
            skew_s,
        };
        assert!(figures.valid().is_err());
    }
    // settle_s is validated against the configured HTTP transport timeout, not a fixed 60 s floor.
    let small = WriteFigures {
        settle_s: 15,
        ..Default::default()
    };
    assert!(small.valid_for(10).is_ok());
    assert!(small.valid_for(15).is_err());
    let large = WriteFigures {
        settle_s: 90,
        ..Default::default()
    };
    assert!(large.valid_for(90).is_err());
    assert!(large.valid_for(89).is_ok());
}

#[tokio::test(start_paused = true)]
async fn write_skew_setting_controls_since_lookback() {
    let mut rig = Rig::new();
    let figures = WriteFigures {
        skew_s: 90,
        ..Default::default()
    };
    Arc::get_mut(&mut rig.ingress).unwrap().writes =
        write::Writes::new(figures, crate::http::TIMEOUT_S, None);
    let now = rig.clock.now();
    let expected = (now - chrono::Duration::seconds(90))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    rig.done("a", "operator", &comment("k1", 12));
    rig.done("b", "operator", &label("add_label", "k2", "triage"));
    let reads = rig.board(|b| b.reads.clone());
    let comment_read = format!("issues/12/comments?since={expected}");
    let timeline_read = format!("issues/12/timeline?page=0&since={expected}");
    assert!(reads.iter().any(|r| r.contains(&comment_read)), "{reads:?}");
    assert!(
        reads.iter().any(|r| r.contains(&timeline_read)),
        "{reads:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn write_recovery_retains_bound_skew_and_default_for_existing_records() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("host.toml");
    let host = |skew_s: u32| {
        format!(
            "[forge]\nurl='http://127.0.0.1:1/x'\nevents=[]\nsecret_file='s'\ntoken_file='t'\n\
             api_base='https://forge.example'\nowner='o'\nrepositories=[]\nmain_branch='main'\n\
             review_bot=''\n[forge.hub]\nurl='nats://h'\ncredential='c'\n\
             [forge.write]\nskew_s = {skew_s}\n"
        )
    };
    std::fs::write(&file, host(600)).unwrap();

    // A write bound under skew_s = 600 keeps its 600 s lookback after reloading skew_s = 90.
    let mut rig = Rig::new();
    let default = WriteFigures::default();
    let timeout = crate::http::TIMEOUT_S;
    let writes = write::Writes::new(default, timeout, Some(file.clone()));
    Arc::get_mut(&mut rig.ingress).unwrap().writes = writes;
    let t0 = rig.clock.now();
    let expected = (t0 - chrono::Duration::seconds(600))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    rig.board(|b| b.faults.push_back(Fault::Done));
    let mut asked = rig.begin(rig.message("a", "operator", &comment("k1", 12)));
    assert!(poll(&mut asked).is_none());
    std::fs::write(&file, host(90)).unwrap();
    rig.board(|b| b.reads.clear());
    assert_eq!(rig.end(asked).state, State::Done);
    assert_eq!(rig.writes().len(), 1);
    let reads = rig.board(|b| b.reads.clone());
    assert!(
        reads
            .iter()
            .any(|r| r.contains(&format!("issues/12/comments?since={expected}"))),
        "{reads:?}"
    );
    // A fresh write after the reload uses the new 90 s lookback.
    rig.board(|b| b.reads.clear());
    let fresh_expected = (rig.clock.now() - chrono::Duration::seconds(90))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    rig.done("c", "operator", &comment("k3", 12));
    let reads = rig.board(|b| b.reads.clone());
    assert!(
        reads
            .iter()
            .any(|r| r.contains(&format!("issues/12/comments?since={fresh_expected}"))),
        "{reads:?}"
    );

    // An existing record from before skew_s was stored retains the 600 s default on recovery.
    let mut rig = Rig::new();
    let writes = write::Writes::new(default, timeout, Some(file.clone()));
    Arc::get_mut(&mut rig.ingress).unwrap().writes = writes;
    let t0 = rig.clock.now();
    let expected = (t0 - chrono::Duration::seconds(600))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    std::fs::write(&file, host(600)).unwrap();
    rig.board(|b| b.faults.push_back(Fault::Done));
    let mut asked = rig.begin(rig.message("b", "operator", &comment("k2", 12)));
    assert!(poll(&mut asked).is_none());
    drop(asked);
    let name = format!("doc.forge.write.{}", crate::fact::digest(&"k2"));
    let doc = rig.ingress.hub.doc_get(&name).await.unwrap().unwrap();
    let mut legacy = doc.value.clone();
    legacy.as_object_mut().unwrap().remove("skew_s");
    rig.ingress
        .hub
        .doc_update(&name, legacy, doc.revision)
        .await
        .unwrap();
    std::fs::write(&file, host(90)).unwrap();
    rig.board(|b| b.reads.clear());
    let reply = rig.ask("b", "operator", &comment("k2", 12));
    assert_eq!(reply.state, State::Done);
    assert_eq!(rig.writes().len(), 1);
    let reads = rig.board(|b| b.reads.clone());
    assert!(
        reads
            .iter()
            .any(|r| r.contains(&format!("issues/12/comments?since={expected}"))),
        "{reads:?}"
    );

    // Bound at 90, raised to 600 before send, then restored to 90: recovery keeps 600.
    let mut rig = Rig::new();
    let writes = write::Writes::new(default, timeout, Some(file.clone()));
    Arc::get_mut(&mut rig.ingress).unwrap().writes = writes;
    std::fs::write(&file, host(90)).unwrap();
    let t0 = rig.clock.now();
    let expected = (t0 - chrono::Duration::seconds(600))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    rig.board(|b| b.faults.push_back(Fault::Lost));
    let mut hold = rig.begin(rig.message("h", "operator", &comment("hold", 12)));
    assert!(poll(&mut hold).is_none());
    let mut asked = rig.begin(rig.message("d", "operator", &comment("k4", 12)));
    assert!(poll(&mut asked).is_none());
    std::fs::write(&file, host(600)).unwrap();
    drop(hold);
    rig.board(|b| b.faults.push_back(Fault::Done));
    assert!(poll(&mut asked).is_none());
    std::fs::write(&file, host(90)).unwrap();
    rig.board(|b| b.reads.clear());
    assert_eq!(rig.end(asked).state, State::Done);
    assert_eq!(rig.writes().len(), 2);
    let reads = rig.board(|b| b.reads.clone());
    assert!(
        reads
            .iter()
            .any(|r| r.contains(&format!("issues/12/comments?since={expected}"))),
        "{reads:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn write_settle_clock_starts_at_http_dispatch() {
    for point in ["put", "wrote"] {
        let mut rig = Rig::new();
        let figures = WriteFigures {
            retry_s: 1,
            settle_s: 31,
            ..Default::default()
        };
        Arc::get_mut(&mut rig.ingress).unwrap().writes =
            write::Writes::new(figures, crate::http::TIMEOUT_S, None);
        rig.board(|b| b.faults.push_back(Fault::Lost));
        let doc = format!("doc.forge.write.{}", crate::fact::digest(&"k1"));
        let saving = rig.bus.gate(&format!("{point}:{doc}"));
        let msg = rig.message("a", "operator", &comment("k1", 12));
        let mut asked = rig.begin(msg);
        assert!(poll(&mut asked).is_none(), "{point}: paused at save gate");
        saving.reached().await;
        // Pre-dispatch hub save takes 5 s before the HTTP request goes out.
        rig.clock.advance(chrono::Duration::seconds(5));
        saving.open();
        assert!(
            poll(&mut asked).is_none(),
            "{point}: expected retry wait after Lost"
        );
        assert_eq!(rig.writes().len(), 1, "{point}");
        // At t0 + 31 s and t0 + 35 s (30 s after dispatch), the write must not be resent.
        for step in [26, 4] {
            rig.clock.advance(chrono::Duration::seconds(step));
            assert!(poll(&mut asked).is_none(), "{point}");
            assert_eq!(rig.writes().len(), 1, "{point}");
        }
        // At t0 + 36 s (31 s after dispatch), settlement has elapsed and the retry succeeds.
        rig.clock.advance(chrono::Duration::seconds(1));
        let reply = poll(&mut asked).expect("resent and completed");
        assert_eq!(reply.state, State::Done, "{point}");
        assert_eq!(rig.writes().len(), 2, "{point}");
    }

    // Restart after a delayed wrote gate before dispatched_at is persisted: recovery anchors
    // settlement rather than resending at t0 + 31 s inside the 30 s HTTP window.
    let mut rig = Rig::new();
    let figures = WriteFigures {
        retry_s: 1,
        settle_s: 31,
        ..Default::default()
    };
    Arc::get_mut(&mut rig.ingress).unwrap().writes =
        write::Writes::new(figures, crate::http::TIMEOUT_S, None);
    rig.board(|b| b.faults.push_back(Fault::Lost));
    let doc = format!("doc.forge.write.{}", crate::fact::digest(&"k1"));
    let saving = rig.bus.gate(&format!("wrote:{doc}"));
    let mut asked = rig.begin(rig.message("a", "operator", &comment("k1", 12)));
    assert!(poll(&mut asked).is_none());
    saving.reached().await;
    rig.clock.advance(chrono::Duration::seconds(5));
    let persist = rig.bus.gate(&format!("put:{doc}"));
    saving.open();
    assert!(poll(&mut asked).is_none());
    persist.reached().await;
    assert_eq!(rig.writes().len(), 1);
    drop(asked);
    let stored = rig.ingress.hub.doc_get(&doc).await.unwrap().unwrap();
    assert!(stored.value["sent"].get("dispatched_at").is_none());

    rig.restart();
    Arc::get_mut(&mut rig.ingress).unwrap().writes =
        write::Writes::new(figures, crate::http::TIMEOUT_S, None);
    // Recover at t0 + 31 s (only 26 s after dispatch at t0 + 5 s): must not resend yet.
    rig.clock.advance(chrono::Duration::seconds(26));
    let mut recovered = rig.begin(rig.message("a", "operator", &comment("k1", 12)));
    assert!(poll(&mut recovered).is_none());
    assert_eq!(rig.writes().len(), 1);
    // Still held at t0 + 35 s and t0 + 61 s (30 s after recovery anchor).
    for step in [4, 26] {
        rig.clock.advance(chrono::Duration::seconds(step));
        assert!(poll(&mut recovered).is_none());
        assert_eq!(rig.writes().len(), 1);
    }
    // At t0 + 62 s (31 s after recovery anchor), settlement elapses and retry succeeds.
    rig.clock.advance(chrono::Duration::seconds(1));
    let reply = poll(&mut recovered).expect("resent after recovery settle");
    assert_eq!(reply.state, State::Done);
    assert_eq!(rig.writes().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn write_settlement_is_measured_at_absence_read_start() {
    let mut rig = Rig::new();
    let figures = WriteFigures {
        retry_s: 1,
        settle_s: 31,
        ..Default::default()
    };
    Arc::get_mut(&mut rig.ingress).unwrap().writes =
        write::Writes::new(figures, crate::http::TIMEOUT_S, None);
    let stall = super::binding::skip::stall::Stall::over(&mut rig.ingress, "/comments", false);
    rig.board(|b| b.faults.push_back(Fault::Lost));
    let mut asked = rig.begin(rig.message("a", "operator", &comment("k1", 12)));
    assert!(poll(&mut asked).is_none());
    assert_eq!(rig.writes().len(), 1);
    // Begin the absence read 1 s before the 31 s settlement deadline, and let it
    // finish 1 s after the deadline: it must not permit a duplicate send.
    rig.clock.advance(chrono::Duration::seconds(30));
    stall.on.store(true, std::sync::atomic::Ordering::SeqCst);
    tokio::select! {
        biased;
        reply = &mut asked => panic!("{reply:?} before the forge answered"),
        () = stall.reached.notified() => (),
    }
    rig.clock.advance(chrono::Duration::seconds(2));
    stall.on.store(false, std::sync::atomic::Ordering::SeqCst);
    stall.release.notify_waiters();
    assert!(poll(&mut asked).is_none());
    assert_eq!(rig.writes().len(), 1);
    // The next absence read begins after the deadline and permits the retry.
    rig.clock.advance(chrono::Duration::seconds(1));
    let reply = poll(&mut asked).expect("resent after deadline");
    assert_eq!(reply.state, State::Done);
    assert_eq!(rig.writes().len(), 2);
}

/// The service as the program runs it, with the worker that answers.
async fn served(rig: &Rig) -> (hgl_ai_kit::Running, tokio::task::JoinHandle<()>) {
    let ingress = rig.ingress.clone();
    let work = tokio::spawn(later::work(ingress.clone()));
    let hub = Arc::new(later::LaterHub::new(ingress.clone()));
    let now = rig.clock.now();
    let running = Service::new(ROLE, "test", hub)
        .boot(now, None)
        .started(now)
        .start(read::Reader(ingress))
        .await
        .unwrap();
    (running, work)
}

/// Ask over the hub, as the operator.
fn sent(rig: &Rig, draft: Draft) -> tokio::task::JoinHandle<Value> {
    let hub = rig.bus.connect("operator");
    let until = rig.clock.now() + chrono::Duration::minutes(5);
    tokio::spawn(async move {
        match hub.request(draft, until).await.unwrap() {
            Answer::Reply(reply) => reply.body,
            other => panic!("{other:?}"),
        }
    })
}

#[tokio::test(start_paused = true)]
async fn a_write_that_waits_does_not_hold_the_service_and_outlives_a_stop() {
    let mut rig = Rig::new();
    rig.bus.only(write::KIND, &["operator"]);
    rig.bus.only("req.forge.health", &["operator"]);
    rig.board(|b| b.down = Some("issues/12/"));
    let (running, work) = served(&rig).await;
    let draft = Draft::new(write::KIND, comment("k", 12)).v(2).id("w-1");
    let asked = sent(&rig, draft);
    let key = format!("doc.forge.write.{}", crate::fact::digest("k"));
    let bound = |bus: &MemoryHub| bus.writes().iter().any(|w| w.name == key);
    rig.bus.until(bound).await;
    let health = sent(&rig, Draft::new("req.forge.health", json!({})));
    assert_eq!(health.await.unwrap()["state"], "done");
    assert!(!asked.is_finished());
    running.stop().await.unwrap();
    work.abort();
    assert!(work.await.unwrap_err().is_cancelled());
    assert!(!asked.is_finished());
    rig.board(|b| b.down = None);
    rig.restart();
    let (running, work) = served(&rig).await;
    let reply = asked.await.unwrap();
    assert_eq!(reply["state"], "done", "{reply}");
    assert_eq!(reply["value"]["outcome"], "posted");
    assert_eq!(rig.writes(), ["POST issues/12/comments"]);
    running.stop().await.unwrap();
    work.abort();
}

#[tokio::test(start_paused = true)]
async fn expiry_during_the_pre_send_save_leaves_no_attempt() {
    let rig = Rig::new();
    let doc = format!("doc.forge.write.{}", crate::fact::digest(&"k1"));
    let saving = rig.bus.gate(&format!("wrote:{doc}"));
    let body = comment("k1", 12);
    let mut msg = rig.message("a", "operator", &body);
    msg.env.until = Some(rig.clock.now() + chrono::Duration::seconds(1));
    let mut asked = rig.begin(msg);
    assert!(poll(&mut asked).is_none());
    saving.reached().await;
    rig.clock.advance(chrono::Duration::seconds(2));
    saving.open();
    let reply = poll(&mut asked).unwrap();
    assert!(rig.writes().is_empty());
    assert_eq!(reply.state, State::Refused);
    let saved = rig.ingress.hub.doc_get(&doc).await.unwrap().unwrap();
    assert!(saved.value["sent"].is_null());
    assert_eq!(rig.done("b", "operator", &body)["outcome"], "posted");
    assert_eq!(rig.writes().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_write_lookup_stops_at_the_deadline_before_binding() {
    let mut rig = Rig::new();
    let doc = format!("doc.forge.write.{}", crate::fact::digest(&"k1"));
    let hub = binding::skip::fault::FailReads::new(rig.ingress.hub.clone());
    hub.reads.lock().unwrap().extend([doc.clone(), doc.clone()]);
    Arc::get_mut(&mut rig.ingress).unwrap().hub = Arc::new(hub);
    let mut msg = rig.message("a", "operator", &comment("k1", 12));
    msg.env.until = Some(rig.clock.now() + chrono::Duration::seconds(1));
    let mut asked = rig.begin(msg);
    assert!(poll(&mut asked).is_none());
    rig.clock.advance(chrono::Duration::seconds(1));
    let reply = poll(&mut asked).expect("lookup released the handler");
    assert_eq!(reply.state, State::Refused);
    assert!(rig.bus.connect(ROLE).doc_get(&doc).await.unwrap().is_none());
    assert!(rig.writes().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_lost_binding_reply_at_expiry_preserves_the_first_key() {
    let rig = Rig::new();
    let mut hub = binding::skip::fault::FailReads::new(rig.ingress.hub.clone());
    let name = format!("doc.forge.write.{}", crate::fact::digest("k"));
    hub.lose_create = Some(name);
    let body = comment("k", 12);
    let mut msg = rig.message("a", "operator", &body);
    msg.env.until = Some(rig.clock.now() + chrono::Duration::seconds(1));
    let mut asked = std::pin::pin!(write::answer(&rig.ingress, &hub, &msg));
    assert!(futures::poll!(asked.as_mut()).is_pending());
    rig.clock.advance(chrono::Duration::seconds(1));
    let reply = asked.await;
    assert_eq!(reply.state, State::Refused);
    assert!(reply.reason.unwrap().contains("not confirmed"));
    assert!(rig.writes().is_empty());
    assert!(
        rig.refused("b", "operator", &comment("k", 13))
            .contains("another write")
    );
    assert_eq!(rig.done("c", "operator", &body)["outcome"], "posted");
    assert_eq!(rig.writes().len(), 1);
}
