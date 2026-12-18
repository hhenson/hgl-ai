//! The Forgejo provider's writes and FORGE-5's finding records (slice 3b), over a small
//! stateful Forgejo (threads, comments, labels, pull requests, reviews, issues, combined status)
//! and an in-memory record store. The write half's shared conformance cases
//! (`forge::write::conformance`) run unchanged through [`Forgejo`], the harness here, for
//! every entry this provider satisfies. The merge and gitlink cases are not met: those
//! entries return cannot satisfy with nothing written until #919 meets them by Git; a
//! check-run rerun stays unmet.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use hgl_ai_proto::Seat;
use hgl_ai_proto::review_thread::Outcome as ResolveOutcome;

use super::*;
use crate::Settings;
use crate::forge::Fence;
use crate::forge::forgejo::ForgejoForge;
use crate::forge::forgejo::findings::memory::Memory;
use crate::forge::forgejo::findings::{self, ThreadKey};
use crate::forge::http::{Boxed, Method, Reply, Request as HttpRequest, Transport};
use crate::forge::write::conformance::{self as wc, Fact, Harness, Run};
use crate::forge::{
    BranchMerge, CommentOutcome, ForgeWrite, GitlinkCommit, NewPullRequest, PostedComment, Rerun,
    ThreadReply, ThreadResolution,
};
use crate::thread_resolve::{self, Asker, Request};

const WEB: &str = "https://forge.example.test/forge";
const API: &str = "https://forge.example.test/forge/api/v1";
const R: &str = "repos/org-alpha/alpha";
const TOKEN: &str = "tok-forgejo-write";

/// How the next thread reply is answered.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    Ok,
    /// Made, but the answer is lost (the connection dropped).
    Lost,
    /// Made, and the answer is cut short.
    Truncated,
    /// Not made.
    Status(u16),
}

/// How opening a pull request is answered.
#[derive(Clone, PartialEq, Eq)]
enum Opened {
    Ok { number: u64, head: String },
    NoNumber,
    NoHead,
}

type Hook = Box<dyn FnOnce() + Send>;
type StateHook = Box<dyn FnOnce(&mut State) + Send>;

struct State {
    head: String,
    /// Review ID, the commit it was recorded on, and its code comments.
    reviews: Vec<(u64, String, Vec<Value>)>,
    next: u64,
    issue_comments: Vec<Value>,
    repo_labels: Vec<(u64, String)>,
    labels_malformed: bool,
    issue_labels: Vec<String>,
    issues: Vec<Value>,
    issue_answer_number: bool,
    statuses: Vec<Value>,
    title: String,
    opened: Opened,
    review_answer: Answer,
    /// The commit a submitted review is recorded on, if not the one asked.
    review_elsewhere: Option<String>,
    /// A submitted review is recorded as an approval, whatever was asked.
    review_as_approval: bool,
    /// A submitted review is recorded as still pending.
    review_pending: bool,
    comment_status: u16,
    /// How an accepted comment is answered; [`Answer::Status`] is `comment_status`'s.
    comment_answer: Answer,
    comment_time: Option<&'static str>,
    writes: Vec<(String, Option<Value>)>,
    reviews_reads: usize,
    /// Run when the reviews list has been read this many times.
    on_reviews_read: Option<(usize, Hook)>,
    /// Pause the resolver during this conversation read.
    suspend_reviews_read: Option<usize>,
    /// Hold the next review POST after its final claim check, before it appears.
    suspend_review_post: Option<tokio::sync::oneshot::Receiver<()>>,
    pull_reads: usize,
    /// Applied when pull request #7 has been read this many times (a push between reads).
    on_pull_read: Option<(usize, StateHook)>,
    /// Reads of the pull request fail (HTTP 500).
    pull_fails: bool,
    /// The new-side line Forgejo keeps a posted reply at, if not the one asked (hgl-ai#1017).
    reply_line: Option<u64>,
    /// The account read fails (HTTP 500).
    user_fails: bool,
    /// The login the account read answers.
    account: &'static str,
}

/// A stateful Forgejo for pull request #7 of `org-alpha/alpha`.
struct Fake {
    state: Mutex<State>,
    resume_reviews_read: tokio::sync::Notify,
}

impl Fake {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            resume_reviews_read: tokio::sync::Notify::new(),
            state: Mutex::new(State {
                head: HEAD.into(),
                reviews: Vec::new(),
                next: 100,
                issue_comments: Vec::new(),
                repo_labels: vec![(1, "ready".into()), (2, "tier-2".into()), (3, "7".into())],
                labels_malformed: false,
                issue_labels: vec!["tier-2".into()],
                issues: Vec::new(),
                issue_answer_number: true,
                statuses: Vec::new(),
                title: "A change".into(),
                opened: Opened::Ok {
                    number: 8,
                    head: "c".repeat(40),
                },
                review_answer: Answer::Ok,
                review_elsewhere: None,
                review_as_approval: false,
                review_pending: false,
                comment_status: 201,
                comment_answer: Answer::Ok,
                comment_time: Some("2026-12-03T10:00:00Z"),
                writes: Vec::new(),
                reviews_reads: 0,
                on_reviews_read: None,
                suspend_reviews_read: None,
                suspend_review_post: None,
                pull_reads: 0,
                on_pull_read: None,
                pull_fails: false,
                reply_line: None,
                user_fails: false,
                account: "bridge-host",
            }),
        })
    }

    fn id(s: &mut State) -> u64 {
        s.next += 1;
        s.next
    }

    /// Open a thread at `path`, new-side line `line`, by `login`: its first comment's ID.
    fn thread(&self, login: &str, body: &str, path: &str, line: u64) -> u64 {
        Self::comment(&mut self.state.lock().unwrap(), login, body, path, line)
    }

    fn comment(s: &mut State, login: &str, body: &str, path: &str, line: u64) -> u64 {
        let review = Self::id(s);
        let id = Self::id(s);
        let c = json!({
            "id": id, "path": path, "position": line, "original_position": 0,
            "body": body, "user": {"login": login}, "created_at": "2026-12-03T09:00:00Z",
            "original_commit_id": s.head, "commit_id": s.head,
        });
        let head = s.head.clone();
        s.reviews.push((review, head, vec![c]));
        id
    }

    fn set(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.state.lock().unwrap());
    }

    fn writes(&self) -> Vec<(String, Option<Value>)> {
        self.state.lock().unwrap().writes.clone()
    }

    fn posts_to(&self, path: &str) -> usize {
        let want = format!("POST {R}/{path}");
        self.writes().iter().filter(|(w, _)| *w == want).count()
    }

    fn json(status: u16, v: Value) -> Reply {
        Reply {
            status,
            body: v.to_string(),
            ..Reply::default()
        }
    }

    fn page(items: Vec<Value>) -> Reply {
        let total = items.len().to_string();
        Reply::new(200, Value::Array(items).to_string()).with_header("x-total-count", total)
    }

    fn read(&self, path: &str) -> Reply {
        let pending = {
            let mut s = self.state.lock().unwrap();
            if path == format!("{R}/pulls/7/reviews") {
                s.reviews_reads += 1;
                match s.on_reviews_read.take() {
                    Some((n, hook)) if n == s.reviews_reads => Some(hook),
                    other => {
                        s.on_reviews_read = other;
                        None
                    }
                }
            } else {
                None
            }
        };
        if let Some(hook) = pending {
            hook();
        }
        let mut s = self.state.lock().unwrap();
        if path == format!("{R}/pulls/7") {
            s.pull_reads += 1;
            if let Some((n, hook)) = s.on_pull_read.take() {
                if n == s.pull_reads {
                    hook(&mut s);
                } else {
                    s.on_pull_read = Some((n, hook));
                }
            }
        }
        let s = s;
        let review_comments = format!("{R}/pulls/7/reviews/");
        match path {
            p if (p == format!("{R}/pulls/7") || p == format!("{R}/pulls/42")) && s.pull_fails => {
                Self::json(500, json!({"message": "secret-in-body"}))
            }
            p if p == format!("{R}/pulls/7") || p == format!("{R}/pulls/42") => Self::json(
                200,
                json!({"number": 7, "state": "open", "draft": false, "title": s.title,
                       "head": {"sha": s.head}, "base": {"ref": "main", "sha": MAIN}}),
            ),
            p if p == format!("{R}/pulls/7/reviews") => Self::page(
                s.reviews
                    .iter()
                    .map(|(id, commit, c)| {
                        json!({"id": id, "state": "COMMENT", "commit_id": commit,
                               "comments_count": c.len()})
                    })
                    .collect(),
            ),
            p if p.starts_with(&review_comments) && p.ends_with("/comments") => {
                let id: u64 = p[review_comments.len()..p.len() - "/comments".len()]
                    .parse()
                    .unwrap();
                match s.reviews.iter().find(|(r, _, _)| *r == id) {
                    Some((_, _, c)) => Self::json(200, Value::Array(c.clone())),
                    None => Self::json(404, json!({})),
                }
            }
            p if p == format!("{R}/labels") => {
                let mut list: Vec<Value> = s
                    .repo_labels
                    .iter()
                    .map(|(id, n)| json!({"id": id, "name": n}))
                    .collect();
                if s.labels_malformed {
                    list.push(json!({"id": 99}));
                }
                Self::page(list)
            }
            p if p == format!("{R}/issues/7/labels") => Self::json(
                200,
                Value::Array(s.issue_labels.iter().map(|n| json!({"name": n})).collect()),
            ),
            p if p == format!("{R}/issues/7/comments") => Self::page(s.issue_comments.clone()),
            p if p == format!("{R}/issues") => Self::page(s.issues.clone()),
            "user" if s.user_fails => Self::json(500, json!({})),
            "user" => Self::json(200, json!({"login": s.account})),
            // The open list of `open_pull_evidence` (#832 PR 2): #7 alone, from this repository.
            p if p == format!("{R}/pulls") => Self::page(vec![json!({
                "number": 7, "state": "open", "draft": false, "html_url": "",
                "head": {"sha": s.head, "ref": "codex/7", "repo": {"full_name": "org-alpha/alpha"}},
                "base": {"ref": "main", "repo": {"full_name": "org-alpha/alpha"}},
                "labels": [],
            })]),
            // No signature facts for the head.
            p if p.starts_with(&format!("{R}/git/commits/")) => Self::json(404, json!({})),
            // The combined status (#832 PR 2): one page naming its commit.
            p if p.starts_with(&format!("{R}/commits/")) && p.ends_with("/status") => {
                let head = &p[format!("{R}/commits/").len()..p.len() - "/status".len()];
                let n = s.statuses.len();
                let reply = Self::json(
                    200,
                    json!({"sha": head, "total_count": n, "statuses": s.statuses.clone()}),
                );
                if n > 0 {
                    reply.with_header("x-total-count", n.to_string())
                } else {
                    reply
                }
            }
            _ => Self::json(599, json!({"unscripted": path})),
        }
    }

    fn write(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Reply> {
        let mut s = self.state.lock().unwrap();
        s.writes
            .push((format!("{} {path}", method.as_str()), body.cloned()));
        let b = body.cloned().unwrap_or(Value::Null);
        match (method, path) {
            (Method::Post, p)
                if p == format!("{R}/pulls/7/reviews") && b.get("comments").is_some() =>
            {
                if let Answer::Status(st) = s.review_answer {
                    return Ok(Self::json(st, json!({"message": "secret-in-body"})));
                }
                let review = Self::id(&mut s);
                let mut made = Vec::new();
                for c in b["comments"].as_array().unwrap() {
                    let id = Self::id(&mut s);
                    made.push(json!({
                        "id": id, "path": c["path"],
                        "position": s.reply_line.map_or_else(
                            || c.get("new_position").cloned().unwrap_or(json!(0)),
                            |line| json!(line),
                        ),
                        "original_position": c.get("old_position").cloned().unwrap_or(json!(0)),
                        "body": c["body"], "user": {"login": "bridge-host"},
                        "created_at": "2026-12-03T11:00:00Z",
                        "original_commit_id": b.get("commit_id").cloned().unwrap_or(json!(s.head)),
                        "commit_id": s.head,
                    }));
                }
                let head = s.review_elsewhere.clone().unwrap_or_else(|| s.head.clone());
                s.reviews.push((review, head, made));
                match s.review_answer {
                    Answer::Lost => Err(Error::Response {
                        what: "forge request".into(),
                        msg: "reading the reply failed".into(),
                    }),
                    Answer::Truncated => Ok(Reply {
                        status: 200,
                        body: "{\"id\": 1".into(),
                        ..Reply::default()
                    }),
                    _ => Ok(Self::json(200, json!({"id": review}))),
                }
            }
            (Method::Post, p) if p == format!("{R}/pulls/7/reviews") => {
                // A review without code comments: a verdict.
                let review = Self::id(&mut s);
                let commit = s
                    .review_elsewhere
                    .clone()
                    .unwrap_or_else(|| b["commit_id"].as_str().unwrap().to_owned());
                s.reviews.push((review, commit.clone(), Vec::new()));
                Ok(Self::json(
                    200,
                    json!({"id": review,
                           "state": if s.review_as_approval { json!("APPROVED") } else if s.review_pending { json!("PENDING") } else { b["event"].clone() },
                           "commit_id": commit,
                           "body": b["body"], "user": {"login": "bridge-host"}}),
                ))
            }
            (Method::Post, p) if p == format!("{R}/issues/7/comments") => {
                if s.comment_status >= 300 {
                    return Ok(Self::json(
                        s.comment_status,
                        json!({"message": "secret-in-body"}),
                    ));
                }
                let id = Self::id(&mut s);
                let mut c = json!({"id": id, "body": b["body"], "user": {"login": "bridge-host"}});
                if let Some(t) = s.comment_time {
                    c["created_at"] = json!(t);
                }
                s.issue_comments.push(c.clone());
                match s.comment_answer {
                    Answer::Lost => Err(Error::Response {
                        what: "forge request".into(),
                        msg: "reading the reply failed".into(),
                    }),
                    Answer::Truncated => Ok(Reply::new(201, "{\"id\":")),
                    _ => Ok(Self::json(201, c)),
                }
            }
            (Method::Post, p) if p == format!("{R}/issues/7/labels") => {
                let name = b["labels"][0].as_str().unwrap().to_owned();
                if s.repo_labels.iter().any(|(_, n)| *n == name) && !s.issue_labels.contains(&name)
                {
                    s.issue_labels.push(name);
                }
                Ok(Self::json(
                    200,
                    Value::Array(s.issue_labels.iter().map(|n| json!({"name": n})).collect()),
                ))
            }
            (Method::Delete, p) if p.starts_with(&format!("{R}/issues/7/labels/")) => {
                let id: u64 = p.rsplit('/').next().unwrap().parse().unwrap();
                let name = s
                    .repo_labels
                    .iter()
                    .find(|(i, _)| *i == id)
                    .unwrap()
                    .1
                    .clone();
                s.issue_labels.retain(|n| *n != name);
                Ok(Self::json(204, Value::Null))
            }
            (Method::Patch, p) if p.starts_with(&format!("{R}/labels/")) => {
                let id: u64 = p.rsplit('/').next().unwrap().parse().unwrap();
                let to = b["name"].as_str().unwrap().to_owned();
                let label = s.repo_labels.iter_mut().find(|(i, _)| *i == id).unwrap();
                label.1 = to.clone();
                Ok(Self::json(200, json!({"id": id, "name": to})))
            }
            (Method::Post, p) if p == format!("{R}/pulls") => Ok(match &s.opened {
                Opened::Ok { number, head } => Self::json(
                    201,
                    json!({"number": number, "title": b["title"], "head": {"sha": head}}),
                ),
                Opened::NoNumber => Self::json(201, json!({"head": {"sha": HEAD}})),
                Opened::NoHead => Self::json(201, json!({"number": 8})),
            }),
            (Method::Patch, p) if p == format!("{R}/pulls/7") || p == format!("{R}/pulls/42") => {
                s.title = b["title"].as_str().unwrap().to_owned();
                Ok(Self::json(201, json!({"number": 7, "title": s.title})))
            }
            (Method::Post, p) if p == format!("{R}/issues") => {
                let number = Self::id(&mut s);
                let mut made =
                    json!({"title": b["title"], "body": b["body"], "labels": b["labels"]});
                if s.issue_answer_number {
                    made["number"] = json!(number);
                }
                s.issues.push(made.clone());
                Ok(Self::json(201, made))
            }
            _ => Ok(Self::json(599, json!({"unscripted": path}))),
        }
    }
}

fn rel(url: &str) -> String {
    let path = url.strip_prefix(&format!("{API}/")).unwrap_or(url);
    path.split('?').next().unwrap().to_owned()
}

impl Transport for Fake {
    fn send<'a>(&'a self, request: HttpRequest<'a>) -> Boxed<'a, Result<Reply>> {
        Box::pin(async move {
            match request.method {
                Method::Get => {
                    let path = rel(request.url);
                    let reply = self.read(&path);
                    if path == format!("{R}/pulls/7/reviews") {
                        let suspend = {
                            let s = self.state.lock().unwrap();
                            s.suspend_reviews_read == Some(s.reviews_reads)
                        };
                        if suspend {
                            self.resume_reviews_read.notified().await;
                        }
                    }
                    Ok(reply)
                }
                method => {
                    let path = rel(request.url);
                    if matches!(method, Method::Post) && path == format!("{R}/pulls/7/reviews") {
                        let gate = self.state.lock().unwrap().suspend_review_post.take();
                        if let Some(resume) = gate {
                            resume.await.unwrap();
                        }
                    }
                    self.write(method, &path, request.body)
                }
            }
        })
    }
}

fn resolved_repo() -> ResolvedRepo {
    ResolvedRepo::new(
        "alpha",
        ForgeProvider::Forgejo,
        "org-alpha",
        WEB,
        API,
        format!("{WEB}/org-alpha/alpha.git"),
    )
}

struct Fx {
    fake: Arc<Fake>,
    _dir: tempfile::TempDir,
    tok: PathBuf,
    /// The scripted time the provider reads (unix seconds).
    clock: Arc<std::sync::atomic::AtomicI64>,
}

