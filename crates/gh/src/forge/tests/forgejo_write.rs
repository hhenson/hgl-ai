//! The Forgejo provider's writes and FORGE-5's finding records (slice 3b), over a small
//! stateful Forgejo (threads, comments, labels, pull requests) and an in-memory record
//! store. The `resolve_conformance` cases take any [`ForgeWrite`] and run unchanged
//! against another provider.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use hgl_ai_proto::Seat;

use super::*;
use crate::Settings;
use crate::forge::forgejo::ForgejoForge;
use crate::forge::forgejo::findings::memory::Memory;
use crate::forge::forgejo::transport::{Accept, Boxed, Method, Reply, Transport};
use crate::forge::{
    BranchMerge, CommentOutcome, ForgeWrite, GitlinkCommit, NewPullRequest, ThreadResolution,
    ThreadResolveOutcome,
};
use crate::thread_resolve::{self, Asker};

const WEB: &str = "https://forge.example.test/forge";
const API: &str = "https://forge.example.test/forge/api/v1";
const R: &str = "repos/org-alpha/alpha";
const TOKEN: &str = "tok-forgejo-write";

/// How the next review write is answered.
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

type Hook = Box<dyn FnOnce() + Send>;

struct State {
    head: String,
    /// Review ID and its comments.
    reviews: Vec<(u64, Vec<Value>)>,
    next: u64,
    issue_comments: Vec<Value>,
    repo_labels: Vec<(u64, String)>,
    issue_labels: Vec<String>,
    title: String,
    review_answer: Answer,
    comment_status: u16,
    writes: Vec<(String, Option<Value>)>,
    reviews_reads: usize,
    /// Run when the reviews list has been read this many times.
    on_reviews_read: Option<(usize, Hook)>,
}

/// A stateful Forgejo for one pull request (#7) of `org-alpha/alpha`.
struct Fake {
    state: Mutex<State>,
}

