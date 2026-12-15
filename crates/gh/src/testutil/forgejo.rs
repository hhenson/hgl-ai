//! Shared Forgejo transport. Use Fixture for in-memory tests. Landing tests supply local Git.
use super::{FORGEJO_API, on_forgejo, settings};
use crate::{
    Result, Settings,
    exec::{Gh, Output},
    forge,
};
use forge::http::{Boxed, Method, Reply, Request, Transport};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard},
};

pub(crate) mod git;
mod issues;
mod pulls;
mod reviews;
mod statuses;

#[cfg(feature = "integration-tests")]
use git::Repos;

/// A `gh` that must not run: each run is recorded and fails.
#[derive(Clone, Default)]
pub(crate) struct NoGh(Arc<Mutex<Vec<String>>>);

impl NoGh {
    pub(crate) fn runs(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

impl Gh for NoGh {
    async fn exec(&self, args: Vec<String>, _stdin: Option<Vec<u8>>) -> Result<Output> {
        self.0.lock().unwrap().push(args.join(" "));
        Err(crate::Error::Auth("gh must not run".into()))
    }
}

pub(crate) struct Fixture {
    pub s: Settings,
    pub gh: NoGh,
    pub api: Arc<Fake>,
    _dir: tempfile::TempDir,
}

impl Fixture {
    /// The first repository is the default for `api.set` and relative route hooks.
    /// Use `api.repo(&s.full(name))` for cross-repository evidence.
    pub fn new(names: &[&str]) -> Self {
        Self::with_settings(settings(), names)
    }

    pub fn with_settings(mut s: Settings, names: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        s.repos = names.iter().map(|n| n.to_string()).collect();
        for name in names {
            let url = s.clone_url_for(name);
            on_forgejo(&mut s, name, dir.path());
            if std::path::Path::new(&url).is_absolute() {
                s.resolved_repos
                    .get_mut(&s.repo_name(name))
                    .unwrap()
                    .clone_url = url;
            }
        }
        assert!(!s.github_serves_any());
        let api = Fake::memory(
            names.iter().map(|name| s.full(name)),
            &s.note_authors[0],
            FORGEJO_API,
        );
        Self {
            s,
            api,
            gh: NoGh::default(),
            _dir: dir,
        }
    }

    /// A linked issue can name the same repository under a different owner.
    pub fn add_external(&mut self, full: &str) {
        let repo = Repo {
            full: full.into(),
            next: 500,
            ..Repo::default()
        };
        assert!(
            Arc::get_mut(&mut self.api)
                .unwrap()
                .repos
                .insert(full.into(), Mutex::new(repo))
                .is_none()
        );
    }

    /// Serve API calls in memory while the code under test fetches real Git objects.
    #[cfg(feature = "integration-tests")]
    pub fn with_clone_url(repo: &str, url: &str) -> Self {
        let mut fx = Self::new(&[repo]);
        let key = fx.s.repo_name(repo);
        fx.s.resolved_repos.get_mut(&key).unwrap().clone_url = url.into();
        fx
    }

    /// Keep task-local provider construction and the no-gh assertion together.
    pub async fn run<F: Future>(&self, f: F) -> F::Output {
        let result = forge::test_transport::CURRENT
            .scope(self.api.clone(), f)
            .await;
        assert!(
            self.gh.runs().is_empty(),
            "unexpected gh calls: {:?}",
            self.gh.runs()
        );
        result
    }

    /// Check the wire representation itself, including fields the provider discards.
    pub(crate) async fn get(&self, route: &str) -> Reply {
        let url = format!("{FORGEJO_API}/repos/{}/{route}", self.api.primary);
        self.api
            .send(Request::get(&url, forge::http::JSON, None, 1 << 20))
            .await
            .unwrap()
    }
}

#[derive(Default)]
pub(crate) struct Repo {
    full: String,
    pub main: String,
    #[cfg(feature = "integration-tests")]
    pub local: Option<Arc<Repos>>,
    pub archived: bool,
    pub pulls: BTreeMap<u64, pulls::Pull>,
    pub issues: BTreeMap<u64, issues::Issue>,
    pub labels: BTreeMap<u64, String>,
    pub reviews: Vec<(u64, Value, Value)>,
    pub reviews_short: bool,
    pub statuses: BTreeMap<String, Vec<Value>>,
    pub parents: BTreeMap<String, Vec<String>>,
    pub trees: BTreeMap<String, Vec<Value>>,
    pub blobs: BTreeMap<String, String>,
    pub page_size: Option<usize>,
    #[cfg(feature = "integration-tests")]
    pub marks: usize,
    pub updates: Vec<String>,
    /// Branch tips, for pull requests opened through the API.
    pub refs: Option<Refs>,
    next: u64,
}

pub(crate) type Refs = Box<dyn Fn(&str) -> Option<String> + Send>;

impl Repo {
    fn main(&self) -> String {
        #[cfg(feature = "integration-tests")]
        if let Some(repo) = &self.local {
            return repo.main();
        }
        self.main.clone()
    }

    fn has_local(&self) -> bool {
        #[cfg(feature = "integration-tests")]
        {
            self.local.is_some()
        }
        #[cfg(not(feature = "integration-tests"))]
        {
            false
        }
    }

    fn dispatch(&mut self, req: Request<'_>, path: &[&str], login: &str) -> Reply {
        match (req.method, path) {
            (Method::Get, []) => ok(json!({"full_name": self.full, "archived": self.archived})),
            (Method::Get, ["branches", "main"]) => {
                ok(json!({"name": "main", "commit": {"id": self.main()}}))
            }
            (_, ["pulls", n, "reviews", rest @ ..]) => {
                self.reviews(req, n.parse().unwrap(), rest, login)
            }
            (_, ["pulls", rest @ ..]) => self.pulls(req, rest),
            (_, ["issues" | "labels", ..]) => self.issues(req, path, login),
            (_, ["commits", sha, "status"]) => self.status(req, sha),
            (Method::Get, ["git" | "commits" | "contents", ..]) => self.git(req, path),
            _ => panic!("unexpected request {req:?}"),
        }
    }

    fn page(&self, req: Request<'_>, items: Vec<Value>) -> Reply {
        let total = items.len();
        let (from, size) = self.window(req);
        let mut reply = ok(json!(
            items.into_iter().skip(from).take(size).collect::<Vec<_>>()
        ))
        .with_header("x-total-count", total.to_string());
        if from + size < total {
            let url = req.url.split("&page=").next().unwrap();
            reply = reply.with_header(
                "link",
                format!("<{url}&page={}>; rel=\"next\"", from / size + 2),
            );
        }
        reply
    }

    fn window(&self, req: Request<'_>) -> (usize, usize) {
        let number =
            |key, fallback| query(req.url, key).map_or(fallback, |v| v.parse::<usize>().unwrap());
        let size = number("limit", 50).min(self.page_size.unwrap_or(50));
        ((number("page", 1) - 1) * size, size)
    }
}

fn query<'a>(url: &'a str, key: &str) -> Option<&'a str> {
    url.split_once('?')?
        .1
        .split('&')
        .find_map(|kv| kv.strip_prefix(&format!("{key}=")))
}

