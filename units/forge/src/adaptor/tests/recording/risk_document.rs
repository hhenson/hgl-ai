//! The retained risk document against a scripted forge that can change at any
//! of its reads.
use super::binding::skip::fault::FailReads;
use super::*;
use crate::http::Reply;
use hgl_ai_kit::hub::nats::MAX_DOC_BYTES;
use hgl_ai_kit::{About, Doc, Draft, Message, Place, State as ReplyState};
use std::sync::{LazyLock, Mutex as StdMutex};
use tokio::task::JoinHandle;

mod answers;
mod fences;
mod labels;
mod limits;
mod memory;
mod orders;
mod owner_review;
mod refresh;
mod review;
mod sightings;
mod size;

const API: &str = "https://forge.example/api/v1";
const HERE: &str = "owner/alpha";
const DOC: &str = "doc.forge.risk.alpha.40";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BASE: &str = "cccccccccccccccccccccccccccccccccccccccc";

#[derive(Default, Clone)]
struct Item {
    labels: Vec<String>,
    timeline: Vec<Value>,
    closed: bool,
    pull: bool,
    moved: Option<(String, u64)>,
}

type Change = Box<dyn FnOnce(&mut World) + Send>;

struct World {
    pull: Value,
    comments: Vec<Value>,
    items: BTreeMap<(String, u64), Item>,
    feed: Vec<Value>,
    /// Before the n-th read of a path that ends so, this happens.
    changes: Vec<(&'static str, usize, Change)>,
    down: Vec<&'static str>,
    /// A path that ends so is not found.
    missing: Vec<&'static str>,
    /// Each review of the pull request with its inline comments.
    reviews: Vec<Vec<Value>>,
    /// The whole review list as the forge gives it, in place of `reviews`.
    listed: Option<Vec<Value>>,
    /// The review that is a draft which the token sees.
    draft: Option<usize>,
    /// Drafts of others: in the count of the reviews, and not in the rows.
    hidden: usize,
    /// The most rows of a timeline that the forge gives for page zero.
    cut: Option<usize>,
    calls: Vec<String>,
    /// The last path that was read.
    reads: tokio::sync::watch::Sender<String>,
}

type Shared = Arc<StdMutex<World>>;

fn push(id: u64, head: &str) -> Value {
    json!({"type":"pull_push","id":id,"user":{"id":7},"created_at":DATE,
        "body":json!({"is_force_push":false,"commit_ids":[head]}).to_string()})
}

fn closes(id: u64) -> Value {
    json!({"id":id,"type":"pull_ref","ref_action":"closes",
        "ref_issue":{"number":40,"repository":{"full_name":"Owner/alpha"}}})
}

fn event(id: u64, added: bool, label: &str, at: &str, user: Value) -> Value {
    json!({"id":id,"type":"label","body":if added {"1"} else {""},"label":{"name":label},
        "created_at":at,"user":user})
}

fn owner() -> Value {
    json!({"id":8,"login":"owner"})
}

fn dev() -> Value {
    json!({"id":21,"login":"dev-1"})
}

impl World {
    /// PR 40 of task 12, open at HEAD, whose text closes 12 and 41.
    fn new() -> Self {
        let mut items = BTreeMap::new();
        for n in [12, 41] {
            let item = Item {
                timeline: vec![closes(200 + n)],
                ..Item::default()
            };
            items.insert((HERE.to_owned(), n), item);
        }
        let pull = Item {
            timeline: vec![push(81, HEAD)],
            pull: true,
            ..Item::default()
        };
        items.insert((HERE.to_owned(), 40), pull);
        let commit = |id: u64, before: &str, after: &str| {
            json!({"id":id,"op_type":"commit_repo","act_user_id":7,"ref_name":"refs/heads/work",
                "content":json!({"HeadCommit":{"Sha1":after},
                    "CompareURL":format!("Owner/alpha/compare/{before}...{after}")}).to_string()})
        };
        Self {
            pull: json!({"number":40,"state":"open","merged":false,"user":{"id":7},
                "title":"Task","body":"Closes #12 and closes #41","updated_at":DATE,"labels":[],
                "base":{"ref":"main","sha":BASE,"repo":{"full_name":"Owner/alpha"}},
                "head":{"ref":"work","sha":HEAD,"repo":{"full_name":"Owner/alpha"}}}),
            comments: vec![],
            items,
            feed: vec![
                commit(11, BASE, HEAD),
                json!({"id":12,"op_type":"create_pull_request","act_user_id":7,
                    "content":"[\"40\",\"Task\"]"}),
                commit(13, HEAD, OTHER),
                commit(14, OTHER, HEAD),
            ],
            changes: vec![],
            down: vec![],
            missing: vec![],
            reviews: vec![],
            listed: None,
            draft: None,
            hidden: 0,
            cut: None,
            calls: vec![],
            reads: Default::default(),
        }
    }