impl Fake {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                head: HEAD.into(),
                reviews: Vec::new(),
                next: 100,
                issue_comments: Vec::new(),
                repo_labels: vec![(1, "ready".into()), (2, "tier-2".into()), (3, "7".into())],
                issue_labels: vec!["tier-2".into()],
                title: "A change".into(),
                review_answer: Answer::Ok,
                comment_status: 201,
                writes: Vec::new(),
                reviews_reads: 0,
                on_reviews_read: None,
            }),
        })
    }

    fn id(s: &mut State) -> u64 {
        s.next += 1;
        s.next
    }

    /// Open a thread at `path`, new-side line `line`, by `login`: its first comment's ID.
    fn thread(&self, login: &str, body: &str, path: &str, line: u64) -> u64 {
        let mut s = self.state.lock().unwrap();
        let review = Self::id(&mut s);
        let id = Self::id(&mut s);
        let c = json!({
            "id": id, "path": path, "position": line, "original_position": 0,
            "body": body, "user": {"login": login},
            "original_commit_id": s.head, "commit_id": s.head,
        });
        s.reviews.push((review, vec![c]));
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
        Reply {
            status: 200,
            total_count: Some(items.len().to_string()),
            body: Value::Array(items).to_string(),
            ..Reply::default()
        }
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
        let s = self.state.lock().unwrap();
        let review_comments = format!("{R}/pulls/7/reviews/");
        match path {
            p if p == format!("{R}/pulls/7") => Self::json(
                200,
                json!({"number": 7, "state": "open", "draft": false, "title": s.title,
                       "head": {"sha": s.head}, "base": {"ref": "main", "sha": MAIN}}),
            ),
            p if p == format!("{R}/pulls/7/reviews") => Self::page(
                s.reviews
                    .iter()
                    .map(|(id, c)| json!({"id": id, "state": "COMMENT", "comments_count": c.len()}))
                    .collect(),
            ),
            p if p.starts_with(&review_comments) && p.ends_with("/comments") => {
                let id: u64 = p[review_comments.len()..p.len() - "/comments".len()]
                    .parse()
                    .unwrap();
                match s.reviews.iter().find(|(r, _)| *r == id) {
                    Some((_, c)) => Self::json(200, Value::Array(c.clone())),
                    None => Self::json(404, json!({})),
                }
            }
            p if p == format!("{R}/labels") => Self::page(
                s.repo_labels
                    .iter()
                    .map(|(id, n)| json!({"id": id, "name": n}))
                    .collect(),
            ),
            p if p == format!("{R}/issues/7/labels") => Self::json(
                200,
                Value::Array(s.issue_labels.iter().map(|n| json!({"name": n})).collect()),
            ),
            p if p == format!("{R}/issues/7/comments") => Self::page(s.issue_comments.clone()),
            _ => Self::json(599, json!({"unscripted": path})),
        }
    }

    fn write(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Reply> {
        let mut s = self.state.lock().unwrap();
        s.writes
            .push((format!("{} {path}", method.as_str()), body.cloned()));
        let b = body.cloned().unwrap_or(Value::Null);
        match (method, path) {
            (Method::Post, p) if p == format!("{R}/pulls/7/reviews") => {
                if let Answer::Status(st) = s.review_answer {
                    return Ok(Self::json(st, json!({"message": "secret-in-body"})));
                }
                let review = Self::id(&mut s);
                let mut made = Vec::new();
                for c in b["comments"].as_array().unwrap() {
                    let id = Self::id(&mut s);
                    made.push(json!({
                        "id": id, "path": c["path"],
                        "position": c.get("new_position").cloned().unwrap_or(json!(0)),
                        "original_position": c.get("old_position").cloned().unwrap_or(json!(0)),
                        "body": c["body"], "user": {"login": "bridge-host"},
                        "original_commit_id": b.get("commit_id").cloned().unwrap_or(json!(s.head)),
                        "commit_id": s.head,
                    }));
                }
                s.reviews.push((review, made));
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
            (Method::Post, p) if p == format!("{R}/issues/7/comments") => {
                if s.comment_status >= 300 {
                    return Ok(Self::json(
                        s.comment_status,
                        json!({"message": "secret-in-body"}),
                    ));
                }
                let id = Self::id(&mut s);
                let c = json!({"id": id, "body": b["body"], "user": {"login": "bridge-host"},
                               "created_at": "2026-12-03T10:00:00Z"});
                s.issue_comments.push(c.clone());
                Ok(Self::json(201, c))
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
            (Method::Post, p) if p == format!("{R}/pulls") => {
                Ok(Self::json(201, json!({"number": 8, "title": b["title"]})))
            }
            (Method::Patch, p) if p == format!("{R}/pulls/7") => {
                s.title = b["title"].as_str().unwrap().to_owned();
                Ok(Self::json(201, json!({"number": 7, "title": s.title})))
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
    fn get<'a>(
        &'a self,
        url: &'a str,
        _accept: Accept,
        _token: Option<&'a str>,
        _max: usize,
    ) -> Boxed<'a, Result<Reply>> {
        Box::pin(async move { Ok(self.read(&rel(url))) })
    }

    fn send<'a>(
        &'a self,
        method: Method,
        url: &'a str,
        body: Option<&'a Value>,
        _token: &'a str,
        _max: usize,
    ) -> Boxed<'a, Result<Reply>> {
        Box::pin(async move { self.write(method, &rel(url), body) })
    }
}

struct Fx {
    fake: Arc<Fake>,
    _dir: tempfile::TempDir,
    tok: PathBuf,
}

impl Fx {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let tok = write_secret_file(dir.path(), "forgejo.tok", TOKEN);
        Self {
            fake: Fake::new(),
            _dir: dir,
            tok,
        }
    }

    /// A provider over the fake (a fresh process each call: nothing is kept between).
    fn forge<'a>(&self, store: Option<&'a Memory>) -> ForgejoForge<'a> {
        let f = ForgejoForge::with_transport(
            self.fake.clone(),
            ResolvedRepo::new(
                "alpha",
                ForgeProvider::Forgejo,
                "org-alpha",
                WEB,
                API,
                format!("{WEB}/org-alpha/alpha.git"),
            ),
            RoleCredential {
                role: Some("bridge".into()),
                token_file: Some(self.tok.clone()),
                landing_token_file: None,
            },
        )
        .unwrap();
        match store {
            Some(m) => f.with_findings(m),
            None => f,
        }
    }
}