impl Fx {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let tok = write_secret_file(dir.path(), "forgejo.tok", TOKEN);
        Self {
            fake: Fake::new(),
            _dir: dir,
            tok,
            clock: Arc::new(std::sync::atomic::AtomicI64::new(1_000_000)),
        }
    }

    fn now(&self) -> i64 {
        self.clock.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn advance(&self, secs: i64) {
        self.clock
            .fetch_add(secs, std::sync::atomic::Ordering::SeqCst);
    }

    fn scripted_clock(&self) -> Arc<dyn Fn() -> i64 + Send + Sync> {
        let c = self.clock.clone();
        Arc::new(move || c.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// A provider over the fake (a fresh process each call: nothing is kept between).
    fn forge<'a>(&self, store: Option<&'a Memory>) -> ForgejoForge<'a> {
        let f = ForgejoForge::with_transport(
            self.fake.clone(),
            resolved_repo(),
            RoleCredential {
                role: Some("bridge".into()),
                token_file: Some(self.tok.clone()),
                landing_token_file: None,
            },
        )
        .unwrap()
        .with_clock(self.scripted_clock());
        match store {
            Some(m) => f.with_findings(m),
            None => f,
        }
    }

    fn writes_last(&self) -> (String, Option<Value>) {
        self.fake.writes().last().cloned().unwrap()
    }
}

/// The thread ID (`ReviewThread::id`) of the thread whose first comment is `id`.
fn tid(id: u64) -> String {
    id.to_string()
}

fn key(id: u64) -> ThreadKey {
    ThreadKey {
        forge: API.into(),
        repo: "org-alpha/alpha".into(),
        pr: 7,
        thread: id,
    }
}

fn none() -> Fence<'static> {
    Fence::none()
}

impl Fx {
    /// A `thread resolve` of the thread whose first comment is `thread`, named as a reader
    /// sees it now: its ID and the version read (the newest comment at its file and line
    /// that is not one of the provider's own replies).
    fn request(&self, thread: u64, head: &str) -> Request {
        Request {
            number: 7,
            thread: tid(thread),
            head: head.into(),
            reply: "Fixed in the next commit.".into(),
        }
    }

    async fn resolve_outcome(&self, store: &Memory, request: &Request) -> ResolveOutcome {
        let forge = self.forge(None).with_existing_findings(store);
        thread_resolve::outcome(
            thread_resolve::resolve(
                &forge,
                &settings(),
                "alpha",
                &Asker::Owner,
                request,
                &none(),
            )
            .await,
        )
        .unwrap()
    }

    fn change_on_read(&self, at: usize, change: impl FnOnce(&mut State) + Send + 'static) {
        let fake = self.fake.clone();
        self.fake
            .set(|s| s.on_reviews_read = Some((at, Box::new(move || fake.set(change)))));
    }
}

fn settings() -> Settings {
    let mut s = crate::testutil::settings();
    s.owner = "owner-login".into();
    s.note_authors = vec!["owner-login".into(), "bridge-host".into()];
    s
}

fn seat(name: &str) -> Seat {
    Seat::new(name).unwrap()
}

// ---------------------------------------------------------------------------------------
// The shared write conformance cases, through a Forgejo harness
// ---------------------------------------------------------------------------------------

/// One run: a fake Forgejo in the state a [`Fact`] names, and its record store.
struct ForgejoRun {
    fx: Fx,
    store: Memory,
    /// The thread the harness opened, if any.
    thread: u64,
    resolved_before: usize,
    record_revision_before: Option<u64>,
}

impl ForgejoRun {
    fn record_revision(&self) -> Option<u64> {
        self.store
            .entries
            .lock()
            .unwrap()
            .get(&key(self.thread).key())
            .map(|(_, revision)| *revision)
    }

    fn resolved(&self) -> usize {
        self.store
            .entries
            .lock()
            .unwrap()
            .values()
            .filter(|(v, _)| v.contains("\"resolved\""))
            .count()
    }
}

impl Run for ForgejoRun {
    type F<'a> = ForgejoForge<'a>;

    fn forge(&self) -> ForgejoForge<'_> {
        self.fx.forge(Some(&self.store))
    }

    /// Forge writes, and closings of the provider's own record: a resolution is the record.
    fn writes(&self) -> usize {
        self.fx.fake.writes().len() + self.resolved() - self.resolved_before
    }

    fn resolution_writes(&self) -> usize {
        usize::from(self.record_revision() != self.record_revision_before)
    }

    fn branch_moves(&self) -> usize {
        0
    }

    fn destination_updates(&self) -> usize {
        0
    }

    fn removals(&self) -> usize {
        0
    }

    fn thread(&self) -> String {
        tid(self.thread)
    }

    fn foreign_thread(&self) -> String {
        // Another pull request's thread: no thread of this one has its ID.
        tid(999_999)
    }
}

struct Forgejo;

impl Harness for Forgejo {
    type R = ForgejoRun;

    fn run(&self, fact: Fact) -> ForgejoRun {
        let fx = Fx::new();
        let store = Memory::default();
        let mut thread = 0;
        let open_thread = |fx: &Fx| {
            fx.fake
                .thread("bridge-host", "[gpt] (r5, gpt) P1", "src/a.rs", 3)
        };
        let record = |store: &Memory, id: u64, resolved: bool| {
            let mut r = key(id).open();
            if resolved {
                r.resolved = Some(findings::Resolved {
                    head: HEAD.into(),
                    covered: id,
                });
            }
            store
                .entries
                .lock()
                .unwrap()
                .insert(key(id).key(), (serde_json::to_string(&r).unwrap(), 1));
        };
        match fact {
            Fact::CommentAccepted(time) => fx.fake.set(|s| s.comment_time = time),
            Fact::CommentRefused => fx.fake.set(|s| s.comment_status = 403),
            Fact::CommentFails => fx.fake.set(|s| s.comment_status = 500),
            Fact::LabelsAccepted => fx.fake.set(|s| {
                s.repo_labels = vec![
                    (1, "tier-1".into()),
                    (2, "tier-2".into()),
                    (3, "codex".into()),
                ];
                s.issue_labels = vec!["tier-1".into()];
            }),
            Fact::RepoLabels(names) => fx.fake.set(|s| {
                s.repo_labels = names
                    .iter()
                    .enumerate()
                    .map(|(i, n)| (i as u64 + 1, (*n).to_owned()))
                    .collect();
            }),
            Fact::RepoLabelsMalformed => fx.fake.set(|s| s.labels_malformed = true),
            Fact::PullOpened { number, head } => {
                fx.fake.set(|s| s.opened = Opened::Ok { number, head })
            }
            Fact::PullOpenedWithoutNumber => fx.fake.set(|s| s.opened = Opened::NoNumber),
            Fact::PullOpenedWithoutHead => fx.fake.set(|s| s.opened = Opened::NoHead),
            Fact::ThreadOpen => {
                thread = open_thread(&fx);
                record(&store, thread, false);
            }
            Fact::ThreadResolved => {
                thread = open_thread(&fx);
                record(&store, thread, true);
            }
            Fact::ThreadMissing => thread = 4242,
            Fact::PullHoldsAnotherHead => {
                thread = open_thread(&fx);
                record(&store, thread, false);
                fx.fake.set(|s| s.head = wc::OTHER.into());
            }
            Fact::ThreadHeadMovesAfterWrite => {
                thread = open_thread(&fx);
                record(&store, thread, false);
                // Resolve: head before (1), immediately before the closure (2), after it (3).
                // Reply: head before (1), after the claim (2), after the post (3).
                fx.fake.set(|s| {
                    s.on_pull_read = Some((3, Box::new(|s: &mut State| s.head = wc::OTHER.into())))
                });
            }
            Fact::ReviewRecorded(_) => {}
            Fact::ReviewRecordedAsApproval => fx.fake.set(|s| s.review_as_approval = true),
            Fact::ReviewRecordedPending => fx.fake.set(|s| s.review_pending = true),
            Fact::IssueFooterOfAnotherKey { number } => fx.fake.set(|s| {
                s.repo_labels = vec![(1, "priority".into())];
                s.issues = vec![json!({"number": number, "title": "Follow up",
                    "user": {"login": "bridge-host"},
                    "body": format!("body\n<!-- hgl-ai-key:{} -->\nmore\n\n<!-- hgl-ai-key:other/key -->\n", wc::KEY)})];
            }),
            Fact::ReviewRecordedElsewhere => {
                fx.fake.set(|s| s.review_elsewhere = Some(wc::OTHER.into()))
            }
            Fact::IssueNew { number } => fx.fake.set(|s| {
                s.next = number - 1;
                s.repo_labels = vec![(1, "priority".into())];
            }),
            Fact::IssueEarlier { number } => fx.fake.set(|s| {
                s.issues = vec![json!({"number": number, "title": "Follow up",
                    "user": {"login": "bridge-host"},
                    "body": format!("body\n\n<!-- hgl-ai-key:{} -->\n", wc::KEY)})];
            }),
            Fact::IssueEarlierByAnotherAuthor { number } => fx.fake.set(|s| {
                s.repo_labels = vec![(1, "priority".into())];
                s.issues = vec![json!({"number": number, "title": "Follow up",
                    "user": {"login": "someone-else"},
                    "body": format!("body\n\n<!-- hgl-ai-key:{} -->\n", wc::KEY)})];
            }),
            Fact::IssueQuotingTheMarker { number } => fx.fake.set(|s| {
                s.repo_labels = vec![(1, "priority".into())];
                s.issues = vec![json!({"number": number, "title": "Follow up",
                    "user": {"login": "bridge-host"},
                    "body": format!("see <!-- hgl-ai-key:{} --> here", wc::KEY)})];
            }),
            Fact::IssueAnsweredWithoutNumber => fx.fake.set(|s| {
                s.issue_answer_number = false;
                s.repo_labels = vec![(1, "priority".into())];
            }),
            Fact::CheckIsStatus => fx.fake.set(|s| {
                s.statuses = vec![json!({"id": 5, "status": "success", "context": wc::CHECK})];
            }),
            Fact::CheckMissing => {}
            other => panic!("not a fact of a Forgejo run: {other:?}"),
        }
        let (resolved_before, record_revision_before) = {
            let entries = store.entries.lock().unwrap();
            (
                entries
                    .values()
                    .filter(|(v, _)| v.contains("\"resolved\""))
                    .count(),
                entries
                    .get(&key(thread).key())
                    .map(|(_, revision)| *revision),
            )
        };
        ForgejoRun {
            fx,
            store,
            thread,
            resolved_before,
            record_revision_before,
        }
    }
}

/// The shared cases of every entry Forgejo can meet, unchanged.
#[tokio::test]
async fn the_forgejo_provider_meets_the_write_conformance_cases() {
    wc::comments(&Forgejo).await;
    wc::labels(&Forgejo).await;
    wc::pull_requests(&Forgejo).await;
    wc::threads(&Forgejo).await;
    wc::reviews(&Forgejo).await;
    wc::issues(&Forgejo).await;
}

/// Not met through Forgejo's API (no commit, tree or ref write; no rerun): these return
/// cannot satisfy and write nothing. The three Git entries are pending #919; a check-run
/// rerun stays unmet. A plain status is still told apart.
#[tokio::test]
async fn git_data_writes_and_check_reruns_cannot_be_satisfied() {
    let fx = Fx::new();
    let forge = fx.forge(None);
    let merge = BranchMerge {
        branch: "train/1".into(),
        expected_head: HEAD.into(),
        commit: OTHER_HEAD.into(),
        message: "m".into(),
    };
    assert!(matches!(
        forge.merge_into_branch("alpha", &merge, &none()).await,
        Err(Error::Unsupported(op)) if op == "merge_into_branch"
    ));
    let commit = GitlinkCommit {
        branch: "pins".into(),
        main: MAIN.into(),
        message: "m".into(),
        gitlinks: Vec::new(),
    };
    assert!(matches!(
        forge.publish_gitlink_commit("alpha", &commit, &none()).await,
        Err(Error::Unsupported(op)) if op == "publish_gitlink_commit"
    ));
    fx.fake
        .set(|s| s.statuses = vec![json!({"id": 5, "status": "success", "context": "build"})]);
    assert_eq!(
        forge
            .rerun_check("alpha", HEAD, "build", &none())
            .await
            .unwrap(),
        Rerun::NotRerunnable
    );
    assert_eq!(
        forge
            .rerun_check("alpha", HEAD, "other", &none())
            .await
            .unwrap(),
        Rerun::NotFound
    );
    assert!(fx.fake.writes().is_empty());
}

// ---------------------------------------------------------------------------------------
// FORGE-5: finding records, replies and `thread resolve`
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn a_thread_is_opened_when_first_seen_and_unresolved_until_resolved() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    assert!(store.entries.lock().unwrap().is_empty());
    let threads = fx
        .forge(Some(&store))
        .review_threads("alpha", 7)
        .await
        .unwrap();
    assert_eq!(threads.len(), 1);
    assert!(!threads[0].resolved);
    assert_eq!(threads[0].id, tid(t));
    assert!(
        threads[0]
            .seen
            .as_ref()
            .is_some_and(|seen| !seen.is_empty())
    );
    // Opened, not resolved, and by the hub key of this forge, repository, PR and comment.
    let entries = store.entries.lock().unwrap().clone();
    assert_eq!(entries.len(), 1);
    let (k, (value, _)) = entries.iter().next().unwrap();
    assert!(k.starts_with("forge.findings.") && k.len() <= 64);
    let record: Value = serde_json::from_str(value).unwrap();
    assert_eq!(record["thread"], t);
    assert_eq!(record["repo"], "org-alpha/alpha");
    assert!(record.get("resolved").is_none());
    // Reading again opens nothing new.
    fx.forge(Some(&store))
        .review_threads("alpha", 7)
        .await
        .unwrap();
    assert_eq!(store.entries.lock().unwrap().len(), 1);
    // Resolved through the port: the next read says so.
    assert_eq!(
        fx.forge(Some(&store))
            .resolve_review_thread("alpha", 7, HEAD, &tid(t), &none())
            .await
            .unwrap(),
        ThreadResolution::Resolved
    );
    assert!(
        fx.forge(Some(&store))
            .review_threads("alpha", 7)
            .await
            .unwrap()[0]
            .resolved
    );
}

/// r16 F3: an open pull request's evidence counts only the threads FORGE-5 has not resolved.
#[tokio::test]
async fn open_pull_evidence_counts_only_unresolved_threads() {
    let fx = Fx::new();
    let store = Memory::default();
    let first = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    fx.fake
        .thread("bridge-host", "[gpt] (r5, gpt) P2: also", "src/b.rs", 4);
    let unresolved = async || {
        let evidence = fx
            .forge(Some(&store))
            .open_pull_evidence("alpha")
            .await
            .unwrap();
        assert_eq!(evidence.len(), 1);
        evidence[0].unresolved_threads
    };
    assert_eq!(unresolved().await, 2);
    assert_eq!(
        fx.forge(Some(&store))
            .resolve_review_thread("alpha", 7, HEAD, &tid(first), &none())
            .await
            .unwrap(),
        ThreadResolution::Resolved
    );
    assert_eq!(unresolved().await, 1);
}

/// PC-10 for `thread resolve`: reply and resolution once; a restarted process's retry
/// posts nothing and writes nothing.
#[tokio::test]
async fn thread_resolve_is_once_across_a_restart() {
    let fx = Fx::new();
    let store = Memory::default();
    let s = settings();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let asker = Asker::Seat(seat("r5"));
    let got = thread_resolve::resolve(
        &fx.forge(Some(&store)),
        &s,
        "alpha",
        &asker,
        &fx.request(t, HEAD),
        &none(),
    )
    .await
    .unwrap();
    assert_eq!(got, ThreadResolution::Resolved);
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
    // The reply is on the thread (same file and line), with the record's marker.
    let (_, Some(review)) = fx.writes_last() else {
        panic!()
    };
    let c = &review["comments"][0];
    assert_eq!(
        (c["path"].as_str(), c["new_position"].as_u64()),
        (Some("src/a.rs"), Some(3))
    );
    assert!(c["body"].as_str().unwrap().starts_with("Resolved by `r5`."));
    assert!(c["body"].as_str().unwrap().contains("<!-- hgl-ai reply "));
    assert_eq!(review["commit_id"], HEAD);
    let got = thread_resolve::resolve(
        &fx.forge(Some(&store)),
        &s,
        "alpha",
        &asker,
        &fx.request(t, HEAD),
        &none(),
    )
    .await
    .unwrap();
    assert_eq!(got, ThreadResolution::AlreadyResolved);
    assert_eq!(fx.fake.writes().len(), 1);
}

#[tokio::test]
async fn thread_resolve_replies_once_per_authorized_version_at_the_same_head() {
    let fx = Fx::new();
    let store = Memory::default();
    let forge = fx.forge(None).with_existing_findings(&store);
    let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
    let s = settings();
    let request = fx.request(t, HEAD);
    let who = Asker::Seat(s.controller.clone());
    let resolve = async || {
        thread_resolve::resolve(&forge, &s, "alpha", &who, &request, &none())
            .await
            .unwrap()
    };
    assert_eq!(resolve().await, ThreadResolution::Resolved);
    fx.fake.thread("owner-login", "follow up", "src/a.rs", 3);
    assert_eq!(resolve().await, ThreadResolution::Resolved);
    assert_eq!(resolve().await, ThreadResolution::AlreadyResolved);
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 2);
    assert!(forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
}

#[tokio::test]
async fn thread_resolve_claim_cannot_supersede_a_concurrent_publication() {
    for identical in [false, true] {
        let fx = Fx::new();
        let store = Memory::default();
        let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
        let request = fx.request(t, HEAD);
        // Pause after the first resolver reads the open thread, before
        // it reads the hub revision it would claim.
        fx.fake.set(|s| s.suspend_reviews_read = Some(2));
        let mut first = Box::pin(fx.resolve_outcome(&store, &request));
        assert!(futures::poll!(&mut first).is_pending());
        let mut winner = request.clone();
        if !identical {
            winner.reply = "Change declined.".into();
        }
        assert_eq!(
            fx.resolve_outcome(&store, &winner).await,
            ResolveOutcome::Resolved
        );
        let published = findings::read(&store, &key(t)).await.unwrap();
        fx.fake.resume_reviews_read.notify_one();
        assert_eq!(
            first.await,
            if identical {
                ResolveOutcome::AlreadyResolved
            } else {
                ResolveOutcome::FindingChanged {
                    during: "reply publication".into(),
                    reply_acknowledged: false,
                }
            }
        );
        assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
        assert_eq!(findings::read(&store, &key(t)).await.unwrap(), published);
    }
}