    fn item(&mut self, number: u64) -> &mut Item {
        self.items.get_mut(&(HERE.to_owned(), number)).unwrap()
    }

    /// Before the n-th read from now, counted from 1.
    fn at(
        &mut self,
        path: &'static str,
        n: usize,
        change: impl FnOnce(&mut World) + Send + 'static,
    ) {
        self.changes.push((path, n, Box::new(change)));
    }

    fn edit(&mut self, body: &str, at: &str) {
        self.pull["body"] = json!(body);
        self.pull["updated_at"] = json!(at);
    }

    fn row(&self, repo: &str, number: u64, item: &Item) -> Value {
        let (repo, number) = item.moved.clone().unwrap_or((repo.to_owned(), number));
        let labels = item
            .labels
            .iter()
            .enumerate()
            .map(|(i, name)| json!({"id":i + 1,"name":name}))
            .collect::<Vec<_>>();
        let mut row = json!({"number":number,"title":"t","body":"b","created_at":DATE,
            "updated_at":DATE,"state":if item.closed {"closed"} else {"open"},"labels":labels,
            "closed_at":DATE,"user":{"id":21,"login":"dev-1"},"repository":{"full_name":repo}});
        if item.pull {
            row["pull_request"] = json!({});
        }
        row
    }

    fn reply(&mut self, path: &str) -> Reply {
        self.calls.push(path.to_owned());
        self.reads.send_replace(path.to_owned());
        let mut due = vec![];
        let mut i = 0;
        while i < self.changes.len() {
            if path.ends_with(self.changes[i].0) {
                self.changes[i].1 -= 1;
                if self.changes[i].1 == 0 {
                    due.push(self.changes.remove(i).2);
                    continue;
                }
            }
            i += 1;
        }
        for change in due {
            change(self);
        }
        if self.down.iter().any(|d| path.ends_with(d)) {
            return Reply::new(503, "");
        }
        if self.missing.iter().any(|m| path.ends_with(m)) {
            return Reply::new(404, "");
        }
        let list = |rows: &[Value]| {
            Reply::new(200, json!(rows).to_string())
                .with_header("x-total-count", rows.len().to_string())
        };
        if path == "users/Owner" {
            return Reply::new(200, json!({"id":8,"login":"Owner"}).to_string());
        }
        let mut parts = path.strip_prefix("repos/").unwrap().splitn(3, '/');
        let repo = format!("{}/{}", parts.next().unwrap(), parts.next().unwrap());
        let repo = repo.to_ascii_lowercase();
        let rest = parts.next().unwrap();
        match rest {
            "pulls/40" => return Reply::new(200, self.pull.to_string()),
            "pulls/40/reviews?page=0" if self.listed.is_some() => {
                return Reply::new(200, json!(self.listed).to_string());
            }
            "pulls/40/reviews?page=0" => {
                let row = |(i, rows): (usize, &Vec<Value>)| {
                    let id = i + 1;
                    let state = if self.draft == Some(id) {
                        "PENDING"
                    } else {
                        "COMMENT"
                    };
                    json!({"id":id,"state":state,"comments_count":rows.len()})
                };
                let rows = self.reviews.iter().enumerate().map(row);
                let rows = rows.collect::<Vec<_>>();
                return Reply::new(200, json!(rows).to_string())
                    .with_header("x-total-count", (rows.len() + self.hidden).to_string());
            }
            "pulls/40/reviews/1/comments" => return list(&self.reviews[0]),
            "pulls/40/reviews/2/comments" => return list(&self.reviews[1]),
            "git/refs/pull/40/head" => {
                let head = &self.pull["head"]["sha"];
                let row =
                    json!([{"ref":"refs/pull/40/head","object":{"type":"commit","sha":head}}]);
                return Reply::new(200, row.to_string());
            }
            "issues/comments/9" => return Reply::new(200, self.comments[0].to_string()),
            "issues/40/comments?limit=50" => return list(&self.comments),
            "activities/feeds?page=1&limit=50" => {
                // Only as many updates as the pull request had pushes.
                let pushes = self.item(40).timeline.iter();
                let updates = pushes.filter(|r| r["type"] == "pull_push").count() - 1;
                let mut feed = self.feed[..2 + updates].to_vec();
                feed.reverse();
                return list(&feed);
            }
            "issues?state=open&limit=50" => {
                let rows = self
                    .items
                    .iter()
                    .filter(|((r, _), i)| r == HERE && !i.closed);
                let rows = rows
                    .map(|((r, n), i)| self.row(r, *n, i))
                    .collect::<Vec<_>>();
                return list(&rows);
            }
            _ => (),
        }
        let rest = rest
            .strip_prefix("issues/")
            .unwrap_or_else(|| panic!("{path}"));
        let (number, part) = rest.split_once('/').unwrap_or((rest, ""));
        let number = number.parse().unwrap();
        let Some(item) = self.items.get(&(repo.clone(), number)) else {
            return Reply::new(404, "");
        };
        match part {
            "" => {
                let mut row = self.row(&repo, number, item);
                // One that moved answers as the issue that it is now.
                if let Some(now) = item.moved.as_ref().and_then(|to| self.items.get(to)) {
                    row["labels"] = self.row(&repo, number, now)["labels"].take();
                }
                Reply::new(200, row.to_string())
            }
            "labels" => Reply::new(200, self.row(&repo, number, item)["labels"].to_string()),
            _ => {
                let query = part.strip_prefix("timeline?");
                let query = query.unwrap_or_else(|| panic!("{path}"));
                let mut rows = item.timeline.as_slice();
                if let Some(most) = self.cut.filter(|_| query == "page=0") {
                    rows = &rows[..most.min(rows.len())];
                }
                timeline_page(rows, query)
            }
        }
    }
}

struct Rig {
    bus: MemoryHub,
    clock: hgl_ai_kit::ScriptedClock,
    world: Shared,
    ingress: Arc<Ingress>,
    work: JoinHandle<()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.work.abort();
    }
}