fn resolution(thread: u64, head: &str) -> ThreadResolution {
    ThreadResolution {
        number: 7,
        thread,
        head: head.into(),
        reply: "Fixed in the next commit.".into(),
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

/// Provider-independent `thread resolve` conformance cases (FORGE-5, FORGE-2). Each takes
/// a provider in the state it names and a count of the replies posted.
pub(super) mod resolve_conformance {
    use super::*;

    /// PC-10: resolved once; a restarted provider's retry writes nothing and says so.
    pub(crate) async fn assert_resolved_once_across_a_restart<A: ForgeWrite, B: ForgeWrite>(
        first: &A,
        restarted: &B,
        repo: &str,
        resolution: &ThreadResolution,
        replies: impl Fn() -> usize,
    ) {
        let before = replies();
        assert_eq!(
            first.resolve_thread(repo, resolution).await.unwrap(),
            ThreadResolveOutcome::Resolved
        );
        assert_eq!(replies(), before + 1);
        let threads = restarted
            .review_threads(repo, resolution.number)
            .await
            .unwrap();
        let t = threads
            .iter()
            .find(|t| t.first_comment.as_ref().and_then(|c| c.id) == Some(resolution.thread))
            .unwrap();
        assert!(t.resolved);
        assert_eq!(
            restarted.resolve_thread(repo, resolution).await.unwrap(),
            ThreadResolveOutcome::AlreadyResolved
        );
        assert_eq!(replies(), before + 1, "a retry posts no second reply");
    }

    /// PC-1: a head that moved is refused with the head the forge has, nothing written,
    /// and the thread still unresolved.
    pub(crate) async fn assert_moved_head_writes_nothing<F: ForgeWrite>(
        forge: &F,
        repo: &str,
        resolution: &ThreadResolution,
        current: &str,
        replies: impl Fn() -> usize,
    ) {
        let before = replies();
        assert_eq!(
            forge.resolve_thread(repo, resolution).await.unwrap(),
            ThreadResolveOutcome::HeadMoved {
                head: current.into()
            }
        );
        assert_eq!(replies(), before);
        let threads = forge.review_threads(repo, resolution.number).await.unwrap();
        assert!(threads.iter().all(|t| !t.resolved));
    }

    /// A thread the pull request does not have: nothing written.
    pub(crate) async fn assert_unknown_thread_writes_nothing<F: ForgeWrite>(
        forge: &F,
        repo: &str,
        resolution: &ThreadResolution,
        replies: impl Fn() -> usize,
    ) {
        let before = replies();
        assert_eq!(
            forge.resolve_thread(repo, resolution).await.unwrap(),
            ThreadResolveOutcome::NoSuchThread
        );
        assert_eq!(replies(), before);
    }
}

// ---------------------------------------------------------------------------------------
// FORGE-5: finding records and `thread resolve`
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
    assert_eq!(threads[0].first_comment.as_ref().unwrap().id, Some(t));
    // Opened, not resolved, and by the hub key of this forge, repository, PR and comment.
    let entries = store.entries.lock().unwrap().clone();
    assert_eq!(entries.len(), 1);
    let (key, (value, _)) = entries.iter().next().unwrap();
    assert!(key.starts_with("forge.findings.") && key.len() <= 64);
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
}

#[tokio::test]
async fn forgejo_conformance_resolve_once_across_a_restart() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let replies = || fx.fake.posts_to("pulls/7/reviews");
    resolve_conformance::assert_resolved_once_across_a_restart(
        &fx.forge(Some(&store)),
        &fx.forge(Some(&store)),
        "alpha",
        &resolution(t, HEAD),
        replies,
    )
    .await;
    // The reply is on the thread (same file and line), with the record's marker.
    let (_, Some(review)) = fx.writes_last() else {
        panic!()
    };
    let c = &review["comments"][0];
    assert_eq!(c["path"], "src/a.rs");
    assert_eq!(c["new_position"], 3);
    assert!(c["body"].as_str().unwrap().contains("<!-- hgl-ai resolve "));
    assert_eq!(review["commit_id"], HEAD);
}