#[tokio::test]
async fn thread_resolve_reopening_requires_a_fresh_disposition() {
    for published_first in [false, true] {
        let fx = Fx::new();
        let store = Memory::default();
        let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
        let mut request = fx.request(t, HEAD);
        let mut winner = request.clone();
        winner.reply = "Change declined.".into();
        if published_first {
            // The publication stays the same. Only its integrity changes
            // between the two attempts to resolve at the new head.
            assert_eq!(
                fx.resolve_outcome(&store, &winner).await,
                ResolveOutcome::Resolved
            );
            request.head = OTHER_HEAD.into();
            fx.fake.set(|s| s.head = request.head.clone());
        }
        // Stop after settlement, before the closure reads its hub revision.
        fx.fake
            .set(|s| s.suspend_reviews_read = Some(s.reviews_reads + 5));
        let mut interrupted = Box::pin(fx.resolve_outcome(&store, &request));
        assert!(futures::poll!(&mut interrupted).is_pending());
        drop(interrupted);
        let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
        let old = *record.replies.last().unwrap();
        if !published_first {
            assert_eq!(
                fx.resolve_outcome(&store, &winner).await,
                ResolveOutcome::Resolved
            );
        }
        fx.fake.set(|s| {
            assert_eq!(s.reviews.len(), 3);
            s.reviews.remove(if published_first { 1 } else { 2 });
            assert_eq!(s.reviews[1].2[0]["id"], old);
        });
        let forge = fx.forge(None).with_existing_findings(&store);
        assert!(!forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
        assert_eq!(
            fx.resolve_outcome(&store, &request).await,
            ResolveOutcome::Resolved
        );
        assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 3);
        let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
        let fresh = record.publication.unwrap().disposition.unwrap();
        fx.fake.set(|s| {
            assert_eq!(s.reviews[2].2[0]["id"], fresh.id);
            assert_ne!(s.reviews[1].2[0]["body"], s.reviews[2].2[0]["body"]);
        });
        assert!(forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
        assert_eq!(
            fx.resolve_outcome(&store, &request).await,
            ResolveOutcome::AlreadyResolved
        );
        assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 3);
    }
}

#[tokio::test]
async fn thread_resolve_edit_before_settlement_reports_the_acknowledged_change() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
    let request = fx.request(t, HEAD);
    // The first read after HTTP acknowledgement still finds the marker.
    fx.change_on_read(4, |s| {
        let body = &mut s.reviews[1].2[0]["body"];
        *body = json!(format!("changed {}", body.as_str().unwrap()));
    });
    assert_eq!(
        fx.resolve_outcome(&store, &request).await,
        ResolveOutcome::FindingChanged {
            during: "disposition check".into(),
            reply_acknowledged: true,
        }
    );
    let forge = fx.forge(None).with_existing_findings(&store);
    assert!(!forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
    // hgl-ai#1017: the changed text is not the claim's reply, so it is never taken as the
    // provider's own; the claim holds until its time to live, then a fresh disposition posts.
    assert_eq!(
        fx.resolve_outcome(&store, &request).await,
        ResolveOutcome::FindingChanged {
            during: "pending reply claim".into(),
            reply_acknowledged: false,
        }
    );
    fx.advance(findings::CLAIM_TTL + 1);
    assert_eq!(
        fx.resolve_outcome(&store, &request).await,
        ResolveOutcome::Resolved
    );
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 2);
    assert!(forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    let edited = fx.fake.state.lock().unwrap().reviews[1].2[0]["id"]
        .as_u64()
        .unwrap();
    assert!(
        !record.replies.contains(&edited),
        "the changed text is not the provider's"
    );
}

#[tokio::test]
async fn thread_resolve_rechecks_the_prior_disposition_before_replacing_it() {
    for delete in [true, false] {
        let fx = Fx::new();
        let store = Memory::default();
        let forge = fx.forge(None).with_existing_findings(&store);
        let settings = settings();
        let t = fx
            .fake
            .thread("bridge-host", "[gpt] (alice, gpt) first", "src/a.rs", 1);
        let request = fx.request(t, HEAD);
        let resolve = async |name: &str| {
            let asker = Asker::Seat(seat(name));
            thread_resolve::outcome(
                thread_resolve::resolve(&forge, &settings, "alpha", &asker, &request, &none())
                    .await,
            )
            .unwrap()
        };
        assert_eq!(resolve("alice").await, ResolveOutcome::Resolved);
        let (prior, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
        fx.fake
            .thread("bridge-host", "[gpt] (bob, gpt) follow-up", "src/a.rs", 1);
        // Bob's sixth read verifies the proposal after the closure snapshot.
        let at = fx.fake.state.lock().unwrap().reviews_reads + 6;
        fx.change_on_read(at, move |s| {
            assert_eq!(s.reviews.len(), 4);
            if delete {
                s.reviews.remove(1);
            } else {
                let body = &mut s.reviews[1].2[0]["body"];
                *body = json!(format!("edited {}", body.as_str().unwrap()));
            }
        });
        assert_eq!(
            resolve("bob").await,
            ResolveOutcome::FindingChanged {
                during: "prior disposition".into(),
                reply_acknowledged: true,
            }
        );
        let (current, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
        assert_eq!(current.publication, prior.publication);
        let threads = forge.review_threads("alpha", 7).await.unwrap();
        assert!(!threads[0].resolved);
        let first = threads[0].first_comment.as_ref().unwrap();
        assert_eq!(first.body, "[gpt] (alice, gpt) first");
        assert_eq!(first.author, None, "both authors are outstanding");
        assert_eq!(resolve("bob").await, ResolveOutcome::Forbidden);
        assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 2);
    }
}

#[tokio::test]
async fn thread_resolve_settled_retry_cannot_close_over_an_in_flight_post() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
    let accept = fx.request(t, HEAD);
    fx.fake.set(|s| s.suspend_reviews_read = Some(5));
    let mut first = Box::pin(fx.resolve_outcome(&store, &accept));
    assert!(futures::poll!(&mut first).is_pending());
    drop(first);
    let mut decline = accept.clone();
    decline.reply = "Change declined.".into();
    let (resume, gate) = tokio::sync::oneshot::channel();
    fx.fake.set(|s| s.suspend_review_post = Some(gate));
    let mut competing = Box::pin(fx.resolve_outcome(&store, &decline));
    assert!(futures::poll!(&mut competing).is_pending());
    let claimed = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert!(claimed.0.pending.is_some());
    assert_eq!(claimed.0.replies.len(), 1);
    let retry = fx.resolve_outcome(&store, &accept).await;
    assert_eq!(
        retry,
        ResolveOutcome::FindingChanged {
            during: "pending reply claim".into(),
            reply_acknowledged: true,
        }
    );
    assert_eq!(
        findings::read(&store, &key(t)).await.unwrap(),
        Some(claimed)
    );
    let forge = fx.forge(None).with_existing_findings(&store);
    assert!(!forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
    resume.send(()).unwrap();
    assert_eq!(competing.await, ResolveOutcome::Resolved);
    assert_eq!(
        fx.resolve_outcome(&store, &decline).await,
        ResolveOutcome::AlreadyResolved
    );
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 2);
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert!(record.pending.is_none());
    assert_eq!(
        record.publication.unwrap().disposition.unwrap().id,
        record.replies[1]
    );
}

#[tokio::test]
async fn thread_resolve_settled_retry_reconciles_an_expired_claim_without_reposting() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
    let request = fx.request(t, HEAD);
    fx.fake.set(|s| s.suspend_reviews_read = Some(5));
    let mut first = Box::pin(fx.resolve_outcome(&store, &request));
    assert!(futures::poll!(&mut first).is_pending());
    drop(first);

    let mut other = request.clone();
    other.reply = "Another reply.".into();
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    assert_eq!(
        fx.resolve_outcome(&store, &other).await,
        ResolveOutcome::Indeterminate {
            reply_acknowledged: false
        }
    );
    fx.advance(findings::CLAIM_TTL + 1);
    assert_eq!(
        fx.resolve_outcome(&store, &request).await,
        ResolveOutcome::Resolved
    );
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 2);
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert!(record.pending.is_none());
    assert_eq!(record.replies.len(), 2);
    assert_eq!(
        record.publication.unwrap().disposition.unwrap().id,
        record.replies[0]
    );
}

#[tokio::test]
async fn thread_resolve_pending_claim_is_a_typed_json_conflict() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
    let request = fx.request(t, HEAD);
    fx.fake.set(|s| s.suspend_reviews_read = Some(2));
    let mut first = Box::pin(fx.resolve_outcome(&store, &request));
    assert!(futures::poll!(&mut first).is_pending());
    let (mut record, rev) = findings::ensure_open(&store, &key(t)).await.unwrap();
    record.pending = Some(findings::Pending {
        owner: findings::nonce(),
        head: HEAD.into(),
        reply: findings::reply_digest("another disposition"),
        at: fx.now(),
        login: None,
        text: None,
    });
    let claim = findings::replace(&store, &key(t), &record, rev)
        .await
        .unwrap()
        .unwrap();
    fx.fake.resume_reviews_read.notify_one();
    assert_eq!(
        serde_json::to_value(first.await).unwrap(),
        json!({
            "outcome":"finding_changed", "during":"pending reply claim", "reply_acknowledged":false
        })
    );
    assert_eq!(
        findings::read(&store, &key(t)).await.unwrap(),
        Some((record, claim))
    );
    assert!(fx.fake.writes().is_empty());
}

#[tokio::test]
async fn thread_resolve_requires_the_acknowledged_disposition_through_land() {
    // Closure snapshot, pre-publication verification, post-publication
    // verification and an independent read after a successful resolution.
    for at in [5, 6, 7, 8] {
        for delete in [false, true] {
            let fx = Fx::new();
            let store = Memory::default();
            let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
            let request = fx.request(t, HEAD);
            fx.change_on_read(at, move |s| {
                if delete {
                    s.reviews.pop().unwrap();
                } else {
                    let body = &mut s.reviews[1].2[0]["body"];
                    *body = json!(format!("changed {}", body.as_str().unwrap()));
                }
            });
            let result = fx.resolve_outcome(&store, &request).await;
            if at == 8 {
                assert_eq!(result, ResolveOutcome::Resolved);
            } else {
                assert!(
                    matches!(
                        result,
                        ResolveOutcome::FindingChanged {
                            reply_acknowledged: true,
                            ..
                        }
                    ),
                    "{at}: {result:?}"
                );
            }
            let forge = fx.forge(None).with_existing_findings(&store);
            assert!(!forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
            assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
            assert_eq!(
                fx.resolve_outcome(&store, &request).await,
                ResolveOutcome::Resolved
            );
            assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 2);
            assert!(forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
        }
    }
}

#[tokio::test]
async fn thread_resolve_edit_in_place_invalidates_authorization_marker_and_coverage() {
    for at in [2, 3, 5, 6, 7, 8] {
        let fx = Fx::new();
        let store = Memory::default();
        let t = fx.fake.thread("owner-login", "first", "src/a.rs", 3);
        // Editing a comment older than the newest leaves both IDs unchanged.
        fx.fake.thread("owner-login", "second", "src/a.rs", 3);
        let request = fx.request(t, HEAD);
        fx.change_on_read(at, |s| s.reviews[0].2[0]["body"] = json!("unseen edit"));
        let result = fx.resolve_outcome(&store, &request).await;
        let posted = at > 3;
        if at == 8 {
            assert_eq!(result, ResolveOutcome::Resolved);
        } else {
            assert!(
                matches!(result, ResolveOutcome::FindingChanged {
                reply_acknowledged, ..
            } if reply_acknowledged == posted),
                "{at}: {result:?}"
            );
        }
        let forge = fx.forge(None).with_existing_findings(&store);
        let threads = forge.review_threads("alpha", 7).await.unwrap();
        assert!(!threads[0].resolved);
        assert_eq!(
            threads[0].first_comment.as_ref().unwrap().body,
            "unseen edit"
        );
        assert_eq!(fx.fake.posts_to("pulls/7/reviews"), usize::from(posted));
        assert_eq!(
            fx.resolve_outcome(&store, &request).await,
            ResolveOutcome::Resolved
        );
        assert_eq!(
            fx.resolve_outcome(&store, &request).await,
            ResolveOutcome::AlreadyResolved
        );
        assert_eq!(fx.fake.posts_to("pulls/7/reviews"), usize::from(posted) + 1);
    }
}

#[tokio::test]
async fn thread_resolve_retains_own_replies_across_the_old_history_limit() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
    for n in 1..=65 {
        let head = format!("{n:040x}");
        fx.fake.set(|s| s.head = head.clone());
        let request = fx.request(t, &head);
        assert_eq!(
            fx.resolve_outcome(&store, &request).await,
            ResolveOutcome::Resolved,
            "head {n}"
        );
        if n >= 64 {
            assert_eq!(
                fx.resolve_outcome(&store, &request).await,
                ResolveOutcome::AlreadyResolved
            );
        }
        assert_eq!(fx.fake.posts_to("pulls/7/reviews"), n);
    }
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert_eq!(record.resolved.unwrap().covered, t);
}

#[tokio::test]
async fn thread_resolve_limit_includes_attribution_and_provider_marker() {
    use hgl_ai_proto::review_thread::{MAX_DISPOSITION, MAX_REPLY, Resolve};
    let fx = Fx::new();
    let store = Memory::default();
    let mut s = settings();
    s.controller = seat(&"c".repeat(32));
    let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
    let mut draft = Resolve {
        repo: "alpha".into(),
        pr: 7,
        thread: t,
        head: HEAD.into(),
        reply: "a".repeat(MAX_DISPOSITION),
    };
    draft.validate().unwrap();
    let mut request = fx.request(t, HEAD);
    request.reply = draft.reply.clone();
    draft.reply.push('x');
    assert!(draft.validate().is_err());
    assert_eq!(
        thread_resolve::resolve(
            &fx.forge(Some(&store)),
            &s,
            "alpha",
            &Asker::Seat(s.controller.clone()),
            &request,
            &none(),
        )
        .await
        .unwrap(),
        ThreadResolution::Resolved
    );
    let (_, Some(review)) = fx.writes_last() else {
        panic!()
    };
    assert_eq!(
        review["comments"][0]["body"].as_str().unwrap().len(),
        MAX_REPLY
    );
}

#[tokio::test]
async fn thread_resolve_distinguishes_post_loss_from_failure_after_acknowledgement() {
    // First head after POST, missing reply at read-back, failed subsequent
    // closure read and a failed final head verification.
    for case in ["lost", "server", "head", "lookup", "closure", "final"] {
        let fx = Fx::new();
        let store = Memory::default();
        let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
        fx.fake.set(|s| match case {
            "lost" => s.review_answer = Answer::Lost,
            "server" => s.review_answer = Answer::Status(503),
            "lookup" => {
                s.on_pull_read = Some((
                    3,
                    Box::new(|s| {
                        s.reviews.pop();
                    }),
                ))
            }
            _ => {
                let at = match case {
                    "head" => 3,
                    "closure" => 4,
                    "final" => 7,
                    _ => unreachable!(),
                };
                s.on_pull_read = Some((at, Box::new(|s| s.pull_fails = true)));
            }
        });
        let forge = fx.forge(None).with_existing_findings(&store);
        let result = thread_resolve::resolve(
            &forge,
            &settings(),
            "alpha",
            &Asker::Owner,
            &fx.request(t, HEAD),
            &none(),
        )
        .await;
        assert_eq!(
            thread_resolve::outcome(result).unwrap(),
            ResolveOutcome::Indeterminate {
                reply_acknowledged: !matches!(case, "lost" | "server"),
            },
            "{case}"
        );
        assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
        assert!(
            !forge.review_threads("alpha", 7).await.unwrap()[0].resolved,
            "{case}"
        );
    }
}

/// PC-10 at the worst moment: the reply was made but its answer was lost. The thread is
/// still unresolved (the gate still blocks); the retry finds the reply by its marker,
/// posts none, and resolves.
#[tokio::test]
async fn a_reply_whose_answer_was_lost_is_found_by_its_marker_not_posted_again() {
    let fx = Fx::new();
    let store = Memory::default();
    let s = settings();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let asker = Asker::Seat(seat("r5"));
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    let err = thread_resolve::resolve(
        &fx.forge(Some(&store)),
        &s,
        "alpha",
        &asker,
        &fx.request(t, HEAD),
        &none(),
    )
    .await
    .unwrap_err();
    assert!(!err.to_string().contains("secret"), "{err}");
    let threads = fx
        .forge(Some(&store))
        .review_threads("alpha", 7)
        .await
        .unwrap();
    assert_eq!(threads.len(), 1, "the reply joined the thread");
    assert!(!threads[0].resolved);
    fx.fake.set(|s| s.review_answer = Answer::Ok);
    let got = thread_resolve::resolve(
        &fx.forge(Some(&store)),
        &s,
        "alpha",
        &asker,
        &fx.request(t, HEAD),
        &none(),
    )
    .await
    .unwrap();
    assert_eq!(got, ThreadResolution::Resolved);
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
}

/// An answer cut short is not read as a failure: the reply is found on the thread.
#[tokio::test]
async fn a_truncated_answer_is_settled_by_reading_the_thread() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    fx.fake.set(|s| s.review_answer = Answer::Truncated);
    let got = fx
        .forge(Some(&store))
        .reply_to_review_thread("alpha", 7, HEAD, &tid(t), "fixed", &none())
        .await
        .unwrap();
    assert!(
        matches!(&got, ThreadReply::Posted(p) if p.created_at.as_deref() == Some("2026-12-03T11:00:00Z")),
        "{got:?}"
    );
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
}

/// A refused reply leaves the thread open, and the error carries no reply body (PC-4).
#[tokio::test]
async fn a_refused_reply_leaves_the_thread_open() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    fx.fake.set(|s| s.review_answer = Answer::Status(422));
    let err = thread_resolve::resolve(
        &fx.forge(Some(&store)),
        &settings(),
        "alpha",
        &Asker::Owner,
        &fx.request(t, HEAD),
        &none(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("HTTP 422"), "{err}");
    assert!(!err.to_string().contains("secret"), "{err}");
    assert!(
        !fx.forge(Some(&store))
            .review_threads("alpha", 7)
            .await
            .unwrap()[0]
            .resolved
    );
}

/// A head-bound publication cannot satisfy a retry after a push.
#[tokio::test]
async fn a_retry_after_the_head_moved_refuses_the_stale_head() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    fx.forge(Some(&store))
        .resolve_review_thread("alpha", 7, HEAD, &tid(t), &none())
        .await
        .unwrap();
    let before = findings::read(&store, &key(t)).await.unwrap();
    fx.fake.set(|s| s.head = OTHER_HEAD.into());
    assert_eq!(
        fx.forge(Some(&store))
            .resolve_review_thread("alpha", 7, HEAD, &tid(t), &none())
            .await
            .unwrap(),
        ThreadResolution::HeadMoved {
            head: OTHER_HEAD.into()
        }
    );
    assert_eq!(findings::read(&store, &key(t)).await.unwrap(), before);
    assert!(fx.fake.writes().is_empty());
}