fn service(bus: &MemoryHub, world: &Shared) -> Arc<Ingress> {
    service_on(Arc::new(bus.connect(ROLE)), world)
}

fn service_on(hub: Arc<dyn Hub>, world: &Shared) -> Arc<Ingress> {
    let shared = world.clone();
    let script = Scripted::handler(API, move |req| {
        assert!(req.authorization.is_some());
        let path = req.url.strip_prefix(API).unwrap().trim_start_matches('/');
        Ok(shared.lock().unwrap().reply(path))
    });
    fixture(hub, provider(Arc::new(script)))
}

/// A host file with these lines after its other settings.
fn host_file(file: &std::path::Path, risk: &str) {
    let text = format!(
        "[forge]\nurl='http://127.0.0.1:1/h'\nevents=[]\nsecret_file='s'\ntoken_file='t'\n\
         api_base='a'\nowner='o'\nrepositories=[]\nmain_branch='main'\nreview_bot='b'\n\
         [forge.hub]\nurl='u'\ncredential='c'\n{risk}"
    );
    std::fs::write(file, text).unwrap();
}

async fn bind(bus: &MemoryHub, pr: u64, issue: u64) {
    let intent = json!({"repository":"Owner/alpha","issue":issue,"branch":"work","base":"main",
        "writer_id":7,"marker":"m","pr":pr});
    let hub = bus.connect(ROLE);
    let key = format!(
        "doc.forge.binding.{}",
        crate::fact::digest(&("alpha", issue))
    );
    hub.doc_create(&key, intent).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn risk_reads_bindings_without_starting_claims_and_reuses_the_ready_scan() {
    let (bus, _) = MemoryHub::scripted();
    bind(&bus, 40, 12).await;
    let hub = Arc::new(FailReads::new(Arc::new(bus.connect(ROLE))));
    let world = Arc::new(StdMutex::new(World::new()));
    let ingress = service_on(hub.clone(), &world);
    let repo = &ingress.repos[HERE];
    risk::load(&ingress).await.unwrap();
    assert!(ingress.claims.of(repo).is_empty());

    ready::load(&ingress).await.unwrap();
    assert_eq!(ingress.claims.of(repo).len(), 1);
    let key = format!("doc.forge.binding.{}", crate::fact::digest(&("alpha", 12)));
    hub.reads.lock().unwrap().push_back(key);
    risk::load(&ingress).await.unwrap();
    assert_eq!(hub.reads.lock().unwrap().len(), 1);
}

impl Rig {
    /// A service that published the open pull request, with task 12 bound to it.
    async fn new() -> Self {
        let rig = Self::unbound(World::new()).await;
        bind(&rig.bus, 40, 12).await;
        rig.restarted().await
    }

    async fn unbound(world: World) -> Self {
        let rig = Self::quiet(world);
        rig.hook("pull_request", "opened", 40).await;
        rig
    }

    /// Nothing is published yet.
    fn quiet(world: World) -> Self {
        let (bus, clock) = MemoryHub::scripted();
        let world = Arc::new(StdMutex::new(world));
        let ingress = service(&bus, &world);
        // Idle until the first start.
        let work = tokio::spawn(async {});
        Self {
            bus,
            clock,
            world,
            ingress,
            work,
        }
    }

    /// Stop where it stands, and start on the same hub and forge.
    async fn restarted(self) -> Self {
        let hub = Arc::new(self.bus.connect(ROLE));
        self.restarted_on(hub).await
    }

    async fn restarted_on(self, hub: Arc<dyn Hub>) -> Self {
        let ingress = service_on(hub, &self.world);
        self.restarted_as(ingress).await
    }

    /// Start again with these figures.
    async fn limited(self, figures: Figures) -> Self {
        let mut ingress = service(&self.bus, &self.world);
        let service = Arc::get_mut(&mut ingress).unwrap();
        service.docs = risk::Documents::new(&service.repos, figures.valid().unwrap(), None);
        self.restarted_as(ingress).await
    }

    async fn restarted_as(mut self, ingress: Arc<Ingress>) -> Self {
        self.work.abort();
        self.ingress = ingress;
        risk::load(&self.ingress).await.unwrap();
        self.ingress.reconcile().await.unwrap();
        risk::start(&self.ingress).await.unwrap();
        self.work = tokio::spawn(risk::work(self.ingress.clone(), risk::Kind::Risk));
        self
    }

    fn world<T>(&self, f: impl FnOnce(&mut World) -> T) -> T {
        f(&mut self.world.lock().unwrap())
    }

    async fn hook(&self, event: &str, action: &str, number: u64) {
        let item = if event == "issues" {
            json!({"action":action,"issue":{"number":number}})
        } else {
            let pull = self.world(|w| w.pull.clone());
            json!({"action":action,"pull_request":pull,"sender":{"id":7}})
        };
        delivery(&self.ingress, signed(event, item)).await.unwrap();
    }

    /// An attempt that has read the forge and is about to commit. No event
    /// began it.
    async fn paused(&self) -> hgl_ai_kit::hub::memory::Gate {
        self.idle().await;
        let begin = self.bus.gate(&format!("put:{DOC}"));
        self.ingress.docs.risk.read_asked("alpha", 40, "paused");
        begin.reached().await;
        let commit = self.bus.gate(&format!("put:{DOC}"));
        begin.open();
        commit.reached().await;
        commit
    }

    /// Every attempt that is due has ended.
    async fn idle(&self) {
        self.ingress.docs.risk.idle(self.ingress.hub.as_ref()).await;
    }

    async fn doc(&self) -> Option<Doc> {
        self.bus.connect(ROLE).doc_get(DOC).await.unwrap()
    }

    /// The first version from now on that `f` accepts. Each one is checked
    /// against the contract.
    async fn when(&self, f: impl Fn(&Value) -> bool) -> Doc {
        use futures::StreamExt;
        let mut watch = self.bus.connect(ROLE).doc_watch(DOC).await.unwrap();
        loop {
            let doc = watch.next().await.unwrap().unwrap();
            if !doc.is_deleted() {
                valid("doc.forge.risk.v1", &doc.value);
            }
            if f(&doc.value) {
                return doc;
            }
        }
    }

    async fn read(&self) -> Value {
        self.when(|v| v["state"] == "read").await.value["read"].clone()
    }

    /// The result of an attempt that began after the last event.
    async fn current(&self) -> Value {
        let tail = self.bus.connect(ROLE).events_tail().await.unwrap().seq;
        self.when(|v| v["state"] == "read" && v["read"]["refresh"]["through"] == tail)
            .await
            .value
    }

    fn request(&self, id: &str, head: &str, visit: Value) -> Message {
        let about = About {
            repo: Some("alpha".into()),
            pr: Some(40),
            head: Some(head.into()),
            ..Default::default()
        };
        let (env, body) = Draft::new(risk::Kind::Risk.request(), json!({"visit":visit}))
            .about(about)
            .id(id)
            .stamp("lander", &self.clock);
        Message {
            env,
            body,
            place: Place::new("REQ", 1),
        }
    }

    async fn ask(&self, msg: &Message) -> hgl_ai_kit::Reply {
        risk::answer(&self.ingress, self.ingress.hub.as_ref(), msg).await
    }
}

static CONTRACTS: LazyLock<tempfile::TempDir> = LazyLock::new(contracts);

fn valid(id: &str, value: &Value) {
    let errors = contract::check(&[CONTRACTS.path().to_owned()], id, value);
    assert!(errors.is_empty(), "{errors:?}\n{value:#}");
}

/// The label and `from` of each row of `seen`.
fn seen(doc: &Value) -> Vec<(u64, String, Option<u64>)> {
    let rows = doc["seen"]["labels"].as_array().into_iter().flatten();
    rows.map(|r| {
        let label = r["label"].as_str().unwrap().to_owned();
        (r["number"].as_u64().unwrap(), label, r["from"].as_u64())
    })
    .collect()
}

fn subject(read: &Value, repo: &str, number: u64) -> Value {
    let rows = read["subjects"].as_array().unwrap();
    let mut found = rows
        .iter()
        .filter(|s| s["full_repo"] == repo && s["number"] == number);
    let one = found.next().unwrap_or_else(|| panic!("{number}: {read:#}"));
    assert!(found.next().is_none());
    one.clone()
}

fn numbers(read: &Value) -> Vec<(String, u64)> {
    let rows = read["subjects"].as_array().unwrap();
    rows.iter()
        .map(|s| {
            let repo = s["full_repo"].as_str().unwrap().to_owned();
            (repo, s["number"].as_u64().unwrap())
        })
        .collect()
}