fn ok(v: Value) -> Reply {
    Reply::new(200, v.to_string())
}
fn missing() -> Reply {
    Reply::new(404, r#"{"message":"not found"}"#)
}

#[derive(Clone, Debug)]
pub(crate) struct Call {
    pub method: Method,
    pub path: String,
    pub url: String,
    pub body: Option<Value>,
}

pub(crate) enum Hook {
    #[cfg(feature = "integration-tests")]
    BeforeAsync(std::pin::Pin<Box<dyn Future<Output = ()> + Send>>),
    Before(Box<dyn FnOnce() + Send>),
    After(Box<dyn FnOnce(Reply) -> Result<Reply> + Send>),
    Fail(Reply),
    Hold(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    ),
}

#[derive(Default)]
struct Log {
    calls: Vec<Call>,
    hooks: BTreeMap<(String, String, usize), Hook>,
}

pub(crate) struct Fake {
    api: &'static str,
    login: String,
    primary: String,
    repos: BTreeMap<String, Mutex<Repo>>,
    log: Mutex<Log>,
}

impl Fake {
    fn memory(names: impl Iterator<Item = String>, login: &str, api: &'static str) -> Arc<Self> {
        let mut names = names.peekable();
        let primary = names.peek().unwrap().clone();
        let repos = names
            .map(|full| {
                let repo = Repo {
                    full: full.clone(),
                    main: "a".repeat(40),
                    next: 500,
                    ..Repo::default()
                };
                (full, Mutex::new(repo))
            })
            .collect();
        Arc::new(Self {
            api,
            login: login.into(),
            primary,
            repos,
            log: Mutex::default(),
        })
    }

    #[cfg(feature = "integration-tests")]
    pub fn landing(repos: Arc<Repos>, owner: &str, repo: &str, api: &'static str) -> Arc<Self> {
        let fake = Self::memory(std::iter::once(format!("{owner}/{repo}")), "hgl-bot", api);
        fake.set(|s| {
            s.local = Some(repos);
            for n in [7, 8] {
                s.pull(n, "");
            }
        });
        fake
    }

    pub fn repo(&self, full: &str) -> MutexGuard<'_, Repo> {
        self.repos[full].lock().unwrap()
    }

    pub fn state(&self) -> MutexGuard<'_, Repo> {
        self.repo(&self.primary)
    }

    pub fn set<T>(&self, f: impl FnOnce(&mut Repo) -> T) -> T {
        f(&mut self.state())
    }

    pub fn calls(&self) -> Vec<Call> {
        self.log.lock().unwrap().calls.clone()
    }

    /// Route relative to the primary repository (`user` is the account read). Counts include
    /// every query and failed attempt.
    pub fn on(&self, method: Method, path: &str, n: usize, hook: Hook) {
        let path = if path.starts_with("repos/") || path == "user" {
            path.to_owned()
        } else {
            format!("repos/{}/{path}", self.primary)
                .trim_end_matches('/')
                .to_owned()
        };
        assert!(
            self.log
                .lock()
                .unwrap()
                .hooks
                .insert((method.as_str().into(), path, n), hook)
                .is_none()
        );
    }

    pub fn edit_reply(&self, path: &str, n: usize, edit: impl FnOnce(&mut Value) + Send + 'static) {
        self.on(
            Method::Get,
            path,
            n,
            Hook::After(Box::new(move |mut reply| {
                assert_eq!(reply.status, 200);
                let mut value = serde_json::from_str(&reply.body).unwrap();
                edit(&mut value);
                reply.body = value.to_string();
                Ok(reply)
            })),
        );
    }

    pub fn change_on_read(
        self: &Arc<Self>,
        path: &str,
        n: usize,
        change: impl FnOnce(&mut Repo) + Send + 'static,
    ) {
        let api = Arc::downgrade(self);
        self.on(
            Method::Get,
            path,
            n,
            Hook::Before(Box::new(move || api.upgrade().unwrap().set(change))),
        );
    }

    pub fn assert_read_only(&self) {
        for call in self.calls() {
            assert_eq!(call.method, Method::Get, "{call:?}");
        }
    }

    #[cfg(feature = "integration-tests")]
    pub fn on_repo_read(&self, n: usize, hook: impl FnOnce() + Send + 'static) {
        self.on(Method::Get, "", n, Hook::Before(Box::new(hook)));
    }

    fn record(&self, req: Request<'_>, path: &str) -> Option<Hook> {
        let mut log = self.log.lock().unwrap();
        log.calls.push(Call {
            method: req.method,
            path: path.to_owned(),
            body: req.body.cloned(),
            url: req.url.into(),
        });
        if log.hooks.is_empty() {
            return None;
        }
        let n = log
            .calls
            .iter()
            .filter(|c| c.method == req.method && c.path == path)
            .count();
        log.hooks
            .remove(&(req.method.as_str().into(), path.into(), n))
    }
}