#[tokio::test]
async fn thread_resolve_rechecks_the_head_after_a_concurrent_publication() {
    for moved in [false, true] {
        let fx = Fx::new();
        let store = Memory::default();
        let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
        let forge = fx.forge(None).with_existing_findings(&store);
        let s = settings();
        let request = fx.request(t, HEAD);
        let resolve = async || {
            thread_resolve::outcome(
                thread_resolve::resolve(&forge, &s, "alpha", &Asker::Owner, &request, &none())
                    .await,
            )
            .unwrap()
        };
        // The reply has been acknowledged and settled. Pause the first
        // resolver at the closure's conversation read, before the hub read.
        fx.fake.set(|s| s.suspend_reviews_read = Some(5));
        let mut first = Box::pin(resolve());
        assert!(futures::poll!(&mut first).is_pending());
        let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
        assert_eq!(record.replies.len(), 1);
        assert!(record.pending.is_none() && record.resolved.is_none());
        assert_eq!(resolve().await, ResolveOutcome::Resolved);
        let published = findings::read(&store, &key(t)).await.unwrap();
        if moved {
            fx.fake.set(|s| s.head = OTHER_HEAD.into());
        }
        fx.fake.resume_reviews_read.notify_one();
        assert_eq!(
            first.await,
            if moved {
                ResolveOutcome::HeadMovedAfterWrite {
                    operation: "reply_to_review_thread".into(),
                    head: OTHER_HEAD.into(),
                }
            } else {
                ResolveOutcome::AlreadyResolved
            }
        );
        assert_eq!(findings::read(&store, &key(t)).await.unwrap(), published);
        assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
        assert_eq!(
            forge.review_threads("alpha", 7).await.unwrap()[0].resolved,
            !moved
        );
    }
}

/// PC-1: a head that moved is refused before the reply, with the head the forge has.
#[tokio::test]
async fn a_moved_head_writes_nothing() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    fx.fake.set(|s| s.head = OTHER_HEAD.into());
    let got = thread_resolve::resolve(
        &fx.forge(Some(&store)),
        &settings(),
        "alpha",
        &Asker::Owner,
        &fx.request(t, HEAD),
        &none(),
    )
    .await
    .unwrap();
    assert_eq!(
        got,
        ThreadResolution::HeadMoved {
            head: OTHER_HEAD.into()
        }
    );
    assert!(fx.fake.writes().is_empty());
    assert!(
        !fx.forge(Some(&store))
            .review_threads("alpha", 7)
            .await
            .unwrap()[0]
            .resolved
    );
}

/// The reply checks its head three times. A move at the next check is
/// already after a post, even though the closure has not yet been written.
#[tokio::test]
async fn thread_resolve_reports_the_write_when_the_head_moves() {
    for (at, expected) in [
        (3, "reply_to_review_thread"),
        (4, "reply_to_review_thread"),
        (6, "resolve_review_thread"),
        // The head read after the CAS that made the resolution authoritative.
        (7, "resolve_review_thread"),
        (8, "resolve_review_thread"),
    ] {
        let fx = Fx::new();
        let store = Memory::default();
        let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
        fx.fake
            .set(|s| s.on_pull_read = Some((at, Box::new(|s| s.head = OTHER_HEAD.into()))));
        let forge = fx.forge(None).with_existing_findings(&store);
        let s = settings();
        let result = thread_resolve::resolve(
            &forge,
            &s,
            "alpha",
            &Asker::Seat(s.controller.clone()),
            &fx.request(t, HEAD),
            &none(),
        )
        .await;
        assert!(
            matches!(&result, Err(Error::ThreadWriteHeadMoved { operation, head })
            if *operation == expected && head == OTHER_HEAD),
            "{at}: {result:?}"
        );
        assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
        assert!(!forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
    }
}

/// Race the proposal, verification and publication. Never adopt the
/// other writer's revision.
#[tokio::test]
async fn thread_resolve_refuses_a_changed_finding_revision() {
    for (at, phase) in [
        (4, "closure"),
        (6, "closure confirmation"),
        (7, "closure verification"),
        (8, "closure verification"),
    ] {
        let fx = Fx::new();
        let store = Arc::new(Memory::default());
        let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
        let other = store.clone();
        fx.fake.set(|s| {
            s.on_pull_read = Some((
                at,
                Box::new(move |_| {
                    let mut entries = other.entries.lock().unwrap();
                    let (value, rev) = entries.get_mut(&key(t).key()).unwrap();
                    let mut record: findings::FindingRecord = serde_json::from_str(value).unwrap();
                    record.add_reply(999);
                    record.resolved = None;
                    record.publication = None;
                    *value = serde_json::to_string(&record).unwrap();
                    *rev += 1;
                }),
            ))
        });
        let forge = fx.forge(None).with_existing_findings(store.as_ref());
        let s = settings();
        let result = thread_resolve::resolve(
            &forge,
            &s,
            "alpha",
            &Asker::Seat(s.controller.clone()),
            &fx.request(t, HEAD),
            &none(),
        )
        .await;
        assert_eq!(
            thread_resolve::outcome(result).unwrap(),
            ResolveOutcome::FindingChanged {
                during: phase.into(),
                reply_acknowledged: true,
            }
        );
        let (record, _) = findings::read(store.as_ref(), &key(t))
            .await
            .unwrap()
            .unwrap();
        assert!(record.replies.contains(&999));
        assert!(record.resolved.is_none());
        assert!(!forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
    }
}

#[tokio::test]
async fn thread_resolve_interrupted_verification_cannot_satisfy_land_or_a_retry() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
    let s = settings();
    let request = fx.request(t, HEAD);
    let forge = fx.forge(None).with_existing_findings(&store);
    let resolve = async || {
        thread_resolve::resolve(&forge, &s, "alpha", &Asker::Owner, &request, &none()).await
    };
    // Authorization, two reply reads, marker lookup, closure snapshot, then
    // the conversation check after writing the proposal.
    fx.fake.set(|s| s.suspend_reviews_read = Some(6));
    let mut first = Box::pin(resolve());
    assert!(futures::poll!(&mut first).is_pending());
    assert!(!forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
    fx.fake.set(|s| s.pull_fails = true);
    assert!(resolve().await.is_err(), "a retry cannot skip verification");
    drop(first);
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert!(record.closing.is_some() && record.resolved.is_none());
    fx.fake.set(|s| s.pull_fails = false);
    assert_eq!(resolve().await.unwrap(), ThreadResolution::Resolved);
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
}

/// Drop the first publication acknowledgement, optionally after committing
/// and changing the PR. Later requests go through normally.
struct LostPublication {
    inner: Memory,
    fault: Mutex<Option<(bool, Hook)>>,
}

impl findings::FindingStore for LostPublication {
    fn get<'a>(&'a self, key: &'a str) -> Boxed<'a, Result<Option<(String, u64)>>> {
        self.inner.get(key)
    }

    fn create<'a>(&'a self, key: &'a str, value: &'a str) -> Boxed<'a, Result<bool>> {
        self.inner.create(key, value)
    }

    fn update<'a>(
        &'a self,
        key: &'a str,
        value: &'a str,
        revision: u64,
    ) -> Boxed<'a, Result<Option<u64>>> {
        Box::pin(async move {
            let record: findings::FindingRecord = serde_json::from_str(value).unwrap();
            let fault = record
                .publication
                .and_then(|_| self.fault.lock().unwrap().take());
            let Some((commit, after)) = fault else {
                return self.inner.update(key, value, revision).await;
            };
            if commit {
                assert!(self.inner.update(key, value, revision).await?.is_some());
            }
            after();
            Err(Error::Response {
                what: "hub".into(),
                msg: "lost publication answer".into(),
            })
        })
    }
}

#[tokio::test]
async fn thread_resolve_reconciles_lost_publication_even_when_the_head_moves() {
    for (commit, moved) in [(false, false), (true, false), (true, true)] {
        let fx = Fx::new();
        let fake = fx.fake.clone();
        let store = LostPublication {
            inner: Memory::default(),
            fault: Mutex::new(Some((
                commit,
                Box::new(move || {
                    if moved {
                        fake.set(|s| s.head = OTHER_HEAD.into());
                    }
                }),
            ))),
        };
        let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
        let s = settings();
        let forge = fx.forge(None).with_existing_findings(&store);
        let resolve = async |head: &str| {
            thread_resolve::outcome(
                thread_resolve::resolve(
                    &forge,
                    &s,
                    "alpha",
                    &Asker::Owner,
                    &fx.request(t, head),
                    &none(),
                )
                .await,
            )
            .unwrap()
        };
        let first = resolve(HEAD).await;
        assert!(store.fault.lock().unwrap().is_none());
        assert_eq!(
            first,
            if moved {
                ResolveOutcome::HeadMovedAfterWrite {
                    operation: "resolve_review_thread".into(),
                    head: OTHER_HEAD.into(),
                }
            } else if commit {
                ResolveOutcome::Resolved
            } else {
                ResolveOutcome::Indeterminate {
                    reply_acknowledged: true,
                }
            }
        );
        let closed = commit && !moved;
        assert_eq!(
            forge.review_threads("alpha", 7).await.unwrap()[0].resolved,
            closed
        );
        assert_eq!(
            resolve(if moved { OTHER_HEAD } else { HEAD }).await,
            if closed {
                ResolveOutcome::AlreadyResolved
            } else {
                ResolveOutcome::Resolved
            }
        );
        assert_eq!(
            fx.fake.posts_to("pulls/7/reviews"),
            if moved { 2 } else { 1 }
        );
    }
}

/// A store where another writer changes the record just before this one's first update:
/// two replies that read the same revision, the other's claim landing first.
struct Racing {
    inner: Memory,
    raced: Mutex<bool>,
}

impl findings::FindingStore for Racing {
    fn get<'a>(&'a self, key: &'a str) -> Boxed<'a, Result<Option<(String, u64)>>> {
        self.inner.get(key)
    }

    fn create<'a>(&'a self, key: &'a str, value: &'a str) -> Boxed<'a, Result<bool>> {
        self.inner.create(key, value)
    }

    fn update<'a>(
        &'a self,
        key: &'a str,
        value: &'a str,
        revision: u64,
    ) -> Boxed<'a, Result<Option<u64>>> {
        let first = !std::mem::replace(&mut *self.raced.lock().unwrap(), true);
        if first {
            // The other reply's claim, at the same revision.
            let mut e = self.inner.entries.lock().unwrap();
            if let Some((v, rev)) = e.get_mut(key) {
                let mut r: Value = serde_json::from_str(v).unwrap();
                r["pending"] =
                    json!({"owner": "f".repeat(32), "head": HEAD, "reply": "e".repeat(32)});
                *v = r.to_string();
                *rev += 1000;
            }
        }
        self.inner.update(key, value, revision)
    }
}

/// PC-11: two identical replies start together. The one whose claim loses the revision
/// check posts nothing and says another is in progress.
#[tokio::test]
async fn of_two_replies_started_together_only_one_posts() {
    let fx = Fx::new();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let store = Racing {
        inner: Memory::default(),
        raced: Mutex::new(false),
    };
    let forge = ForgejoForge::with_transport(
        fx.fake.clone(),
        resolved_repo(),
        RoleCredential {
            role: Some("bridge".into()),
            token_file: Some(fx.tok.clone()),
            landing_token_file: None,
        },
    )
    .unwrap()
    .with_findings(&store);
    let err = forge
        .reply_to_review_thread("alpha", 7, HEAD, &tid(t), "fixed", &none())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::FindingChanged("reply claim")));
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 0);
}

/// A record that is not this thread's, or does not read, is an error: never a resolution.
#[tokio::test]
async fn a_record_that_is_not_the_threads_is_an_error() {
    let fx = Fx::new();
    let store = Memory::default();
    fx.fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    fx.forge(Some(&store))
        .review_threads("alpha", 7)
        .await
        .unwrap();
    for bad in [
        json!({"forge": API, "repo": "org-alpha/alpha", "pr": 8, "thread": 102,
               "marker": "0".repeat(32), "resolved": {"head": HEAD}}),
        json!({"forge": API, "repo": "org-alpha/alpha", "pr": 7, "thread": 102,
               "marker": "0".repeat(32), "resolved": {"head": "nope"}}),
        json!("resolved"),
    ] {
        for (value, _) in store.entries.lock().unwrap().values_mut() {
            *value = bad.to_string();
        }
        let err = fx
            .forge(Some(&store))
            .review_threads("alpha", 7)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("finding record"), "{err}");
    }
}

/// Without the hub's records nothing is resolved and nothing can be: resolving cannot be
/// satisfied and no write is made. A reply still posts (with no marker).
#[tokio::test]
async fn without_records_every_thread_is_unresolved_and_resolve_cannot_be_satisfied() {
    let fx = Fx::new();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let forge = fx.forge(None);
    assert!(!forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
    let err = forge
        .resolve_review_thread("alpha", 7, HEAD, &tid(t), &none())
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Unsupported(ref op) if op == "resolve_review_thread"),
        "{err}"
    );
    assert!(fx.fake.writes().is_empty());
}

/// FORGE-5's acceptance: after a clean receipt, a thread the owner opens at the same head
/// blocks the landing, with or without a record of it yet; another seat's resolve and a
/// second clean receipt do not close it; the owner's resolve does.
#[tokio::test]
async fn a_late_owner_thread_after_a_clean_receipt_blocks() {
    let fx = Fx::new();
    let store = Memory::default();
    let s = settings();
    let blocking =
        |threads: &[ReviewThread]| crate::gate::unresolved_threads(threads, &s.review_bot).other;
    let r5 = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let forge = fx.forge(Some(&store));
    thread_resolve::resolve(
        &forge,
        &s,
        "alpha",
        &Asker::Seat(seat("r5")),
        &fx.request(r5, HEAD),
        &none(),
    )
    .await
    .unwrap();
    // The clean receipt (a comment on the pull request).
    forge
        .post_comment("alpha", 7, "[gpt] (r6, gpt) Receipt: clean at HEAD")
        .await
        .unwrap();
    assert_eq!(
        blocking(&forge.review_threads("alpha", 7).await.unwrap()),
        0
    );
    // The owner's late thread, never seen by the hub: it blocks.
    let owner = fx
        .fake
        .thread("owner-login", "Why this default?", "src/b.rs", 9);
    let before = store.entries.lock().unwrap().len();
    assert_eq!(
        blocking(
            &fx.forge(Some(&store))
                .review_threads("alpha", 7)
                .await
                .unwrap()
        ),
        1
    );
    assert_eq!(
        store.entries.lock().unwrap().len(),
        before + 1,
        "opened when seen"
    );
    // A second reviewer's clean receipt closes nothing.
    forge
        .post_comment("alpha", 7, "[claude] (r9, opus) Receipt: clean at HEAD")
        .await
        .unwrap();
    assert_eq!(
        blocking(&forge.review_threads("alpha", 7).await.unwrap()),
        1
    );
    // A reviewer seat may not resolve the owner's thread (PC-12); nothing is written.
    let writes = fx.fake.writes().len();
    let err = thread_resolve::resolve(
        &forge,
        &s,
        "alpha",
        &Asker::Seat(seat("r9")),
        &fx.request(owner, HEAD),
        &none(),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("only the thread's opener"),
        "{err}"
    );
    assert_eq!(fx.fake.writes().len(), writes);
    assert_eq!(
        blocking(&forge.review_threads("alpha", 7).await.unwrap()),
        1
    );
    // The owner's resolve closes it.
    assert_eq!(
        thread_resolve::resolve(
            &forge,
            &s,
            "alpha",
            &Asker::Owner,
            &fx.request(owner, HEAD),
            &none()
        )
        .await
        .unwrap(),
        ThreadResolution::Resolved
    );
    assert_eq!(
        blocking(&forge.review_threads("alpha", 7).await.unwrap()),
        0
    );
}

/// PC-12: the opener's seat, the owner and the controller may resolve; another seat is
/// refused before any write; a seat named by a login outside the fleet counts for nothing.
#[tokio::test]
async fn thread_resolve_by_another_seat_is_refused() {
    let s = settings();
    for (asker, opened_by, body, allowed) in [
        (
            Asker::Seat(seat("r5")),
            "bridge-host",
            "[gpt] (r5, gpt) P1",
            true,
        ),
        (
            Asker::Seat(seat("w5")),
            "bridge-host",
            "[gpt] (r5, gpt) P1",
            false,
        ),
        (
            Asker::Seat(s.controller.clone()),
            "bridge-host",
            "[gpt] (r5, gpt) P1",
            true,
        ),
        (Asker::Owner, "bridge-host", "[gpt] (r5, gpt) P1", true),
        (
            Asker::Seat(seat("w5")),
            "outsider",
            "[gpt] (w5, gpt) P1",
            false,
        ),
        (
            Asker::Seat(seat("w5")),
            "owner-login",
            "[gpt] (w5, gpt) P1",
            false,
        ),
        (
            Asker::Seat(seat("r5")),
            "bridge-host",
            "no header (r5)",
            false,
        ),
    ] {
        let fx = Fx::new();
        let store = Memory::default();
        let t = fx.fake.thread(opened_by, body, "src/a.rs", 3);
        let got = thread_resolve::resolve(
            &fx.forge(None).with_existing_findings(&store),
            &s,
            "alpha",
            &asker,
            &fx.request(t, HEAD),
            &none(),
        )
        .await;
        let what = format!("{asker:?} on a thread by {opened_by}: {body}");
        if allowed {
            assert_eq!(got.unwrap(), ThreadResolution::Resolved, "{what}");
        } else {
            assert!(matches!(got, Err(Error::ThreadForbidden)), "{what}");
            assert!(store.entries.lock().unwrap().is_empty(), "{what}");
            assert!(fx.fake.writes().is_empty(), "{what}");
        }
    }
}

// ---------------------------------------------------------------------------------------
// The provider's own forms
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn labels_are_by_name_and_a_numeric_name_is_never_an_id() {
    let fx = Fx::new();
    let forge = fx.forge(None);
    forge.add_label("alpha", 7, "ready").await.unwrap();
    forge.add_label("alpha", 7, "7").await.unwrap();
    assert_eq!(
        fx.fake.state.lock().unwrap().issue_labels,
        ["tier-2", "ready", "7"]
    );
    // Not defined in the repository: an error, not a silent no-op.
    assert!(forge.add_label("alpha", 7, "missing").await.is_err());
    forge.remove_label("alpha", 7, "7").await.unwrap();
    // Deleted by its own ID (3), not as label ID 7.
    assert!(
        fx.fake
            .writes()
            .iter()
            .any(|(w, _)| *w == format!("DELETE {R}/issues/7/labels/3"))
    );
    forge.remove_label("alpha", 7, "ready").await.unwrap();
    let deletes = |fx: &Fx| {
        fx.fake
            .writes()
            .iter()
            .filter(|(w, _)| w.starts_with("DELETE"))
            .count()
    };
    let before = deletes(&fx);
    // Absent already: nothing to do, nothing written.
    forge.remove_label("alpha", 7, "ready").await.unwrap();
    assert_eq!(deletes(&fx), before);
    assert_eq!(fx.fake.state.lock().unwrap().issue_labels, ["tier-2"]);
}