impl Fx {
    fn writes_last(&self) -> (String, Option<Value>) {
        self.fake.writes().last().cloned().unwrap()
    }
}

#[tokio::test]
async fn forgejo_conformance_moved_head_and_unknown_thread_write_nothing() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    fx.fake.set(|s| s.head = OTHER_HEAD.into());
    let replies = || fx.fake.posts_to("pulls/7/reviews");
    let forge = fx.forge(Some(&store));
    resolve_conformance::assert_moved_head_writes_nothing(
        &forge,
        "alpha",
        &resolution(t, HEAD),
        OTHER_HEAD,
        replies,
    )
    .await;
    resolve_conformance::assert_unknown_thread_writes_nothing(
        &forge,
        "alpha",
        &resolution(t + 1000, OTHER_HEAD),
        replies,
    )
    .await;
    assert!(fx.fake.writes().is_empty());
}

/// PC-10 at the worst moment: the reply was made but its answer was lost. The record is
/// still open (the gate still blocks); the retry finds the reply by its marker, posts none.
#[tokio::test]
async fn a_reply_whose_answer_was_lost_is_found_by_its_marker_not_posted_again() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    fx.fake.set(|s| s.review_answer = Answer::Lost);
    let err = fx
        .forge(Some(&store))
        .resolve_thread("alpha", &resolution(t, HEAD))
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
    assert_eq!(
        fx.forge(Some(&store))
            .resolve_thread("alpha", &resolution(t, HEAD))
            .await
            .unwrap(),
        ThreadResolveOutcome::Resolved
    );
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
    assert_eq!(
        fx.forge(Some(&store))
            .resolve_thread("alpha", &resolution(t, HEAD))
            .await
            .unwrap(),
        ThreadResolveOutcome::Resolved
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
    let err = fx
        .forge(Some(&store))
        .resolve_thread("alpha", &resolution(t, HEAD))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("HTTP 422"), "{err}");
    assert!(!err.to_string().contains("secret"), "{err}");
    let threads = fx
        .forge(Some(&store))
        .review_threads("alpha", 7)
        .await
        .unwrap();
    assert!(!threads[0].resolved);
}

/// A thread resolved earlier stays resolved whatever the head is now; the retry writes
/// nothing.
#[tokio::test]
async fn a_retry_after_the_head_moved_is_already_resolved() {
    let fx = Fx::new();
    let store = Memory::default();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    fx.forge(Some(&store))
        .resolve_thread("alpha", &resolution(t, HEAD))
        .await
        .unwrap();
    fx.fake.set(|s| s.head = OTHER_HEAD.into());
    let writes = fx.fake.writes().len();
    assert_eq!(
        fx.forge(Some(&store))
            .resolve_thread("alpha", &resolution(t, HEAD))
            .await
            .unwrap(),
        ThreadResolveOutcome::AlreadyResolved
    );
    assert_eq!(fx.fake.writes().len(), writes);
}

/// PC-11: two resolves of one thread start together. The one whose claim loses the
/// revision check posts nothing and says another is in progress.
#[tokio::test]
async fn of_two_resolves_started_together_only_one_posts() {
    let fx = Fx::new();
    let store = Arc::new(Memory::default());
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    // Open the record, as the gate would have.
    fx.forge(Some(store.as_ref()))
        .review_threads("alpha", 7)
        .await
        .unwrap();
    // The other resolve claims the record between this one's read and its claim (on the
    // marker read, the second read of the reviews list in this call).
    let other = store.clone();
    let reads = fx.fake.state.lock().unwrap().reviews_reads;
    fx.fake.set(move |s| {
        s.on_reviews_read = Some((
            reads + 2,
            Box::new(move || {
                let mut e = other.entries.lock().unwrap();
                let (_, (value, rev)) = e.iter_mut().next().unwrap();
                let mut r: Value = serde_json::from_str(value).unwrap();
                r["claims"] = json!(1);
                *value = r.to_string();
                *rev += 1000;
            }),
        ))
    });
    let err = fx
        .forge(Some(store.as_ref()))
        .resolve_thread("alpha", &resolution(t, HEAD))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("in progress"), "{err}");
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
               "marker": "0".repeat(32), "resolved": {"head": HEAD, "reply": 1}}),
        json!({"forge": API, "repo": "org-alpha/alpha", "pr": 7, "thread": 102,
               "marker": "0".repeat(32), "resolved": {"head": "nope", "reply": 1}}),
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