impl Transport for Fake {
    fn send<'a>(&'a self, req: Request<'a>) -> Boxed<'a, Result<Reply>> {
        Box::pin(async move {
            let path = req
                .url
                .strip_prefix(self.api)
                .unwrap()
                .strip_prefix('/')
                .unwrap()
                .split('?')
                .next()
                .unwrap();
            // Never hold the log or repository lock across a hook or an await.
            let after = match self.record(req, path) {
                Some(Hook::Fail(reply)) => return Ok(reply),
                Some(Hook::After(f)) => Some(f),
                #[cfg(feature = "integration-tests")]
                Some(Hook::BeforeAsync(f)) => {
                    f.await;
                    None
                }
                Some(Hook::Before(f)) => {
                    f();
                    None
                }
                Some(Hook::Hold(arrived, resume)) => {
                    arrived.send(()).unwrap();
                    resume.await.unwrap();
                    None
                }
                None => None,
            };
            let reply = if path == "user" && req.method == Method::Get {
                ok(json!({"login": self.login}))
            } else {
                let mut parts = path.split('/');
                assert_eq!(parts.next(), Some("repos"));
                let full = format!("{}/{}", parts.next().unwrap(), parts.next().unwrap());
                self.repo(&full)
                    .dispatch(req, &parts.collect::<Vec<_>>(), &self.login)
            };
            match after {
                Some(f) => f(reply),
                None => Ok(reply),
            }
        })
    }
}