/// hgl-ai#1838: the success status settles a comment, so a body that does not read is
/// `Posted` with no time. A transport lost after the write is an error, and the retry reads
/// the comment back instead of writing it again.
#[tokio::test]
async fn an_unreadable_comment_answer_is_posted_and_a_lost_one_is_read_back_on_retry() {
    let fx = Fx::new();
    let forge = fx.forge(None);
    let s = settings();
    let writes = || fx.fake.writes().len();

    fx.fake.set(|f| f.comment_answer = Answer::Truncated);
    let posted = forge
        .post_comment_unless_declined("alpha", 7, "findings")
        .await
        .unwrap();
    assert_eq!(
        posted,
        CommentOutcome::Posted(PostedComment { created_at: None })
    );
    assert_eq!(writes(), 1);

    fx.fake.set(|f| f.comment_answer = Answer::Lost);
    let post = async || {
        let text = "[claude] Approved: read in full";
        crate::verdict::post_once(&forge, &s, "alpha", 7, "Approved", HEAD, text).await
    };
    assert!(matches!(post().await, Err(Error::Response { .. })));
    assert_eq!(writes(), 2);
    post().await.unwrap();
    assert_eq!(writes(), 2);
}

#[tokio::test]
async fn gate_speed_http_401_and_429_are_definite_refusals() {
    let fx = Fx::new();
    let forge = fx.forge(None);
    fx.fake.set(|f| f.comment_status = 401);
    assert!(matches!(
        forge
            .post_comment_unless_declined("alpha", 7, "gate speed")
            .await
            .unwrap(),
        CommentOutcome::Declined
    ));
    fx.fake.set(|f| f.comment_status = 429);
    let result = forge
        .post_comment_unless_declined("alpha", 7, "gate speed")
        .await;
    assert!(matches!(result, Err(Error::RateLimited(_))));
    assert!(fx.fake.state.lock().unwrap().issue_comments.is_empty());
    fx.fake.set(|f| f.comment_status = 201);
    assert!(matches!(
        forge
            .post_comment_unless_declined("alpha", 7, "gate speed")
            .await
            .unwrap(),
        CommentOutcome::Posted(_)
    ));
    assert_eq!(fx.fake.state.lock().unwrap().issue_comments.len(), 1);
}

#[tokio::test]
async fn a_label_is_renamed_by_its_name_ignoring_case_and_keeps_its_id() {
    let fx = Fx::new();
    fx.fake
        .set(|s| s.repo_labels = vec![(2, "tier-2".into()), (3, "CODEX".into())]);
    let forge = fx.forge(None);
    // The preview finds CODEX for the legacy `codex` (labels::migrate folds case): apply must too.
    forge
        .rename_label("alpha", "codex", "Up next")
        .await
        .unwrap();
    assert_eq!(
        fx.writes_last(),
        (
            format!("PATCH {R}/labels/3"),
            Some(json!({"name": "Up next"}))
        )
    );
    assert_eq!(fx.fake.writes().len(), 1);
}

#[tokio::test]
async fn labels_that_differ_only_in_case_are_refused_before_any_write() {
    let fx = Fx::new();
    fx.fake.set(|s| {
        s.repo_labels = vec![
            (2, "tier-2".into()),
            (3, "codex".into()),
            (4, "CODEX".into()),
        ];
    });
    let forge = fx.forge(None);
    // Ambiguous for any name that folds to both: nothing is renamed.
    assert!(
        forge
            .rename_label("alpha", "codex", "Up next")
            .await
            .is_err()
    );
    assert!(
        forge
            .rename_label("alpha", "Codex", "Up next")
            .await
            .is_err()
    );
    // The whole list is refused too, so a migration plan that reads it writes nothing.
    assert!(forge.repo_label_names("alpha").await.is_err());
    assert!(fx.fake.writes().is_empty());
}

#[tokio::test]
async fn a_draft_is_opened_with_the_wip_prefix_and_keeps_it_on_retitle() {
    let fx = Fx::new();
    let forge = fx.forge(None);
    let request = NewPullRequest {
        title: "Pins".into(),
        body: "b".into(),
        branch: "hgl-ai/pins".into(),
        base: "main".into(),
        draft: true,
    };
    let opened = forge.open_pull_request("alpha", &request).await.unwrap();
    assert_eq!((opened.number, opened.head), (8, "c".repeat(40)));
    let (_, Some(body)) = fx.writes_last() else {
        panic!()
    };
    assert_eq!(body["title"], "WIP: Pins");
    fx.fake.set(|s| s.title = "WIP: Batch".into());
    forge
        .retitle_pull_request("alpha", 7, "Batch 2")
        .await
        .unwrap();
    assert_eq!(fx.fake.state.lock().unwrap().title, "WIP: Batch 2");
    // A literal prefix is part of the title, marked again like any other.
    forge
        .retitle_pull_request("alpha", 7, "WIP: investigate")
        .await
        .unwrap();
    assert_eq!(fx.fake.state.lock().unwrap().title, "WIP: WIP: investigate");
    fx.fake.set(|s| s.title = "Batch".into());
    forge
        .retitle_pull_request("alpha", 7, "Batch 3")
        .await
        .unwrap();
    assert_eq!(fx.fake.state.lock().unwrap().title, "Batch 3");
}

/// An issue's labels are sent as Forgejo's IDs; a name the repository lacks is refused
/// before the issue is made.
#[tokio::test]
async fn an_issue_takes_label_ids_and_an_unknown_label_writes_nothing() {
    let fx = Fx::new();
    let forge = fx.forge(None);
    let mut issue = crate::forge::NewIssue {
        key: "q833/a".into(),
        first_attempt: chrono::Utc::now(),
        title: "t".into(),
        body: "b".into(),
        labels: vec!["tier-2".into(), "ready".into()],
    };
    let made = forge.create_issue("alpha", &issue, &none()).await.unwrap();
    assert!(made.created);
    let (_, Some(body)) = fx.writes_last() else {
        panic!()
    };
    assert_eq!(body["labels"], json!([2, 1]));
    issue.key = "q833/b".into();
    issue.labels = vec!["missing".into()];
    let writes = fx.fake.writes().len();
    assert!(forge.create_issue("alpha", &issue, &none()).await.is_err());
    assert_eq!(fx.fake.writes().len(), writes);
}

/// No credential: every write is refused before any request.
#[tokio::test]
async fn writes_without_a_credential_are_refused_before_any_request() {
    let fx = Fx::new();
    let forge =
        ForgejoForge::with_transport(fx.fake.clone(), resolved_repo(), RoleCredential::default())
            .unwrap();
    assert!(matches!(
        forge.post_comment_unless_declined("alpha", 7, "x").await,
        Err(Error::Auth(_))
    ));
    assert!(matches!(
        forge.retitle_pull_request("alpha", 7, "x").await,
        Err(Error::Auth(_))
    ));
    assert!(fx.fake.writes().is_empty());
}

// ---------------------------------------------------------------------------------------
// Review 5912
// ---------------------------------------------------------------------------------------

/// 5912.1: a comment that joins a resolved conversation (here a later owner question at
/// the same file and line) opens it again; the gate sees it, and a resolve closes it anew.
#[tokio::test]
async fn a_later_comment_at_a_resolved_line_opens_the_thread_again() {
    let fx = Fx::new();
    let store = Memory::default();
    let s = settings();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 1);
    let forge = fx.forge(Some(&store));
    thread_resolve::resolve(
        &forge,
        &s,
        "alpha",
        &Asker::Seat(seat("r5")),
        &fx.request(t, HEAD),
        &none(),
    )
    .await
    .unwrap();
    assert!(forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
    // The owner asks at the line just resolved, on a later commit.
    fx.fake.set(|s| s.head = OTHER_HEAD.into());
    fx.fake
        .thread("owner-login", "Why this default?", "src/a.rs", 1);
    let threads = forge.review_threads("alpha", 7).await.unwrap();
    assert_eq!(threads.len(), 1, "one conversation at that line");
    assert!(
        !threads[0].resolved,
        "the late question keeps the gate closed"
    );
    assert_eq!(
        crate::gate::unresolved_threads(&threads, &s.review_bot).other,
        1
    );
    // Not an already-resolved retry: resolved again, covering the question.
    assert_eq!(
        forge
            .resolve_review_thread("alpha", 7, OTHER_HEAD, &tid(t), &none())
            .await
            .unwrap(),
        ThreadResolution::Resolved
    );
    assert!(forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
}

/// 5912.2: one owner per reply. An attempt whose claim was taken over (by a retry of the
/// same reply) before it posted posts nothing.
#[tokio::test]
async fn a_reply_taken_over_before_its_post_posts_nothing() {
    let fx = Fx::new();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let store = Hooked {
        inner: Memory::default(),
        gets: Mutex::new(0),
        // Reads: none yet (1), the record just opened (2), then the ownership check right
        // before the post (3).
        at: 3,
    };
    let forge = fx.forge_over(&store);
    let err = forge
        .reply_to_review_thread("alpha", 7, HEAD, &tid(t), "fixed", &none())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::FindingChanged("reply ownership")));
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 0);
}

/// 5912.2 and .4: another reply whose outcome is not known (claimed, and not on the
/// thread) blocks a different reply: nothing is written.
#[tokio::test]
async fn a_different_reply_waits_for_one_whose_outcome_is_unknown() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let k = key(t);
    let mut r = k.open();
    r.pending = Some(findings::Pending {
        owner: "a".repeat(32),
        head: HEAD.into(),
        reply: findings::reply_digest("an earlier reply"),
        at: fx.now(),
        login: None,
        text: None,
    });
    store
        .entries
        .lock()
        .unwrap()
        .insert(k.key(), (serde_json::to_string(&r).unwrap(), 1));
    let err = fx
        .forge(Some(&store))
        .reply_to_review_thread("alpha", 7, HEAD, &tid(t), "fixed", &none())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::FindingChanged("pending reply claim")));
    assert!(fx.fake.writes().is_empty());
}

/// 5912.4: a reply made at A whose answer was lost is settled by its own marker before a
/// different reply at B posts; the closure at B covers B's reply, and A's is not taken
/// for B's.
#[tokio::test]
async fn a_reply_lost_at_one_head_is_settled_before_a_reply_at_another() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    assert!(
        fx.forge(Some(&store))
            .reply_to_review_thread("alpha", 7, HEAD, &tid(t), "fixed at A", &none())
            .await
            .is_err()
    );
    fx.fake.set(|s| {
        s.review_answer = Answer::Ok;
        s.head = OTHER_HEAD.into();
    });
    let s = settings();
    let mut req = fx.request(t, OTHER_HEAD);
    req.reply = "fixed at B".into();
    assert_eq!(
        thread_resolve::resolve(
            &fx.forge(Some(&store)),
            &s,
            "alpha",
            &Asker::Owner,
            &req,
            &none()
        )
        .await
        .unwrap(),
        ThreadResolution::Resolved
    );
    let posts: Vec<Value> = fx
        .fake
        .writes()
        .into_iter()
        .filter(|(w, _)| *w == format!("POST {R}/pulls/7/reviews"))
        .filter_map(|(_, b)| b)
        .collect();
    assert_eq!(posts.len(), 2, "A's reply once, B's once");
    assert_eq!(posts[1]["commit_id"], OTHER_HEAD);
    assert!(
        posts[1]["comments"][0]["body"]
            .as_str()
            .unwrap()
            .contains("fixed at B")
    );
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert_eq!(record.pending, None);
    assert_eq!(record.resolved.unwrap().head, OTHER_HEAD);
}

/// 5912.3: a push while the thread is being resolved leaves it open. Before the closure it
/// writes nothing; after it the closure is undone and the typed error says it was written.
#[tokio::test]
async fn a_push_during_resolution_leaves_the_thread_open() {
    // Pull reads in a resolve: the head check (1), right before the closure (2), right
    // after it (3).
    for at in [2, 3] {
        let fx = Fx::new();
        let store = Memory::default();
        let t = fx
            .fake
            .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
        let before = fx.fake.state.lock().unwrap().pull_reads;
        fx.fake.set(move |s| {
            s.on_pull_read = Some((
                before + at,
                Box::new(|s: &mut State| s.head = OTHER_HEAD.into()),
            ))
        });
        let got = fx
            .forge(Some(&store))
            .resolve_review_thread("alpha", 7, HEAD, &tid(t), &none())
            .await;
        if at == 2 {
            assert_eq!(
                got.unwrap(),
                ThreadResolution::HeadMoved {
                    head: OTHER_HEAD.into()
                }
            );
        } else {
            assert!(
                matches!(
                    got,
                    Err(Error::ThreadWriteHeadMoved {
                        operation: "resolve_review_thread",
                        ref head,
                    }) if head == OTHER_HEAD
                ),
                "{got:?}"
            );
        }
        assert!(
            !fx.forge(Some(&store))
                .review_threads("alpha", 7)
                .await
                .unwrap()[0]
                .resolved,
            "push at read {at}"
        );
    }
}

/// 5912.3: a reply is made on the head asked for, never on the opening comment's commit.
#[tokio::test]
async fn a_reply_is_made_on_the_head_asked_for() {
    let fx = Fx::new();
    let store = Memory::default();
    fx.fake.set(|s| s.head = MAIN.into());
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    fx.fake.set(|s| s.head = HEAD.into());
    fx.forge(Some(&store))
        .reply_to_review_thread("alpha", 7, HEAD, &tid(t), "fixed", &none())
        .await
        .unwrap();
    let (_, Some(review)) = fx.writes_last() else {
        panic!()
    };
    assert_eq!(review["commit_id"], HEAD);
}

/// 5912.5: a reader whose role may not write records (a seat, a builder) reads a thread
/// with no record as open, and cannot resolve it.
#[tokio::test]
async fn a_reader_that_may_not_write_records_reads_threads_open() {
    let fx = Fx::new();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let store = ReadOnly(Memory::default());
    let forge = fx.forge_over(&store);
    let threads = forge.review_threads("alpha", 7).await.unwrap();
    assert!(!threads[0].resolved);
    let err = forge
        .resolve_review_thread("alpha", 7, HEAD, &tid(t), &none())
        .await
        .unwrap_err();
    assert!(findings::denied(&err), "{err}");
    assert!(store.0.entries.lock().unwrap().is_empty());
}

/// A store whose `at`-th read finds another attempt's claim (it took the reply over).
struct Hooked {
    inner: Memory,
    gets: Mutex<usize>,
    at: usize,
}

impl findings::FindingStore for Hooked {
    fn get<'a>(&'a self, key: &'a str) -> Boxed<'a, Result<Option<(String, u64)>>> {
        let n = {
            let mut g = self.gets.lock().unwrap();
            *g += 1;
            *g
        };
        if n == self.at {
            let mut e = self.inner.entries.lock().unwrap();
            if let Some((v, rev)) = e.get_mut(key) {
                let mut r: Value = serde_json::from_str(v).unwrap();
                assert!(
                    r["pending"].is_object(),
                    "the hook runs on a claimed record"
                );
                r["pending"]["owner"] = json!("b".repeat(32));
                *v = r.to_string();
                *rev += 1000;
            }
        }
        self.inner.get(key)
    }

    fn create<'a>(&'a self, key: &'a str, value: &'a str) -> Boxed<'a, Result<bool>> {
        self.inner.create(key, value)
    }

    fn update<'a>(
        &'a self,
        key: &'a str,
        value: &'a str,
        revision: u64,
    ) -> Boxed<'a, Result<Option<u64>>> {
        self.inner.update(key, value, revision)
    }
}

/// A store this role may read and not write, as the hub answers it.
struct ReadOnly(Memory);

fn refused_write() -> Error {
    Error::Bus(hgl_ai_bus::BusError::Denied {
        subject: "$KV.HGL_STATE.forge.findings.x".into(),
        who: "seat".into(),
    })
}

impl findings::FindingStore for ReadOnly {
    fn get<'a>(&'a self, key: &'a str) -> Boxed<'a, Result<Option<(String, u64)>>> {
        self.0.get(key)
    }

    fn create<'a>(&'a self, _key: &'a str, _value: &'a str) -> Boxed<'a, Result<bool>> {
        Box::pin(async { Err(refused_write()) })
    }

    fn update<'a>(
        &'a self,
        _key: &'a str,
        _value: &'a str,
        _revision: u64,
    ) -> Boxed<'a, Result<Option<u64>>> {
        Box::pin(async { Err(refused_write()) })
    }
}

impl Fx {
    /// A provider over the fake, keeping its records in `store`.
    fn forge_over<'a>(&self, store: &'a dyn findings::FindingStore) -> ForgejoForge<'a> {
        ForgejoForge::with_transport(
            self.fake.clone(),
            resolved_repo(),
            RoleCredential {
                role: Some("bridge".into()),
                token_file: Some(self.tok.clone()),
                landing_token_file: None,
            },
        )
        .unwrap()
        .with_clock(self.scripted_clock())
        .with_findings(store)
    }
}

// ---------------------------------------------------------------------------------------
// Review 5988
// ---------------------------------------------------------------------------------------