/// Without the hub's records nothing is resolved and nothing can be: the entry cannot be
/// satisfied and no write is made.
#[tokio::test]
async fn without_records_every_thread_is_unresolved_and_resolve_cannot_be_satisfied() {
    let fx = Fx::new();
    let t = fx
        .fake
        .thread("bridge-host", "[gpt] (r5, gpt) P1: fix", "src/a.rs", 3);
    let forge = fx.forge(None);
    assert!(!forge.review_threads("alpha", 7).await.unwrap()[0].resolved);
    let err = forge
        .resolve_thread("alpha", &resolution(t, HEAD))
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Unsupported(ref op) if op == "resolve_thread"),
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
        &resolution(r5, HEAD),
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
        &resolution(owner, HEAD),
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
        thread_resolve::resolve(&forge, &s, "alpha", &Asker::Owner, &resolution(owner, HEAD))
            .await
            .unwrap(),
        ThreadResolveOutcome::Resolved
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
            &fx.forge(Some(&store)),
            &s,
            "alpha",
            &asker,
            &resolution(t, HEAD),
        )
        .await;
        let what = format!("{asker:?} on a thread by {opened_by}: {body}");
        if allowed {
            assert_eq!(got.unwrap(), ThreadResolveOutcome::Resolved, "{what}");
            let (_, Some(review)) = fx.writes_last() else {
                panic!("{what}")
            };
            assert!(
                review["comments"][0]["body"]
                    .as_str()
                    .unwrap()
                    .starts_with("Resolved by "),
                "{what}"
            );
        } else {
            assert!(got.is_err(), "{what}");
            assert!(fx.fake.writes().is_empty(), "{what}");
        }
    }
}

// ---------------------------------------------------------------------------------------
// The other writes
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn a_comment_is_posted_with_the_forges_time_or_declined() {
    let fx = Fx::new();
    let forge = fx.forge(None);
    let posted = forge.post_comment("alpha", 7, "hello").await.unwrap();
    assert_eq!(posted.created_at.as_deref(), Some("2026-12-03T10:00:00Z"));
    assert_eq!(fx.fake.posts_to("issues/7/comments"), 1);
    for status in [403, 404, 423] {
        fx.fake.set(|s| s.comment_status = status);
        assert_eq!(
            forge
                .post_comment_unless_declined("alpha", 7, "x")
                .await
                .unwrap(),
            CommentOutcome::Declined
        );
        assert!(forge.post_comment("alpha", 7, "x").await.is_err());
    }
    fx.fake.set(|s| s.comment_status = 500);
    let err = forge
        .post_comment_unless_declined("alpha", 7, "x")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("HTTP 500"), "{err}");
    assert!(!err.to_string().contains("secret"), "{err}");
}

#[tokio::test]
async fn labels_are_added_removed_listed_and_renamed_by_name() {
    let fx = Fx::new();
    let forge = fx.forge(None);
    forge.add_label("alpha", 7, "ready").await.unwrap();
    // A label named like an ID is still the name.
    forge.add_label("alpha", 7, "7").await.unwrap();
    assert_eq!(
        fx.fake.state.lock().unwrap().issue_labels,
        ["tier-2", "ready", "7"]
    );
    // Not defined in the repository: an error, not a silent no-op.
    assert!(forge.add_label("alpha", 7, "missing").await.is_err());
    forge.remove_label("alpha", 7, "7").await.unwrap();
    forge.remove_label("alpha", 7, "ready").await.unwrap();
    let deletes = fx
        .fake
        .writes()
        .iter()
        .filter(|(w, _)| w.starts_with("DELETE"))
        .count();
    // Absent already: nothing to do, nothing written.
    forge.remove_label("alpha", 7, "ready").await.unwrap();
    assert_eq!(
        fx.fake
            .writes()
            .iter()
            .filter(|(w, _)| w.starts_with("DELETE"))
            .count(),
        deletes
    );
    assert_eq!(fx.fake.state.lock().unwrap().issue_labels, ["tier-2"]);
    assert_eq!(
        forge.repo_label_names("alpha").await.unwrap(),
        ["ready", "tier-2", "7"]
    );
    forge
        .rename_label("alpha", "ready", "ready-2")
        .await
        .unwrap();
    assert!(forge.rename_label("alpha", "ready", "x").await.is_err());
    assert_eq!(
        forge.repo_label_names("alpha").await.unwrap(),
        ["ready-2", "tier-2", "7"]
    );
}