#[tokio::test]
async fn holding_the_second_read_allows_concurrent_changes_and_records_each_attempt() {
    use crate::forge::Forge;
    use tokio::sync::oneshot;
    let fx = Fixture::new(&["alpha"]);
    let (arrived, held) = oneshot::channel();
    let (resume, wait) = oneshot::channel();
    fx.api
        .on(Method::Get, "branches/main", 2, Hook::Hold(arrived, wait));
    fx.run(async {
        let f = forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
        let read = || crate::gate::main_head(&fx.gh, &fx.s, "alpha");
        assert_eq!(read().await.unwrap(), "a".repeat(40));
        let second = read();
        tokio::pin!(second);
        tokio::select! {
            result = &mut second => panic!("second read missed the hold: {result:?}"),
            arrived = held => arrived.unwrap(),
        }
        fx.api.set(|r| {
            r.main = "b".repeat(40);
            r.statuses.insert(
                r.main.clone(),
                vec![json!({"context":"build","status":"success","id":1})],
            );
        });
        resume.send(()).unwrap();
        let head = second.await.unwrap();
        assert_eq!(head, "b".repeat(40));
        assert_eq!(
            f.commit_checks("alpha", &head).await.unwrap()[0].name,
            "build"
        );
    })
    .await;
    assert_eq!(fx.api.calls().len(), 3);
}

#[tokio::test]
async fn issue_labels_and_reviews_are_read_back_after_writes() {
    use crate::forge::{Fence, Forge, ForgeWrite, IssueRef, ReviewVerdict};
    let fx = Fixture::new(&["alpha"]);
    let head = "b".repeat(40);
    fx.api.set(|r| {
        r.pull(7, &head);
        r.labels.insert(17, "ready".into());
    });
    fx.run(async {
        let f = forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
        let issue = IssueRef::new(fx.s.full("alpha"), 7);
        f.add_label("alpha", 7, "ready").await.unwrap();
        assert_eq!(f.issue_labels(&issue).await.unwrap().unwrap(), ["ready"]);
        f.remove_label("alpha", 7, "ready").await.unwrap();
        assert!(f.issue_labels(&issue).await.unwrap().unwrap().is_empty());
        f.submit_review(
            "alpha",
            7,
            &head,
            ReviewVerdict::Approve,
            "reviewed",
            &Fence::none(),
        )
        .await
        .unwrap();
        let activity = f.review_activity("alpha", 7, true).await.unwrap();
        assert_eq!(activity.reviews.len(), 1);
    })
    .await;
}