/// 5988.1: a later owner question at a resolved line is the owner's: the seat whose finding
/// was resolved there may not close it. Comments after a closure by more than one identity
/// name no opener, so only the owner or the controller may close them.
#[tokio::test]
async fn a_later_question_at_a_resolved_line_has_its_own_opener() {
    let s = settings();
    for mixed in [false, true] {
        let fx = Fx::new();
        let store = Memory::default();
        let t = fx
            .fake
            .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 1);
        let forge = fx.forge(Some(&store));
        thread_resolve::resolve(
            &forge,
            &s,
            "alpha",
            &Asker::Seat(seat("r5")),
            &fx.request(t, HEAD),
            &none(),
        )
        .await
        .unwrap();
        if mixed {
            fx.fake
                .thread("bridge-host", "[gpt] (r5, gpt) still fixed", "src/a.rs", 1);
        }
        fx.fake
            .thread("owner-login", "Why this default?", "src/a.rs", 1);
        let threads = forge.review_threads("alpha", 7).await.unwrap();
        assert!(!threads[0].resolved);
        let opener = threads[0].first_comment.as_ref().unwrap().author.clone();
        let want = if mixed {
            None
        } else {
            Some("owner-login".to_owned())
        };
        assert_eq!(opener, want, "mixed: {mixed}");
        let writes = fx.fake.writes().len();
        let err = thread_resolve::resolve(
            &forge,
            &s,
            "alpha",
            &Asker::Seat(seat("r5")),
            &fx.request(t, HEAD),
            &none(),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("only the thread's opener"),
            "{err}"
        );
        assert_eq!(fx.fake.writes().len(), writes, "mixed: {mixed}");
        let closer = if mixed {
            Asker::Seat(s.controller.clone())
        } else {
            Asker::Owner
        };
        assert_eq!(
            thread_resolve::resolve(&forge, &s, "alpha", &closer, &fx.request(t, HEAD), &none())
                .await
                .unwrap(),
            ThreadResolution::Resolved,
            "mixed: {mixed}"
        );
        fx.fake.set(|s| s.head = OTHER_HEAD.into());
        let threads = forge.review_threads("alpha", 7).await.unwrap();
        assert!(!threads[0].resolved);
        assert_eq!(threads[0].first_comment.as_ref().unwrap().author, want);
    }
}

#[tokio::test]
async fn thread_resolve_keeps_the_reopened_question_when_another_author_comments() {
    let s = settings();
    // Exercise a question at the starter and one after a prior closure.
    for follow_up in [false, true] {
        let fx = Fx::new();
        let store = Memory::default();
        let forge = fx.forge(None).with_existing_findings(&store);
        let t = if follow_up {
            fx.fake
                .thread("bridge-host", "[gpt] (r5, gpt) first", "src/a.rs", 1)
        } else {
            fx.fake
                .thread("owner-login", "Why this default?", "src/a.rs", 1)
        };
        let resolve = async |asker: Asker, head: &str| {
            thread_resolve::outcome(
                thread_resolve::resolve(&forge, &s, "alpha", &asker, &fx.request(t, head), &none())
                    .await,
            )
            .unwrap()
        };
        if follow_up {
            assert_eq!(
                resolve(Asker::Seat(seat("r5")), HEAD).await,
                ResolveOutcome::Resolved
            );
            fx.fake
                .thread("owner-login", "Why this default?", "src/a.rs", 1);
        }
        assert_eq!(resolve(Asker::Owner, HEAD).await, ResolveOutcome::Resolved);
        let posts = fx.fake.posts_to("pulls/7/reviews");
        fx.fake.set(|s| s.head = OTHER_HEAD.into());
        fx.fake.thread(
            "bridge-host",
            "[gpt] (r6, gpt) another issue",
            "src/a.rs",
            1,
        );

        let assert_open = async || {
            let threads = forge.review_threads("alpha", 7).await.unwrap();
            assert!(!threads[0].resolved);
            let first = threads[0].first_comment.as_ref().unwrap();
            assert_eq!(first.body, "Why this default?");
            assert_eq!(first.author, None, "two outstanding authors");
        };
        assert_open().await;
        let before = findings::read(&store, &key(t)).await.unwrap();
        assert_eq!(
            resolve(Asker::Seat(seat("r6")), OTHER_HEAD).await,
            ResolveOutcome::Forbidden
        );
        assert_eq!(fx.fake.posts_to("pulls/7/reviews"), posts);
        assert_eq!(findings::read(&store, &key(t)).await.unwrap(), before);
        assert_open().await;

        // A subsequent publication must persist that same boundary for a later push.
        assert_eq!(
            resolve(Asker::Owner, OTHER_HEAD).await,
            ResolveOutcome::Resolved
        );
        fx.fake.set(|s| s.head = HEAD.into());
        assert_open().await;
    }
}

/// 5988.2: a live claim is never taken over, by a retry of the same reply or another; once
/// it is older than its time to live with no reply on the thread, it was abandoned and a
/// request at any head proceeds (5988.4).
#[tokio::test]
async fn a_live_claim_is_never_taken_over_and_an_abandoned_one_is_recovered() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let k = key(t);
    let mut r = k.open();
    r.pending = Some(findings::Pending {
        owner: "a".repeat(32),
        head: HEAD.into(),
        reply: findings::reply_digest("fixed"),
        at: fx.now(),
        login: None,
        text: None,
    });
    store
        .entries
        .lock()
        .unwrap()
        .insert(k.key(), (serde_json::to_string(&r).unwrap(), 1));
    // The same reply, retried while the claim is live: nothing written.
    let err = fx
        .forge(Some(&store))
        .reply_to_review_thread("alpha", 7, HEAD, &tid(t), "fixed", &none())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::FindingChanged("pending reply claim")));
    assert!(fx.fake.writes().is_empty());
    // The claimer stopped before posting, and the pull request moved on.
    fx.advance(findings::CLAIM_TTL + 1);
    fx.fake.set(|s| s.head = OTHER_HEAD.into());
    let got = fx
        .forge(Some(&store))
        .reply_to_review_thread("alpha", 7, OTHER_HEAD, &tid(t), "fixed at B", &none())
        .await
        .unwrap();
    assert!(matches!(got, ThreadReply::Posted(_)), "{got:?}");
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
    let (record, _) = findings::read(&store, &k).await.unwrap().unwrap();
    assert_eq!(record.pending, None);
}

/// 5988.2: the owner does not post with a claim that aged past half its time to live (a
/// paused process): another attempt may soon treat it as abandoned.
#[tokio::test]
async fn a_claim_that_ages_before_its_post_posts_nothing() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    // Pull reads in a reply: the head check (1), then the head after the claim (2).
    let clock = fx.clock.clone();
    let before = fx.fake.state.lock().unwrap().pull_reads;
    fx.fake.set(move |s| {
        s.on_pull_read = Some((
            before + 2,
            Box::new(move |_: &mut State| {
                clock.fetch_add(
                    findings::CLAIM_TTL / 2 + 1,
                    std::sync::atomic::Ordering::SeqCst,
                );
            }),
        ))
    });
    let err = fx
        .forge(Some(&store))
        .reply_to_review_thread("alpha", 7, HEAD, &tid(t), "fixed", &none())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("claim aged"), "{err}");
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 0);
}

/// 5988.3: a closure whose confirming head read fails stays unconfirmed: the thread reads
/// open, and the next resolve confirms its own.
#[tokio::test]
async fn an_unconfirmed_closure_reads_open_and_is_made_again() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    // Pull reads in a resolve: the head check (1), before the closure (2), after it (3).
    let before = fx.fake.state.lock().unwrap().pull_reads;
    fx.fake.set(move |s| {
        s.on_pull_read = Some((before + 3, Box::new(|s: &mut State| s.pull_fails = true)))
    });
    let err = fx
        .forge(Some(&store))
        .resolve_review_thread("alpha", 7, HEAD, &tid(t), &none())
        .await
        .unwrap_err();
    assert!(!err.to_string().contains("secret"), "{err}");
    fx.fake.set(|s| s.pull_fails = false);
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert!(record.closing.is_some() && record.resolved.is_none());
    assert!(
        !fx.forge(Some(&store))
            .review_threads("alpha", 7)
            .await
            .unwrap()[0]
            .resolved
    );
    assert_eq!(
        fx.forge(Some(&store))
            .resolve_review_thread("alpha", 7, HEAD, &tid(t), &none())
            .await
            .unwrap(),
        ThreadResolution::Resolved
    );
    assert!(
        fx.forge(Some(&store))
            .review_threads("alpha", 7)
            .await
            .unwrap()[0]
            .resolved
    );
}

// ---------------------------------------------------------------------------------------
// Review 6078
// ---------------------------------------------------------------------------------------

type StoreHook = Box<dyn FnOnce(&Memory) + Send>;

/// A store that runs `hook` on its `at`-th read, before answering it: another actor's work
/// landing at that moment.
struct Interleave {
    inner: Memory,
    gets: Mutex<usize>,
    at: usize,
    hook: Mutex<Option<StoreHook>>,
}

impl Interleave {
    fn new(at: usize, hook: StoreHook) -> Self {
        Self {
            inner: Memory::default(),
            gets: Mutex::new(0),
            at,
            hook: Mutex::new(Some(hook)),
        }
    }
}

impl findings::FindingStore for Interleave {
    fn get<'a>(&'a self, key: &'a str) -> Boxed<'a, Result<Option<(String, u64)>>> {
        let n = {
            let mut g = self.gets.lock().unwrap();
            *g += 1;
            *g
        };
        if n == self.at
            && let Some(hook) = self.hook.lock().unwrap().take()
        {
            hook(&self.inner);
        }
        self.inner.get(key)
    }

    fn create<'a>(&'a self, key: &'a str, value: &'a str) -> Boxed<'a, Result<bool>> {
        self.inner.create(key, value)
    }

    fn update<'a>(
        &'a self,
        key: &'a str,
        value: &'a str,
        revision: u64,
    ) -> Boxed<'a, Result<Option<u64>>> {
        self.inner.update(key, value, revision)
    }
}

#[tokio::test]
async fn thread_resolve_rechecks_the_conversation_after_the_closure_write() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.fake.thread("owner-login", "fix", "src/a.rs", 3);
    // First PR read after the closure's conversation snapshot. The question
    // changes neither the head nor the hub revision.
    fx.fake.set(|s| {
        s.on_pull_read = Some((
            4,
            Box::new(|s| {
                Fake::comment(s, "owner-login", "another question", "src/a.rs", 3);
            }),
        ))
    });
    let forge = fx.forge(None).with_existing_findings(&store);
    let result = thread_resolve::resolve(
        &forge,
        &settings(),
        "alpha",
        &Asker::Owner,
        &fx.request(t, HEAD),
        &none(),
    )
    .await;
    assert_eq!(
        thread_resolve::outcome(result).unwrap(),
        ResolveOutcome::FindingChanged {
            during: "conversation verification".into(),
            reply_acknowledged: true,
        }
    );
    assert!(!forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
}

/// 6078.1 and the architect's disposition 1: a resolve takes back what its read saw
/// (`ReviewThread::seen`). A same-line question that arrives between the authorization and
/// the closure makes the read stale: the resolve is refused, and the question stays open.
#[tokio::test]
async fn a_question_between_authorization_and_closure_stays_open() {
    let fx = Fx::new();
    let store = Memory::default();
    let s = settings();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 1);
    // The owner asks at that line while the seat's resolve is replying (the reply's first
    // read of the pull request), after thread_resolve read and authorized the thread.
    let before = fx.fake.state.lock().unwrap().pull_reads;
    fx.fake.set(move |s| {
        s.on_pull_read = Some((
            before + 1,
            Box::new(|s: &mut State| {
                let review = 900;
                let c = json!({
                    "id": 901, "path": "src/a.rs", "position": 1, "original_position": 0,
                    "body": "Why this default?", "user": {"login": "owner-login"},
                    "created_at": "2026-12-03T09:30:00Z",
                    "original_commit_id": s.head, "commit_id": s.head,
                });
                let head = s.head.clone();
                s.reviews.push((review, head, vec![c]));
            }),
        ))
    });
    let forge = fx.forge(Some(&store));
    let asked = fx.request(t, HEAD);
    // The resolve takes back what was read and authorized; the thread now holds a later
    // question, so it is refused and nothing is closed.
    let err = thread_resolve::resolve(
        &forge,
        &s,
        "alpha",
        &Asker::Seat(seat("r5")),
        &asked,
        &none(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::FindingChanged("conversation check")));
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert!(record.resolved.is_none() && record.closing.is_none());
    let threads = forge.review_threads("alpha", 7).await.unwrap();
    assert!(!threads[0].resolved, "the owner's question is not covered");
}

/// 6078.2: an identical reply that posted and settled between this attempt's first read of
/// the thread and its claim is found on the thread read again after the claim: no second
/// post.
#[tokio::test]
async fn a_reply_settled_before_the_claim_is_found_after_it() {
    let fx = Fx::new();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let fake = fx.fake.clone();
    // Reads: the review read finds no record (1) and reads the one it opened (2); this
    // attempt reads it after its own read of the thread (3), when the other attempt's reply
    // is on the thread and settled.
    let store = Interleave::new(
        3,
        Box::new(move |inner: &Memory| {
            let mut e = inner.entries.lock().unwrap();
            let (value, rev) = e.values_mut().next().unwrap();
            let mut record: findings::FindingRecord = serde_json::from_str(value).unwrap();
            let marker = findings::reply_marker(&record, HEAD, &findings::reply_digest("fixed"));
            let id = 950;
            let mut s = fake.state.lock().unwrap();
            let c = json!({
                "id": id, "path": "src/a.rs", "position": 3, "original_position": 0,
                "body": format!("fixed\n\n{marker}"), "user": {"login": "bridge-host"},
                "created_at": "2026-12-03T11:30:00Z",
                "original_commit_id": HEAD, "commit_id": HEAD,
            });
            s.reviews.push((949, HEAD.into(), vec![c]));
            record.add_reply(id);
            *value = serde_json::to_string(&record).unwrap();
            *rev += 1;
        }),
    );
    let forge = fx.forge_over(&store);
    forge.review_threads("alpha", 7).await.unwrap();
    // The thread as first read by this attempt does not hold the other reply yet: the hook
    // runs on the record read after it.
    let got = forge
        .reply_to_review_thread("alpha", 7, HEAD, &tid(t), "fixed", &none())
        .await
        .unwrap();
    assert!(matches!(got, ThreadReply::Posted(_)), "{got:?}");
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 0, "no second post");
}

/// 6078.3: the claim's age is checked after the last wait before the post. A wait that
/// outlasts half the claim's time to live (here the ownership read, as a slow fence would)
/// stops the post.
#[tokio::test]
async fn a_claim_that_expires_during_the_last_wait_posts_nothing() {
    let fx = Fx::new();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let clock = fx.clock.clone();
    // Reads: none yet (1), the record just opened (2), the ownership read right before the
    // post (3).
    let store = Interleave::new(
        3,
        Box::new(move |_: &Memory| {
            clock.fetch_add(
                findings::CLAIM_TTL / 2 + 1,
                std::sync::atomic::Ordering::SeqCst,
            );
        }),
    );
    let err = fx
        .forge_over(&store)
        .reply_to_review_thread("alpha", 7, HEAD, &tid(t), "fixed", &none())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("claim aged"), "{err}");
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 0);
}

// ---------------------------------------------------------------------------------------
// Review 6099
// ---------------------------------------------------------------------------------------

/// 6099.1 (live hub): the fence is checked after the reads that follow the claim. A hold
/// raised while the thread is read again after the claim stops the post, and the claim is
/// released. Scope: live NATS JetStream for the hold.
#[cfg(feature = "integration-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fence_revoked_during_the_post_claim_read_posts_nothing() {
    let Some(h) = crate::live_tests::hub() else {
        return;
    };
    let bus = Arc::new(crate::live_tests::bus(&h).await);
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    // Reads of the reviews in a reply: the thread before the claim (1), after it (2).
    let before = fx.fake.state.lock().unwrap().reviews_reads;
    let hub = bus.clone();
    fx.fake.set(move |s| {
        s.on_reviews_read = Some((
            before + 2,
            Box::new(move || {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        hub.state_put("hold", "20990101T000000Z held")
                            .await
                            .unwrap();
                    })
                })
            }),
        ))
    });
    let fence = Fence::new(crate::guard::Guard::new(Some(bus.as_ref()), None));
    let err = fx
        .forge(Some(&store))
        .reply_to_review_thread("alpha", 7, HEAD, &tid(t), "fixed", &fence)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Held { .. }), "{err}");
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 0);
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert_eq!(record.pending, None, "the claim is released");
}

/// 6099.2: a restart with changed reply text. The first reply was posted and its answer
/// lost; the retry says it differently. The earlier reply is remembered as the provider's
/// own in the write that claims the new one, so once resolved the thread stays resolved:
/// the provider's own reply is not a later question.
#[tokio::test]
async fn a_restart_with_changed_reply_text_keeps_the_earlier_reply_its_own() {
    let fx = Fx::new();
    let store = Memory::default();
    let s = settings();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let asker = Asker::Seat(seat("r5"));
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    let mut first = fx.request(t, HEAD);
    first.reply = "Fixed at first.".into();
    assert!(
        thread_resolve::resolve(
            &fx.forge(Some(&store)),
            &s,
            "alpha",
            &asker,
            &first,
            &none()
        )
        .await
        .is_err()
    );
    fx.fake.set(|s| s.review_answer = Answer::Ok);
    let mut again = fx.request(t, HEAD);
    again.reply = "Fixed, said differently.".into();
    assert_eq!(
        thread_resolve::resolve(
            &fx.forge(Some(&store)),
            &s,
            "alpha",
            &asker,
            &again,
            &none()
        )
        .await
        .unwrap(),
        ThreadResolution::Resolved
    );
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 2);
    let threads = fx
        .forge(Some(&store))
        .review_threads("alpha", 7)
        .await
        .unwrap();
    assert!(
        threads[0].resolved,
        "the provider's own earlier reply opens nothing"
    );
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert_eq!(record.replies.len(), 2, "{:?}", record.replies);
}

// ---------------------------------------------------------------------------------------
// The architect's disposition 1: a stable ID, and what was read carried apart
// ---------------------------------------------------------------------------------------

/// The thread's ID is its starter comment's, across reads: a reply of the provider's own
/// changes neither the ID nor what a read sees; a later question changes what is seen, not
/// the ID.
#[tokio::test]
async fn a_thread_id_is_stable_across_replies_and_later_comments() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let forge = fx.forge(Some(&store));
    let first = forge.review_threads("alpha", 7).await.unwrap()[0].clone();
    assert_eq!(first.id, tid(t));
    forge
        .reply_to_review_thread("alpha", 7, HEAD, &first.id, "fixed", &none())
        .await
        .unwrap();
    let after_reply = forge.review_threads("alpha", 7).await.unwrap()[0].clone();
    assert_eq!(after_reply.id, first.id, "a reply keeps the identity");
    assert_eq!(
        after_reply.seen, first.seen,
        "the provider's reply is not a new read"
    );
    fx.fake
        .thread("owner-login", "Why this default?", "src/a.rs", 3);
    let after_question = forge.review_threads("alpha", 7).await.unwrap()[0].clone();
    assert_eq!(
        after_question.id, first.id,
        "a later question keeps the identity"
    );
    assert_ne!(after_question.seen, first.seen, "but it is a later read");
}