#[tokio::test]
async fn a_label_name_that_changes_the_request_is_refused_before_any_call() {
    let fx = Fx::new();
    let forge = fx.forge(None);
    for bad in ["", "a/b", "a?b", "a#b", "a%2F", "..", "a\nb"] {
        assert!(forge.add_label("alpha", 7, bad).await.is_err(), "{bad:?}");
        assert!(
            forge.remove_label("alpha", 7, bad).await.is_err(),
            "{bad:?}"
        );
        assert!(
            forge.rename_label("alpha", bad, "x").await.is_err(),
            "{bad:?}"
        );
    }
    assert!(fx.fake.writes().is_empty());
}

#[tokio::test]
async fn a_pull_request_is_opened_and_retitled_and_a_draft_keeps_its_prefix() {
    let fx = Fx::new();
    let forge = fx.forge(None);
    let request = NewPullRequest {
        title: "Pins".into(),
        body: "b".into(),
        branch: "hgl-ai/pins".into(),
        base: "main".into(),
        draft: true,
    };
    assert_eq!(forge.open_pull_request("alpha", &request).await.unwrap(), 8);
    let (_, Some(body)) = fx.writes_last() else {
        panic!()
    };
    assert_eq!(body["title"], "WIP: Pins");
    assert_eq!(body["head"], "hgl-ai/pins");
    fx.fake.set(|s| s.title = "WIP: Batch".into());
    forge
        .retitle_pull_request("alpha", 7, "Batch 2")
        .await
        .unwrap();
    assert_eq!(fx.fake.state.lock().unwrap().title, "WIP: Batch 2");
    fx.fake.set(|s| s.title = "Batch".into());
    forge
        .retitle_pull_request("alpha", 7, "Batch 3")
        .await
        .unwrap();
    assert_eq!(fx.fake.state.lock().unwrap().title, "Batch 3");
}

/// Forgejo's API makes no commit, tree or ref: these cannot be satisfied, and nothing is
/// written.
#[tokio::test]
async fn git_data_writes_cannot_be_satisfied() {
    let fx = Fx::new();
    let forge = fx.forge(None);
    let merge = BranchMerge {
        branch: "train/1".into(),
        commit: HEAD.into(),
        message: "m".into(),
    };
    assert!(matches!(
        forge.merge_into_branch("alpha", &merge).await,
        Err(Error::Unsupported(op)) if op == "merge_into_branch"
    ));
    let commit = GitlinkCommit {
        branch: "pins".into(),
        main: MAIN.into(),
        message: "m".into(),
        gitlinks: Vec::new(),
    };
    assert!(matches!(
        forge.publish_gitlink_commit("alpha", &commit).await,
        Err(Error::Unsupported(op)) if op == "publish_gitlink_commit"
    ));
    assert!(fx.fake.writes().is_empty());
}

/// No credential: every write is refused before any request.
#[tokio::test]
async fn writes_without_a_credential_are_refused_before_any_request() {
    let fx = Fx::new();
    let forge = ForgejoForge::with_transport(
        fx.fake.clone(),
        ResolvedRepo::new(
            "alpha",
            ForgeProvider::Forgejo,
            "org-alpha",
            WEB,
            API,
            format!("{WEB}/org-alpha/alpha.git"),
        ),
        RoleCredential::default(),
    )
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