/// A resolve with a stale read is refused: nothing written, the thread open. With the
/// current read it resolves; a seen value this provider never gives is refused as input.
#[tokio::test]
async fn a_resolve_with_a_stale_read_is_refused() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let forge = fx.forge(Some(&store));
    let stale = forge.review_threads("alpha", 7).await.unwrap()[0].clone();
    assert_eq!(stale.id, tid(t));
    fx.fake.thread("owner-login", "And this?", "src/a.rs", 3);
    let err = forge
        .resolve_review_thread_as_read("alpha", 7, HEAD, &stale.id, stale.seen.as_deref(), &none())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::FindingChanged("conversation check")));
    assert!(fx.fake.writes().is_empty());
    assert!(!forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
    let current = forge.review_threads("alpha", 7).await.unwrap()[0].clone();
    assert_eq!(
        forge
            .resolve_review_thread_as_read(
                "alpha",
                7,
                HEAD,
                &current.id,
                current.seen.as_deref(),
                &none()
            )
            .await
            .unwrap(),
        ThreadResolution::Resolved
    );
    assert!(forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
    assert!(
        forge
            .resolve_review_thread_as_read(
                "alpha",
                7,
                HEAD,
                &current.id,
                Some("not-a-read"),
                &none()
            )
            .await
            .is_err()
    );
}

/// r6 P2 on 0538405a: two callers read version A. The first resolves it; a retry of A before
/// any new question is idempotent (AlreadyResolved, nothing written). Once question B has
/// arrived, a retry of A is stale: refused before any AlreadyResolved, and the record keeps
/// its revision; B stays open.
#[tokio::test]
async fn a_retry_of_a_resolved_read_after_a_new_question_is_refused() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let forge = fx.forge(Some(&store));
    let a = forge.review_threads("alpha", 7).await.unwrap()[0].clone();
    let fence = none();
    let resolve_a =
        || forge.resolve_review_thread_as_read("alpha", 7, HEAD, &a.id, a.seen.as_deref(), &fence);
    assert_eq!(resolve_a().await.unwrap(), ThreadResolution::Resolved);
    // The second caller's retry of A, before any new question: idempotent.
    let (_, rev) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert_eq!(
        resolve_a().await.unwrap(),
        ThreadResolution::AlreadyResolved
    );
    assert_eq!(
        findings::read(&store, &key(t)).await.unwrap().unwrap().1,
        rev
    );
    // Question B arrives; a retry of A is now stale.
    fx.fake.thread("owner-login", "And B?", "src/a.rs", 3);
    let err = resolve_a().await.unwrap_err();
    assert!(matches!(err, Error::FindingChanged("conversation check")));
    assert_eq!(
        findings::read(&store, &key(t)).await.unwrap().unwrap().1,
        rev,
        "the record keeps its revision"
    );
    assert!(
        !forge.review_threads("alpha", 7).await.unwrap()[0].resolved,
        "B stays open"
    );
    assert!(fx.fake.writes().is_empty());
}

// ---------------------------------------------------------------------------------------
// hgl-ai#1017: a reply Forgejo keeps at another line than its starter's
// ---------------------------------------------------------------------------------------

/// The starter's line and the line Forgejo kept the disposition at on #2294.
const STARTER_LINE: u64 = 1307;
const MOVED_LINE: u64 = 1139;
const CAP: &str = "crates/gh/src/routing/cap.rs";

impl Fx {
    /// A fleet finding at [`STARTER_LINE`] whose replies Forgejo keeps at [`MOVED_LINE`].
    fn moving_thread(&self) -> u64 {
        self.fake.set(|s| s.reply_line = Some(MOVED_LINE));
        self.fake.thread(
            "bridge-host",
            "[codex] (w5, gpt) P1: fix",
            CAP,
            STARTER_LINE,
        )
    }

    /// The new-side line of every code comment, by ID.
    fn lines(&self) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        self.fake.set(|s| {
            for (_, _, comments) in &s.reviews {
                for c in comments {
                    out.push((c["id"].as_u64().unwrap(), c["position"].as_u64().unwrap()));
                }
            }
        });
        out
    }

    async fn resolve_as_controller(&self, store: &Memory, request: &Request) -> ResolveOutcome {
        let forge = self.forge(None).with_existing_findings(store);
        let s = settings();
        let controller = Asker::Seat(s.controller.clone());
        thread_resolve::outcome(
            thread_resolve::resolve(&forge, &s, "alpha", &controller, request, &none()).await,
        )
        .unwrap()
    }
}

/// The controller's disposition, kept at line 1139 for a starter at 1307, is the starter's:
/// one thread, resolved, with the reply settled as the provider's own. An unrelated thread
/// already at line 1139 keeps its own comments and stays open.
#[tokio::test]
async fn a_reply_kept_at_another_line_joins_its_starters_thread() {
    let fx = Fx::new();
    let store = Memory::default();
    let other = fx
        .fake
        .thread("owner-login", "Unrelated question", CAP, MOVED_LINE);
    let t = fx.moving_thread();
    assert_eq!(
        fx.resolve_as_controller(&store, &fx.request(t, HEAD)).await,
        ResolveOutcome::Resolved
    );
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    let reply = record.replies[0];
    assert!(
        fx.lines().contains(&(reply, MOVED_LINE)),
        "{:?}",
        fx.lines()
    );
    assert!(record.pending.is_none());
    assert_eq!(record.publication.unwrap().disposition.unwrap().id, reply);
    let threads = fx
        .forge(None)
        .with_existing_findings(&store)
        .review_threads("alpha", 7)
        .await
        .unwrap();
    let state: Vec<_> = threads.iter().map(|t| (t.id.clone(), t.resolved)).collect();
    assert_eq!(state, vec![(tid(other), false), (tid(t), true)]);
}

/// #2294's state: the reply was posted at line 1139 and its answer lost, so the claim was
/// never settled. A retry of the same request finds the reply by its claim's marker across
/// the moved line, posts nothing and resolves; a further retry writes nothing.
#[tokio::test]
async fn a_retry_finds_the_moved_reply_and_never_posts_again() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.moving_thread();
    let request = fx.request(t, HEAD);
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    assert_eq!(
        fx.resolve_as_controller(&store, &request).await,
        ResolveOutcome::Indeterminate {
            reply_acknowledged: false
        }
    );
    let (claimed, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert!(claimed.pending.is_some() && claimed.replies.is_empty());
    let forge = fx.forge(None).with_existing_findings(&store);
    let threads = forge.review_threads("alpha", 7).await.unwrap();
    assert_eq!(threads.len(), 1, "the moved reply is the starter's");
    assert_eq!(
        (threads[0].id.clone(), threads[0].resolved),
        (tid(t), false)
    );
    fx.fake.set(|s| s.review_answer = Answer::Ok);
    assert_eq!(
        fx.resolve_as_controller(&store, &request).await,
        ResolveOutcome::Resolved
    );
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert!(record.pending.is_none());
    assert_eq!(record.replies.len(), 1);
    assert_eq!(
        record.resolved.as_ref().map(|r| r.head.as_str()),
        Some(HEAD)
    );
    let writes = fx.fake.writes().len();
    assert_eq!(
        fx.resolve_as_controller(&store, &request).await,
        ResolveOutcome::AlreadyResolved
    );
    assert_eq!(fx.fake.writes().len(), writes);
    assert!(forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
}

/// A question after the moved disposition reopens the starter's thread with the question's
/// author as its opener: at the reply's line (Forgejo's own reply to that conversation) or
/// at the starter's.
#[tokio::test]
async fn a_question_after_the_moved_disposition_reopens_the_thread() {
    for line in [MOVED_LINE, STARTER_LINE] {
        let fx = Fx::new();
        let store = Memory::default();
        let t = fx.moving_thread();
        assert_eq!(
            fx.resolve_as_controller(&store, &fx.request(t, HEAD)).await,
            ResolveOutcome::Resolved
        );
        let forge = fx.forge(None).with_existing_findings(&store);
        let resolved = forge.review_threads("alpha", 7).await.unwrap();
        fx.fake
            .thread("owner-login", "This still panics.", CAP, line);
        let threads = forge.review_threads("alpha", 7).await.unwrap();
        assert_eq!(threads.len(), 1, "line {line}");
        let thread = &threads[0];
        assert_eq!(thread.id, tid(t));
        assert!(!thread.resolved, "line {line}");
        assert_ne!(thread.seen, resolved[0].seen, "a later read");
        let first = thread.first_comment.as_ref().unwrap();
        assert_eq!(first.author.as_deref(), Some("owner-login"));
        assert_eq!(first.body, "This still panics.");
        // The read before the question cannot close it.
        let err = forge
            .resolve_review_thread_as_read(
                "alpha",
                7,
                HEAD,
                &resolved[0].id,
                resolved[0].seen.as_deref(),
                &none(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::FindingChanged("conversation check")));
    }
}

/// A retry at a stale head writes nothing, even with the moved reply's claim on the record;
/// a head that moves after the post is reported as after the write. One resolve at the head
/// the forge has then posts that head's disposition once and resolves the starter.
#[tokio::test]
async fn a_moved_reply_keeps_exact_head_validation() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.moving_thread();
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    let stale = fx.request(t, HEAD);
    fx.resolve_as_controller(&store, &stale).await;
    fx.fake.set(|s| {
        s.review_answer = Answer::Ok;
        s.head = OTHER_HEAD.into();
    });
    let before = findings::read(&store, &key(t)).await.unwrap();
    let writes = fx.fake.writes().len();
    assert_eq!(
        fx.resolve_as_controller(&store, &stale).await,
        ResolveOutcome::StaleHead {
            head: OTHER_HEAD.into()
        }
    );
    assert_eq!(fx.fake.writes().len(), writes);
    assert_eq!(findings::read(&store, &key(t)).await.unwrap(), before);

    // Reply: head before (1), after the claim (2), after the post (3).
    let reads = fx.fake.state.lock().unwrap().pull_reads;
    fx.fake.set(|s| {
        s.on_pull_read = Some((reads + 3, Box::new(|s: &mut State| s.head = HEAD.into())))
    });
    assert_eq!(
        fx.resolve_as_controller(&store, &fx.request(t, OTHER_HEAD))
            .await,
        ResolveOutcome::HeadMovedAfterWrite {
            operation: "reply_to_review_thread".into(),
            head: HEAD.into(),
        }
    );
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 2);
    let forge = fx.forge(None).with_existing_findings(&store);
    assert!(!forge.review_threads("alpha", 7).await.unwrap()[0].resolved);

    fx.fake.set(|s| s.head = OTHER_HEAD.into());
    assert_eq!(
        fx.resolve_as_controller(&store, &fx.request(t, OTHER_HEAD))
            .await,
        ResolveOutcome::Resolved
    );
    assert_eq!(
        fx.fake.posts_to("pulls/7/reviews"),
        2,
        "the reply at this head is found"
    );
    let threads = forge.review_threads("alpha", 7).await.unwrap();
    assert_eq!(threads.len(), 1);
    assert!(threads[0].resolved);
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert_eq!(
        record.replies.len(),
        2,
        "both replies are the provider's own"
    );
}

/// The owner/controller/opener rule is unchanged for a thread whose reply moved: with the
/// moved reply joined to the starter, another seat is refused with nothing written, and the
/// opener's retry finds the reply.
#[tokio::test]
async fn a_moved_thread_is_resolved_only_by_its_opener_the_owner_or_the_controller() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.moving_thread();
    let forge = fx.forge(None).with_existing_findings(&store);
    let s = settings();
    let opener = Asker::Seat(seat("w5"));
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    assert!(
        thread_resolve::resolve(&forge, &s, "alpha", &opener, &fx.request(t, HEAD), &none())
            .await
            .is_err()
    );
    fx.fake.set(|s| s.review_answer = Answer::Ok);
    let threads = forge.review_threads("alpha", 7).await.unwrap();
    assert_eq!(threads.len(), 1, "the moved reply is regrouped");
    let before = findings::read(&store, &key(t)).await.unwrap();
    let writes = fx.fake.writes().len();
    let err = thread_resolve::resolve(
        &forge,
        &s,
        "alpha",
        &Asker::Seat(seat("w9")),
        &fx.request(t, HEAD),
        &none(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::ThreadForbidden));
    assert_eq!(fx.fake.writes().len(), writes);
    assert_eq!(findings::read(&store, &key(t)).await.unwrap(), before);
    assert_eq!(
        thread_resolve::resolve(&forge, &s, "alpha", &opener, &fx.request(t, HEAD), &none())
            .await
            .unwrap(),
        ThreadResolution::Resolved
    );
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
}

/// Only this provider's login carries a claim's marker into the thread: another login quoting
/// the moved reply at another line keeps a thread of its own, open.
#[tokio::test]
async fn a_quoted_marker_by_another_login_joins_no_thread() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.moving_thread();
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    fx.resolve_as_controller(&store, &fx.request(t, HEAD)).await;
    let mut quoted = String::new();
    fx.fake.set(|s| {
        let reply = s.reviews.last().unwrap().2[0].clone();
        quoted = reply["body"].as_str().unwrap().to_owned();
    });
    assert!(quoted.contains("<!-- hgl-ai reply "));
    let quote = fx.fake.thread("owner-login", &quoted, CAP, 1200);
    let threads = fx
        .forge(None)
        .with_existing_findings(&store)
        .review_threads("alpha", 7)
        .await
        .unwrap();
    let mut state: Vec<_> = threads.iter().map(|t| (t.id.clone(), t.resolved)).collect();
    state.sort();
    assert_eq!(state, vec![(tid(t), false), (tid(quote), false)]);
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
}

impl Fx {
    /// The ID and body of the newest review's first code comment.
    fn last_reply(&self) -> (u64, String) {
        let mut out = (0, String::new());
        self.fake.set(|s| {
            let c = &s.reviews.last().unwrap().2[0];
            out = (
                c["id"].as_u64().unwrap(),
                c["body"].as_str().unwrap().to_owned(),
            );
        });
        out
    }
}

/// Review r23 P1: a foreign comment quoting the pending claim's marker is never the claim's
/// reply. Following the moved reply at its line it is a question (it changes the read, and
/// the retry answers it); alone, it joins no thread and settles no claim.
#[tokio::test]
async fn a_foreign_quote_of_the_claims_marker_is_never_its_reply() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.moving_thread();
    let request = fx.request(t, HEAD);
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    fx.resolve_as_controller(&store, &request).await;
    fx.fake.set(|s| s.review_answer = Answer::Ok);
    let (reply, body) = fx.last_reply();
    let forge = fx.forge(None).with_existing_findings(&store);
    let before = forge.review_threads("alpha", 7).await.unwrap();
    let quote = fx.fake.thread("owner-login", &body, CAP, MOVED_LINE);
    let threads = forge.review_threads("alpha", 7).await.unwrap();
    assert_eq!(threads.len(), 1, "the quote follows the moved reply");
    assert_ne!(threads[0].seen, before[0].seen, "the quote is a question");
    assert_eq!(
        fx.resolve_as_controller(&store, &request).await,
        ResolveOutcome::Resolved
    );
    assert_eq!(
        fx.fake.posts_to("pulls/7/reviews"),
        2,
        "the question is answered"
    );
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert!(record.replies.contains(&reply) && !record.replies.contains(&quote));

    // Alone: the claim's own reply is gone and only the quote carries its marker.
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.moving_thread();
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    fx.resolve_as_controller(&store, &request).await;
    fx.fake.set(|s| s.review_answer = Answer::Ok);
    let (reply, body) = fx.last_reply();
    fx.fake.set(|s| {
        s.reviews
            .retain(|(_, _, c)| c[0]["id"].as_u64() != Some(reply))
    });
    let quote = fx.fake.thread("owner-login", &body, CAP, MOVED_LINE);
    let claimed = findings::read(&store, &key(t)).await.unwrap();
    let forge = fx.forge(None).with_existing_findings(&store);
    let mut state: Vec<_> = forge
        .review_threads("alpha", 7)
        .await
        .unwrap()
        .iter()
        .map(|t| (t.id.clone(), t.resolved))
        .collect();
    state.sort();
    assert_eq!(state, vec![(tid(t), false), (tid(quote), false)]);
    assert_eq!(
        fx.resolve_as_controller(&store, &request).await,
        ResolveOutcome::FindingChanged {
            during: "pending reply claim".into(),
            reply_acknowledged: false,
        }
    );
    assert_eq!(findings::read(&store, &key(t)).await.unwrap(), claimed);
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
}

/// Review r23 P2: two threads whose replies Forgejo keeps at one line. Each reply goes to
/// the thread whose record owns it, not to the thread of the first reply at that line.
#[tokio::test]
async fn co_located_moved_replies_go_to_the_threads_that_own_them() {
    let fx = Fx::new();
    let store = Memory::default();
    fx.fake.set(|s| s.reply_line = Some(MOVED_LINE));
    let a = fx
        .fake
        .thread("bridge-host", "[codex] (w5, gpt) P1: first", CAP, 10);
    let b = fx
        .fake
        .thread("bridge-host", "[codex] (w6, gpt) P1: second", CAP, 20);
    for t in [a, b] {
        assert_eq!(
            fx.resolve_as_controller(&store, &fx.request(t, HEAD)).await,
            ResolveOutcome::Resolved
        );
    }
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 2);
    let state: Vec<_> = fx
        .forge(None)
        .with_existing_findings(&store)
        .review_threads("alpha", 7)
        .await
        .unwrap()
        .iter()
        .map(|t| (t.id.clone(), t.resolved))
        .collect();
    assert_eq!(state, vec![(tid(a), true), (tid(b), true)]);
    for t in [a, b] {
        let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
        assert_eq!(record.replies.len(), 1);
        assert!(fx.lines().contains(&(record.replies[0], MOVED_LINE)));
    }
    let (ra, _) = findings::read(&store, &key(a)).await.unwrap().unwrap();
    let (rb, _) = findings::read(&store, &key(b)).await.unwrap().unwrap();
    assert_ne!(ra.replies, rb.replies);
}

/// Review r23 P2: with a claim expired and the writer's login unreadable, the claim's reply
/// cannot be found, so nothing is posted over it. Once the login reads, the retry finds the
/// reply and posts nothing.
#[tokio::test]
async fn an_unreadable_login_after_claim_expiry_posts_nothing() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.moving_thread();
    let request = fx.request(t, HEAD);
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    fx.resolve_as_controller(&store, &request).await;
    fx.fake.set(|s| {
        s.review_answer = Answer::Ok;
        s.user_fails = true;
    });
    fx.advance(findings::CLAIM_TTL + 1);
    let claimed = findings::read(&store, &key(t)).await.unwrap();
    let forge = fx.forge(None).with_existing_findings(&store);
    let s = settings();
    let controller = Asker::Seat(s.controller.clone());
    let err = thread_resolve::resolve(&forge, &s, "alpha", &controller, &request, &none())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("login is unreadable"), "{err}");
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
    assert_eq!(findings::read(&store, &key(t)).await.unwrap(), claimed);
    assert!(
        forge
            .review_threads("alpha", 7)
            .await
            .unwrap()
            .iter()
            .all(|t| !t.resolved)
    );
    fx.fake.set(|s| s.user_fails = false);
    assert_eq!(
        fx.resolve_as_controller(&store, &request).await,
        ResolveOutcome::Resolved
    );
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
}

/// Review r23 round 2 (PC-10): a reply settled before the thread closed is the record's own,
/// so a retry during an account (`/user`) outage finds it by its recorded ID and posts no
/// second reply, at the starter's line or a moved one. A new reply is refused unposted.
#[tokio::test]
async fn a_settled_reply_is_found_during_a_login_outage_and_never_posted_again() {
    for moved in [None, Some(MOVED_LINE)] {
        let fx = Fx::new();
        let store = Memory::default();
        fx.fake.set(|s| s.reply_line = moved);
        let t = fx.fake.thread(
            "bridge-host",
            "[codex] (w5, gpt) P1: fix",
            CAP,
            STARTER_LINE,
        );
        let request = fx.request(t, HEAD);
        // Stop after settlement, before the closure reads its hub revision.
        fx.fake.set(|s| s.suspend_reviews_read = Some(5));
        let mut first = Box::pin(fx.resolve_outcome(&store, &request));
        assert!(futures::poll!(&mut first).is_pending());
        drop(first);
        let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
        assert_eq!(record.replies.len(), 1, "{moved:?}");
        assert!(record.pending.is_none() && record.resolved.is_none());
        fx.fake.set(|s| s.user_fails = true);
        assert_eq!(
            fx.resolve_outcome(&store, &request).await,
            ResolveOutcome::Resolved,
            "{moved:?}"
        );
        assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1, "{moved:?}");
        let forge = fx.forge(None).with_existing_findings(&store);
        let threads = forge.review_threads("alpha", 7).await.unwrap();
        assert_eq!(threads.len(), 1, "{moved:?}");
        assert!(threads[0].resolved, "{moved:?}");
        // Another reply during the outage: nothing posted.
        fx.fake
            .thread("owner-login", "One more thing.", CAP, STARTER_LINE);
        let mut other = request.clone();
        other.reply = "Answered.".into();
        let err =
            thread_resolve::resolve(&forge, &settings(), "alpha", &Asker::Owner, &other, &none())
                .await
                .unwrap_err();
        assert!(err.to_string().contains("login is unreadable"), "{err}");
        assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1, "{moved:?}");
    }
}

/// Review r23 round 3 (PC-10): reply A settled, a different reply B posted with its answer
/// lost and its claim expired, kept by Forgejo at another line (so without the login it joins
/// no thread and the retry of A reads as before). A retry of A while the login is unreadable
/// keeps B's claim: B cannot be found, so it is neither dropped nor posted over. Once the login reads, the
/// retry records B as the provider's own and resolves with no further POST.
#[tokio::test]
async fn a_login_outage_keeps_another_replys_expired_claim() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.fake.thread(
        "bridge-host",
        "[codex] (w5, gpt) P1: fix",
        CAP,
        STARTER_LINE,
    );
    let a = fx.request(t, HEAD);
    // Stop after A settles, before the closure reads its hub revision.
    fx.fake.set(|s| s.suspend_reviews_read = Some(5));
    let mut first = Box::pin(fx.resolve_outcome(&store, &a));
    assert!(futures::poll!(&mut first).is_pending());
    drop(first);
    let mut b = a.clone();
    b.reply = "Another reply.".into();
    fx.fake.set(|s| {
        s.review_answer = Answer::Lost;
        s.reply_line = Some(MOVED_LINE);
    });
    assert_eq!(
        fx.resolve_outcome(&store, &b).await,
        ResolveOutcome::Indeterminate {
            reply_acknowledged: false
        }
    );
    fx.fake.set(|s| {
        s.review_answer = Answer::Ok;
        s.user_fails = true;
    });
    fx.advance(findings::CLAIM_TTL + 1);
    let claimed = findings::read(&store, &key(t)).await.unwrap();
    assert!(claimed.as_ref().unwrap().0.pending.is_some());
    let forge = fx.forge(None).with_existing_findings(&store);
    let err = thread_resolve::resolve(&forge, &settings(), "alpha", &Asker::Owner, &a, &none())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("login is unreadable"), "{err}");
    assert_eq!(findings::read(&store, &key(t)).await.unwrap(), claimed);
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 2);
    fx.fake.set(|s| s.user_fails = false);
    assert_eq!(
        fx.resolve_outcome(&store, &a).await,
        ResolveOutcome::Resolved
    );
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 2);
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert!(record.pending.is_none());
    assert_eq!(
        record.replies.len(),
        2,
        "B is remembered as the provider's own"
    );
}

// ---------------------------------------------------------------------------------------
// hgl-ai#1017, final review (r5): a claim's reply is verified, never taken on its marker
// ---------------------------------------------------------------------------------------

impl Fx {
    /// The comment `id`, changed in place.
    fn edit_comment(&self, id: u64, f: impl FnOnce(&mut Value)) {
        self.fake.set(|s| {
            let c = s
                .reviews
                .iter_mut()
                .flat_map(|(_, _, c)| c.iter_mut())
                .find(|c| c["id"].as_u64() == Some(id))
                .unwrap();
            f(c);
        });
    }

    async fn state(&self, store: &Memory) -> Vec<(String, bool)> {
        let forge = self.forge(None).with_existing_findings(store);
        let threads = forge.review_threads("alpha", 7).await.unwrap();
        let mut out: Vec<_> = threads.iter().map(|t| (t.id.clone(), t.resolved)).collect();
        out.sort();
        out
    }
}

/// r5 P1: another seat posting as the shared writer login quotes the claim's marker as the
/// footer of an independent finding at another line, and the original reply is gone. The
/// quote is not the claim's reply (its text is not the one the claim binds): it joins no
/// thread, is never recorded, and stays open; the claim holds until its time to live.
#[tokio::test]
async fn a_shared_login_quote_of_the_claims_marker_is_never_its_reply() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.moving_thread();
    let request = fx.request(t, HEAD);
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    fx.resolve_as_controller(&store, &request).await;
    fx.fake.set(|s| s.review_answer = Answer::Ok);
    let (reply, body) = fx.last_reply();
    let marker = body.rsplit_once("\n\n").unwrap().1.to_owned();
    fx.fake.set(|s| {
        s.reviews
            .retain(|(_, _, c)| c[0]["id"].as_u64() != Some(reply))
    });
    let quote = fx.fake.thread(
        "bridge-host",
        &format!("[codex] (w9, gpt) P1: an independent finding\n\n{marker}"),
        CAP,
        1200,
    );
    let claimed = findings::read(&store, &key(t)).await.unwrap();
    assert_eq!(
        fx.state(&store).await,
        vec![(tid(t), false), (tid(quote), false)]
    );
    assert_eq!(
        fx.resolve_as_controller(&store, &request).await,
        ResolveOutcome::FindingChanged {
            during: "pending reply claim".into(),
            reply_acknowledged: false,
        }
    );
    assert_eq!(findings::read(&store, &key(t)).await.unwrap(), claimed);
    fx.advance(findings::CLAIM_TTL + 1);
    assert_eq!(
        fx.resolve_as_controller(&store, &request).await,
        ResolveOutcome::Resolved
    );
    assert_eq!(
        fx.fake.posts_to("pulls/7/reviews"),
        2,
        "the lost reply is gone"
    );
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert!(!record.replies.contains(&quote));
    assert_eq!(
        fx.state(&store).await,
        vec![(tid(t), true), (tid(quote), false)]
    );
}

/// r5 P1: Forgejo keeps the reply under a review on another commit while the pull request
/// stays at the head asked for. The exact text is not settled, nothing closes, and no
/// second reply is posted (its authorship at the head is indeterminate). r5 round 2 P1: the
/// same holds for an earlier provider's state, the reply's ID settled in the record with
/// no claim left: a retry at the head neither closes on it nor posts again.
#[tokio::test]
async fn a_reply_under_a_review_on_another_commit_never_settles_or_closes() {
    for settled in [false, true] {
        let fx = Fx::new();
        let store = Memory::default();
        let t = fx.fake.thread(
            "bridge-host",
            "[codex] (w5, gpt) P1: fix",
            CAP,
            STARTER_LINE,
        );
        let request = fx.request(t, HEAD);
        fx.fake
            .set(|s| s.review_elsewhere = Some(OTHER_HEAD.into()));
        assert_eq!(
            fx.resolve_as_controller(&store, &request).await,
            ResolveOutcome::Indeterminate {
                reply_acknowledged: true
            }
        );
        fx.fake.set(|s| s.review_elsewhere = None);
        assert_eq!(fx.fake.state.lock().unwrap().head, HEAD);
        let during = if settled {
            let (reply, _) = fx.last_reply();
            let (mut record, rev) = findings::read(&store, &key(t)).await.unwrap().unwrap();
            record.pending = None;
            record.add_reply(reply);
            findings::replace(&store, &key(t), &record, rev)
                .await
                .unwrap()
                .unwrap();
            "reply commit"
        } else {
            "pending reply claim"
        };
        for _ in 0..2 {
            assert_eq!(
                fx.resolve_as_controller(&store, &request).await,
                ResolveOutcome::FindingChanged {
                    during: during.into(),
                    reply_acknowledged: false,
                },
                "settled: {settled}"
            );
            fx.advance(findings::CLAIM_TTL + 1);
        }
        assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1, "settled: {settled}");
        let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
        assert_eq!(record.pending.is_some(), !settled);
        assert_eq!(record.replies.len(), usize::from(settled));
        assert!(record.resolved.is_none());
        assert_eq!(fx.state(&store).await, vec![(tid(t), false)]);
    }
}

/// r5 P2: starter B is moved onto starter A's line while B's reply is claimed and kept at
/// another line. B keeps its own thread: its retry finds the reply and resolves it, once.
#[tokio::test]
async fn a_starter_moved_onto_another_starters_line_keeps_its_thread() {
    let fx = Fx::new();
    let store = Memory::default();
    fx.fake.set(|s| s.reply_line = Some(MOVED_LINE));
    let a = fx
        .fake
        .thread("bridge-host", "[codex] (w5, gpt) P1: first", CAP, 10);
    let b = fx
        .fake
        .thread("bridge-host", "[codex] (w6, gpt) P1: second", CAP, 20);
    let request = fx.request(b, HEAD);
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    fx.resolve_as_controller(&store, &request).await;
    fx.fake.set(|s| s.review_answer = Answer::Ok);
    fx.edit_comment(b, |c| c["position"] = json!(10));
    assert_eq!(
        fx.state(&store).await,
        vec![(tid(a), false), (tid(b), false)]
    );
    assert_eq!(
        fx.resolve_as_controller(&store, &request).await,
        ResolveOutcome::Resolved
    );
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
    assert_eq!(
        fx.state(&store).await,
        vec![(tid(a), false), (tid(b), true)]
    );
}

/// r5 P2: a lost answer, then the posted comment shows no login, or the resolver restarts
/// under another forge login. The claim names the login it was posted as: with no login the
/// authorship is indeterminate and the claim is kept; under another login the reply is still
/// found. Either way, one POST.
#[tokio::test]
async fn a_lost_reply_whose_authorship_changes_is_never_posted_again() {
    for no_login in [true, false] {
        let fx = Fx::new();
        let store = Memory::default();
        let t = fx.moving_thread();
        let request = fx.request(t, HEAD);
        fx.fake.set(|s| s.review_answer = Answer::Lost);
        fx.resolve_as_controller(&store, &request).await;
        fx.fake.set(|s| s.review_answer = Answer::Ok);
        let (reply, _) = fx.last_reply();
        if no_login {
            fx.edit_comment(reply, |c| {
                c.as_object_mut().unwrap().remove("user");
            });
        } else {
            fx.fake.set(|s| s.account = "other-bot");
        }
        fx.advance(findings::CLAIM_TTL + 1);
        let claimed = findings::read(&store, &key(t)).await.unwrap();
        let got = fx.resolve_as_controller(&store, &request).await;
        assert_eq!(
            fx.fake.posts_to("pulls/7/reviews"),
            1,
            "no_login {no_login}"
        );
        if no_login {
            assert_eq!(
                got,
                ResolveOutcome::FindingChanged {
                    during: "pending reply claim".into(),
                    reply_acknowledged: false,
                }
            );
            assert_eq!(findings::read(&store, &key(t)).await.unwrap(), claimed);
        } else {
            assert_eq!(got, ResolveOutcome::Resolved);
            let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
            assert_eq!(record.replies, vec![reply]);
        }
    }
}

/// r5 P2: a retry pauses after its first read of the thread; another attempt posts the same
/// moved reply and loses the answer, and its claim expires. The retry judges that claim on a
/// fresh read, not its snapshot: with the login unreadable on that read it posts nothing
/// and keeps the claim; once the login reads, the reply is found and nothing is posted.
#[tokio::test]
async fn a_paused_retry_never_posts_over_another_attempts_moved_reply() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.moving_thread();
    let request = fx.request(t, HEAD);
    let s = settings();
    let forge = fx.forge(None).with_existing_findings(&store);
    let fence = none();
    // Reads of the reviews: the retry's thread list (1), its reply's first snapshot (2).
    fx.fake.set(|s| s.suspend_reviews_read = Some(2));
    let mut retry = Box::pin(thread_resolve::resolve(
        &forge,
        &s,
        "alpha",
        &Asker::Owner,
        &request,
        &fence,
    ));
    assert!(futures::poll!(&mut retry).is_pending());
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    assert_eq!(
        fx.resolve_outcome(&store, &request).await,
        ResolveOutcome::Indeterminate {
            reply_acknowledged: false
        }
    );
    fx.fake.set(|s| {
        s.review_answer = Answer::Ok;
        s.user_fails = true;
    });
    fx.advance(findings::CLAIM_TTL + 1);
    let claimed = findings::read(&store, &key(t)).await.unwrap();
    fx.fake.resume_reviews_read.notify_one();
    let err = retry.await.unwrap_err();
    assert!(err.to_string().contains("login is unreadable"), "{err}");
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
    assert_eq!(findings::read(&store, &key(t)).await.unwrap(), claimed);
    fx.fake.set(|s| s.user_fails = false);
    assert_eq!(
        fx.resolve_outcome(&store, &request).await,
        ResolveOutcome::Resolved
    );
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
}

// ---------------------------------------------------------------------------------------
// hgl-ai#1017, r23 round 5: the claim binds the text it posted
// ---------------------------------------------------------------------------------------

/// The starter is edited after a moved reply was posted with its answer lost. The claim
/// names the posted text, so the reply is still its own: it joins the thread and is never
/// left as a thread of its own. The edited finding then gets a fresh disposition.
#[tokio::test]
async fn an_edit_around_a_lost_moved_reply_keeps_it_the_claims() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx.moving_thread();
    let request = fx.request(t, HEAD);
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    fx.resolve_as_controller(&store, &request).await;
    fx.fake.set(|s| s.review_answer = Answer::Ok);
    let (reply, _) = fx.last_reply();
    fx.edit_comment(t, |c| {
        c["body"] = json!("[codex] (w5, gpt) P1: fix, and also the caller");
        c["updated_at"] = json!("2026-12-03T12:00:00Z");
    });
    fx.advance(findings::CLAIM_TTL + 1);
    assert_eq!(fx.state(&store).await, vec![(tid(t), false)]);
    assert_eq!(
        fx.resolve_as_controller(&store, &request).await,
        ResolveOutcome::Resolved
    );
    assert_eq!(
        fx.fake.posts_to("pulls/7/reviews"),
        2,
        "the edit gets its own"
    );
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert!(record.replies.contains(&reply));
    assert_eq!(fx.state(&store).await, vec![(tid(t), true)]);
}

/// A reply with a trailing newline is posted trimmed and its answer lost. The claim names
/// the text as posted, so the retry finds it and posts nothing, after the claim's time too.
#[tokio::test]
async fn a_lost_reply_with_a_trailing_newline_is_found_not_posted_again() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    assert!(
        fx.forge(Some(&store))
            .reply_to_review_thread("alpha", 7, HEAD, &tid(t), "fixed\n", &none())
            .await
            .is_err()
    );
    fx.fake.set(|s| s.review_answer = Answer::Ok);
    fx.advance(findings::CLAIM_TTL + 1);
    let got = fx
        .forge(Some(&store))
        .reply_to_review_thread("alpha", 7, HEAD, &tid(t), "fixed\n", &none())
        .await
        .unwrap();
    assert!(matches!(got, ThreadReply::Posted(_)), "{got:?}");
    assert_eq!(fx.fake.posts_to("pulls/7/reviews"), 1);
    let (record, _) = findings::read(&store, &key(t)).await.unwrap().unwrap();
    assert!(record.pending.is_none() && record.replies.len() == 1);
}

/// A known starter whose text ends in a reply marker (a finding quoting one) is moved onto
/// another starter's line. It is no reply of either thread, so it keeps its own thread.
#[tokio::test]
async fn a_known_starter_ending_in_a_marker_keeps_its_thread_on_a_shared_line() {
    let fx = Fx::new();
    let store = Memory::default();
    let a = fx
        .fake
        .thread("bridge-host", "[codex] (w5, gpt) P1: first", CAP, 10);
    let quoting = fx.fake.thread(
        "bridge-host",
        "[codex] (w7, gpt) P1: quoted\n\n<!-- hgl-ai reply 0123456789abcdef0123456789abcdef -->",
        CAP,
        30,
    );
    // Seen once as threads: each starter has its record.
    fx.forge(Some(&store))
        .review_threads("alpha", 7)
        .await
        .unwrap();
    fx.edit_comment(quoting, |c| c["position"] = json!(10));
    assert_eq!(
        fx.state(&store).await,
        vec![(tid(a), false), (tid(quoting), false)]
    );
    let forge = fx.forge(None).with_existing_findings(&store);
    let threads = forge.review_threads("alpha", 7).await.unwrap();
    let quoted = threads.iter().find(|t| t.id == tid(quoting)).unwrap();
    let first = quoted.first_comment.as_ref().unwrap();
    assert!(first.body.starts_with("[codex] (w7, gpt) P1: quoted"));
}
