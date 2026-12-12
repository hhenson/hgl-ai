//! The Forgejo provider's landing (slice 3c): a stateful Forgejo whose Git is a local bare
//! repository, and a second local bare repository as the second host (FORGE-15). The
//! shared landing conformance cases (PC-1) run unchanged; the provider's own cases cover
//! the staging order, a race on one tip (PC-11), a stop between each step (PC-10), the
//! findings read at landing (FORGE-5) and the branch update. The cases that run a whole
//! landing (`gh land` / `gh merge-if-clean`) use live isolated JetStream and a GitHub that
//! fails every call (FORGE-13).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::*;
use crate::forge::forgejo::ForgejoForge;
use crate::forge::http::{Boxed, Method, Reply, Request, Transport};
#[cfg(feature = "integration-tests")]
use crate::forge::{
    BranchPull, BranchPulls, CommentRecord, HeadCommit, IssueSummary, OpenPull, OpenPullEvidence,
    PullIdentity,
};

const WEB: &str = "https://forge.example.test/forge";
const API: &str = "https://forge.example.test/forge/api/v1";
const TOKEN: &str = "tok-forgejo-lander";
const PROFILE: &str = "tok-forgejo-profile";
const OWNER_LOGIN: &str = "org-alpha";

// ---------------------------------------------------------------------------------------
// Git: the forge's repository and the second host's, both local and bare
// ---------------------------------------------------------------------------------------

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.test")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.test")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap()
        .status
        .success()
}

struct Repos {
    _root: tempfile::TempDir,
    work: PathBuf,
    forge: PathBuf,
    mirror: PathBuf,
    /// `main` before any landing.
    base: String,
}

impl Repos {
    /// `main` at one commit; pull requests 7 and 8 each change their own file on it.
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        let forge = root.path().join("forge.git");
        let mirror = root.path().join("second-host.git");
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join("a.txt"), "a\n").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-q", "-m", "base"]);
        let base = git(&work, &["rev-parse", "HEAD"]);
        git(root.path(), &["init", "-q", "--bare", "forge.git"]);
        git(
            &work,
            &[
                "push",
                "-q",
                forge.to_str().unwrap(),
                "main:refs/heads/main",
            ],
        );
        git(root.path(), &["init", "-q", "--bare", "second-host.git"]);
        git(
            &work,
            &[
                "push",
                "-q",
                mirror.to_str().unwrap(),
                "main:refs/heads/main",
            ],
        );
        let r = Self {
            _root: root,
            work,
            forge,
            mirror,
            base,
        };
        r.pull(7, "b.txt");
        r.pull(8, "c.txt");
        r
    }

    /// A commit on `main`'s base that adds `file`, as pull request `n`'s head.
    fn pull(&self, n: u64, file: &str) -> String {
        self.pull_with(n, file, &format!("{n}\n"))
    }

    /// As [`Self::pull`], `file` holding `text` (`file` may be in a directory).
    fn pull_with(&self, n: u64, file: &str, text: &str) -> String {
        self.pull_with_message(n, file, text, &format!("change {n}"))
    }

    /// As [`Self::pull_with`], with an explicit commit message.
    fn pull_with_message(&self, n: u64, file: &str, text: &str, message: &str) -> String {
        git(&self.work, &["checkout", "-q", "--detach", &self.base]);
        let at = self.work.join(file);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, text).unwrap();
        git(&self.work, &["add", "."]);
        git(&self.work, &["commit", "-q", "-m", message]);
        let head = git(&self.work, &["rev-parse", "HEAD"]);
        let spec = format!("{head}:refs/pull/{n}/head");
        git(
            &self.work,
            &["push", "-q", "-f", self.forge.to_str().unwrap(), &spec],
        );
        head
    }

    /// A new commit on pull request `n`'s head (a push after review).
    fn push_to_pull(&self, n: u64) -> String {
        let head = self
            .at(&self.forge, &format!("refs/pull/{n}/head"))
            .unwrap();
        git(
            &self.work,
            &["fetch", "-q", self.forge.to_str().unwrap(), &head],
        );
        git(&self.work, &["checkout", "-q", "--detach", &head]);
        std::fs::write(self.work.join(format!("late-{n}.txt")), "late\n").unwrap();
        git(&self.work, &["add", "."]);
        git(&self.work, &["commit", "-q", "-m", "late push"]);
        let new = git(&self.work, &["rev-parse", "HEAD"]);
        let spec = format!("{new}:refs/pull/{n}/head");
        git(
            &self.work,
            &["push", "-q", "-f", self.forge.to_str().unwrap(), &spec],
        );
        new
    }

    /// Another commit on the forge's `main` (someone else's landing).
    fn advance_main(&self) -> String {
        let main = self.at(&self.forge, "refs/heads/main").unwrap();
        git(
            &self.work,
            &["fetch", "-q", self.forge.to_str().unwrap(), &main],
        );
        git(&self.work, &["checkout", "-q", "--detach", &main]);
        std::fs::write(self.work.join("other.txt"), "other\n").unwrap();
        git(&self.work, &["add", "."]);
        git(&self.work, &["commit", "-q", "-m", "other landing"]);
        let new = git(&self.work, &["rev-parse", "HEAD"]);
        let spec = format!("{new}:refs/heads/main");
        git(
            &self.work,
            &["push", "-q", self.forge.to_str().unwrap(), &spec],
        );
        new
    }

    fn at(&self, repo: &Path, r: &str) -> Option<String> {
        let out = std::process::Command::new("git")
            .current_dir(repo)
            .args(["rev-parse", "--verify", "-q", &format!("{r}^{{commit}}")])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap().trim().to_owned())
    }

    fn head(&self, n: u64) -> String {
        self.at(&self.forge, &format!("refs/pull/{n}/head"))
            .unwrap()
    }

    fn main(&self) -> String {
        self.at(&self.forge, "refs/heads/main").unwrap()
    }

    fn mirror_main(&self) -> String {
        self.at(&self.mirror, "refs/heads/main").unwrap()
    }

    fn staged(&self, n: u64) -> Option<String> {
        self.at(&self.mirror, &format!("refs/landing/{n}"))
    }

    fn parents(&self, repo: &Path, c: &str) -> Vec<String> {
        git(repo, &["rev-list", "--parents", "-n", "1", c])
            .split_whitespace()
            .skip(1)
            .map(str::to_owned)
            .collect()
    }

    /// Commits `main` gained since `base`, first-parent: the landings made.
    fn landings(&self) -> usize {
        git(
            &self.forge,
            &[
                "rev-list",
                "--first-parent",
                "--count",
                &format!("{}..main", self.base),
            ],
        )
        .parse()
        .unwrap()
    }
}

// ---------------------------------------------------------------------------------------
// A stateful Forgejo over the forge's Git
// ---------------------------------------------------------------------------------------

type Hook = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Pull {
    merged: Option<String>,
    comments: Vec<Value>,
    body: Option<String>,
    branch: Option<String>,
}

struct State {
    owner: String,
    archived: bool,
    pulls: std::collections::BTreeMap<u64, Pull>,
    /// Review threads (Forgejo reviews with one code comment each) by pull request.
    reviews: Vec<(u64, Value, Value)>,
    /// The reviews list claims one more than it gives (a list cut short).
    reviews_short: bool,
    /// The repository read (the landing's admission, before each write) this many times.
    repo_reads: usize,
    on_repo_read: Vec<(usize, Hook)>,
    reviews_reads: usize,
    on_reviews_read: Vec<(usize, Hook)>,
    main_reads: usize,
    /// Run right after the `n`th read of `main` is answered.
    after_main_read: Vec<(usize, Hook)>,
    /// Marking merged fails (HTTP 500, nothing marked) this many more times.
    mark_fails: usize,
    marks: usize,
    updates: Vec<String>,
    next: u64,
}

struct Fake {
    repos: Arc<Repos>,
    state: Mutex<State>,
}

impl Fake {
    fn new(repos: Arc<Repos>, owner: &str) -> Arc<Self> {
        let mut pulls = std::collections::BTreeMap::new();
        pulls.insert(7, Pull::default());
        pulls.insert(8, Pull::default());
        Arc::new(Self {
            repos,
            state: Mutex::new(State {
                owner: owner.into(),
                archived: false,
                pulls,
                reviews: Vec::new(),
                reviews_short: false,
                repo_reads: 0,
                on_repo_read: Vec::new(),
                reviews_reads: 0,
                on_reviews_read: Vec::new(),
                main_reads: 0,
                after_main_read: Vec::new(),
                mark_fails: 0,
                marks: 0,
                updates: Vec::new(),
                next: 500,
            }),
        })
    }

    fn set(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.state.lock().unwrap());
    }

    /// Run `hook` when the repository has been read `n` times (before landing write `n`).
    fn on_repo_read(&self, n: usize, hook: impl FnOnce() + Send + 'static) {
        self.set(|s| s.on_repo_read.push((n, Box::new(hook))));
    }

    #[cfg(feature = "integration-tests")]
    fn on_reviews_read(&self, n: usize, hook: impl FnOnce() + Send + 'static) {
        self.set(|s| s.on_reviews_read.push((n, Box::new(hook))));
    }

    /// A review thread on pull request `n` by `login`: its first comment's ID.
    fn thread(&self, n: u64, login: &str) -> u64 {
        let head = self.repos.head(n);
        let mut id = 0;
        self.set(|s| {
            s.next += 2;
            let review = json!({"id": s.next, "comments_count": 1, "state": "COMMENT",
                "user": {"login": login}, "commit_id": head});
            let comment = json!({"id": s.next + 1, "path": "b.txt", "position": 1,
                "original_position": 0, "body": "Please change this.",
                "user": {"login": login}, "created_at": "2026-12-04T09:00:00Z",
                "original_commit_id": head, "commit_id": head});
            s.reviews.push((n, review, comment));
            id = s.next + 1;
        });
        id
    }

    fn merged(&self, n: u64) -> Option<String> {
        self.state.lock().unwrap().pulls[&n].merged.clone()
    }

    fn json(status: u16, v: Value) -> Reply {
        Reply {
            status,
            body: v.to_string(),
            ..Reply::default()
        }
    }

    fn page(items: Vec<Value>, total: usize) -> Reply {
        Reply::new(200, Value::Array(items).to_string())
            .with_header("x-total-count", total.to_string())
    }

    fn run_hooks(hooks: &mut Vec<(usize, Hook)>, count: usize) -> Vec<Hook> {
        let (due, rest): (Vec<_>, Vec<_>) = std::mem::take(hooks)
            .into_iter()
            .partition(|(n, _)| *n == count);
        *hooks = rest;
        due.into_iter().map(|(_, h)| h).collect()
    }

    fn pull_json(&self, s: &State, n: u64) -> Value {
        let head = self.repos.head(n);
        let main = self.repos.main();
        let merged = s.pulls[&n].merged.clone();
        let body = s.pulls[&n]
            .body
            .clone()
            .unwrap_or_else(|| "A change.".to_owned());
        let branch = s.pulls[&n]
            .branch
            .clone()
            .unwrap_or_else(|| format!("codex/q{n}"));
        json!({
            "number": n, "state": if merged.is_some() { "closed" } else { "open" },
            "merged": merged.is_some(), "mergeable": true, "draft": false,
            "merge_commit_sha": merged, "title": "A change", "body": body,
            "html_url": format!("{WEB}/{}/alpha/pulls/{n}", s.owner),
            "head": {"ref": branch, "sha": head,
                     "repo": {"full_name": format!("{}/alpha", s.owner)}},
            "base": {"ref": "main", "sha": main,
                     "repo": {"full_name": format!("{}/alpha", s.owner)}},
            "labels": [], "user": {"login": "hgl-bot"},
            "changed_files": 1, "additions": 1, "deletions": 0,
            "merged_at": merged.as_ref().map(|_| "2026-12-04T10:00:00Z"),
            "merge_base": self.repos.base,
        })
    }

    /// A commit as Forgejo gives it: its ID, commit message, and parents.
    fn commit_json(&self, sha: &str) -> Value {
        let parents = self.repos.parents(&self.repos.forge, sha);
        let msg = git(&self.repos.forge, &["log", "-1", "--format=%B", sha]);
        json!({
            "sha": sha,
            "commit": {"message": msg.trim_end_matches('\n')},
            "parents": parents.iter().map(|p| json!({"sha": p})).collect::<Vec<_>>(),
        })
    }

    fn read(&self, url: &str) -> Reply {
        let (path, query) = url.split_once('?').unwrap_or((url, ""));
        let q = |k: &str| {
            query
                .split('&')
                .find_map(|kv| kv.strip_prefix(&format!("{k}=")))
                .map(str::to_owned)
        };
        let r = format!("repos/{}/alpha", self.state.lock().unwrap().owner);
        if path == format!("{r}/pulls") {
            let s = self.state.lock().unwrap();
            let open: Vec<Value> = s
                .pulls
                .iter()
                .filter(|(_, p)| p.merged.is_none())
                .map(|(n, _)| self.pull_json(&s, *n))
                .collect();
            let len = open.len();
            return Self::page(open, len);
        }
        if path == format!("{r}/commits") {
            let (from, not) = (q("sha").unwrap(), q("not").unwrap());
            if !git_ok(
                &self.repos.forge,
                &["cat-file", "-e", &format!("{from}^{{commit}}")],
            ) || !git_ok(
                &self.repos.forge,
                &["cat-file", "-e", &format!("{not}^{{commit}}")],
            ) {
                return Self::json(404, json!({"message": "not found"}));
            }
            let list = git(&self.repos.forge, &["rev-list", &from, &format!("^{not}")]);
            let all: Vec<Value> = list
                .lines()
                .filter(|l| !l.is_empty())
                .map(|c| self.commit_json(c))
                .collect();
            let total = all.len();
            let limit: usize = q("limit").and_then(|l| l.parse().ok()).unwrap_or(50);
            return Self::page(all.into_iter().take(limit).collect(), total);
        }
        if let Some(sha) = path.strip_prefix(&format!("{r}/git/commits/")) {
            if !git_ok(
                &self.repos.forge,
                &["cat-file", "-e", &format!("{sha}^{{commit}}")],
            ) {
                return Self::json(404, json!({"message": "not found"}));
            }
            return Self::json(200, self.commit_json(sha));
        }
        if let Some(file) = path.strip_prefix(&format!("{r}/contents/")) {
            // As Forgejo's contents API: a file's blob id and base64 content.
            let spec = format!("{}:{file}", q("ref").unwrap());
            if !git_ok(&self.repos.forge, &["cat-file", "-e", &spec]) {
                return Self::json(404, json!({"message": "not found"}));
            }
            let content = std::process::Command::new("git")
                .current_dir(&self.repos.forge)
                .args(["cat-file", "blob", &spec])
                .output()
                .unwrap()
                .stdout;
            use base64::Engine as _;
            return Self::json(
                200,
                json!({"type": "file", "encoding": "base64",
                    "sha": git(&self.repos.forge, &["rev-parse", &spec]),
                    "content": base64::engine::general_purpose::STANDARD.encode(content)}),
            );
        }
        if path == r {
            let hooks = {
                let mut s = self.state.lock().unwrap();
                s.repo_reads += 1;
                let n = s.repo_reads;
                Self::run_hooks(&mut s.on_repo_read, n)
            };
            hooks.into_iter().for_each(|h| h());
            let s = self.state.lock().unwrap();
            return Self::json(200, json!({"full_name": r, "archived": s.archived}));
        }
        if path == format!("{r}/branches/main") {
            let reply = Self::json(
                200,
                json!({"name": "main", "commit": {"id": self.repos.main()}}),
            );
            let hooks = {
                let mut s = self.state.lock().unwrap();
                s.main_reads += 1;
                let n = s.main_reads;
                Self::run_hooks(&mut s.after_main_read, n)
            };
            hooks.into_iter().for_each(|h| h());
            return reply;
        }
        let rest = path
            .strip_prefix(&format!("{r}/pulls/"))
            .unwrap_or_default();
        let parts: Vec<&str> = rest.split('/').collect();
        let n: u64 = parts.first().and_then(|p| p.parse().ok()).unwrap_or(0);
        if n == 0 || !self.state.lock().unwrap().pulls.contains_key(&n) {
            if let Some(rest) = path.strip_prefix(&format!("{r}/issues/")) {
                let n: u64 = rest.split('/').next().unwrap().parse().unwrap();
                let s = self.state.lock().unwrap();
                let list = s
                    .pulls
                    .get(&n)
                    .map(|p| p.comments.clone())
                    .unwrap_or_default();
                let len = list.len();
                return Self::page(list, len);
            }
            return Self::json(599, json!({"unscripted": path}));
        }
        match parts.as_slice() {
            [_] => {
                let s = self.state.lock().unwrap();
                Self::json(200, self.pull_json(&s, n))
            }
            [_, "reviews"] => {
                let hooks = {
                    let mut s = self.state.lock().unwrap();
                    s.reviews_reads += 1;
                    let c = s.reviews_reads;
                    Self::run_hooks(&mut s.on_reviews_read, c)
                };
                hooks.into_iter().for_each(|h| h());
                let s = self.state.lock().unwrap();
                let list: Vec<Value> = s
                    .reviews
                    .iter()
                    .filter(|(p, _, _)| *p == n)
                    .map(|(_, r, _)| r.clone())
                    .collect();
                let total = list.len() + usize::from(s.reviews_short);
                Self::page(list, total)
            }
            [_, "reviews", id, "comments"] => {
                let s = self.state.lock().unwrap();
                let list: Vec<Value> = s
                    .reviews
                    .iter()
                    .filter(|(_, r, _)| {
                        r["id"].as_u64().map(|n| n.to_string()).as_deref() == Some(*id)
                    })
                    .map(|(_, _, c)| c.clone())
                    .collect();
                Self::json(200, Value::Array(list))
            }
            _ => Self::json(599, json!({"unscripted": path})),
        }
    }

    fn write(&self, method: Method, path: &str, body: Option<&Value>) -> Reply {
        let r = format!("repos/{}/alpha", self.state.lock().unwrap().owner);
        let rest = path.strip_prefix(&format!("{r}/")).unwrap_or_default();
        let parts: Vec<&str> = rest.split('/').collect();
        match (method, parts.as_slice()) {
            (Method::Post, ["pulls", n, "merge"]) => {
                let n: u64 = n.parse().unwrap();
                let body = body.unwrap();
                assert_eq!(body["Do"], "manually-merged");
                let id = body["MergeCommitID"].as_str().unwrap().to_owned();
                let mut s = self.state.lock().unwrap();
                if s.mark_fails > 0 {
                    s.mark_fails -= 1;
                    return Self::json(500, json!({"message": "internal"}));
                }
                // As Forgejo: the commit must be in the base branch.
                if !git_ok(
                    &self.repos.forge,
                    &["merge-base", "--is-ancestor", &id, "main"],
                ) {
                    return Self::json(405, json!({"message": "Wrong commit ID"}));
                }
                s.marks += 1;
                s.pulls.get_mut(&n).unwrap().merged = Some(id);
                Self::json(200, json!({}))
            }
            (Method::Post, ["pulls", n, "update"]) => {
                self.state.lock().unwrap().updates.push((*n).to_owned());
                Self::json(200, json!({}))
            }
            (Method::Post, ["issues", n, "comments"]) => {
                let n: u64 = n.parse().unwrap();
                let mut s = self.state.lock().unwrap();
                s.next += 1;
                let c = json!({"id": s.next, "body": body.unwrap()["body"],
                    "user": {"login": "hgl-bot"}, "created_at": "2026-12-04T10:00:01Z"});
                s.pulls.get_mut(&n).unwrap().comments.push(c.clone());
                Self::json(201, c)
            }
            _ => Self::json(599, json!({"unscripted": path})),
        }
    }
}

/// The URL relative to the API base, its query kept.
fn rel_query(url: &str) -> String {
    url.strip_prefix(&format!("{API}/"))
        .unwrap_or(url)
        .to_owned()
}

fn rel(url: &str) -> String {
    rel_query(url).split('?').next().unwrap().to_owned()
}

impl Transport for Fake {
    fn send<'a>(&'a self, request: Request<'a>) -> Boxed<'a, Result<Reply>> {
        Box::pin(async move {
            // Only the lander may acknowledge a merge, including on restart.
            // Every other request, including the read-back, uses the profile.
            let mark = request.method == Method::Post && request.url.ends_with("/merge");
            let expected = if mark { TOKEN } else { PROFILE };
            assert!(request.authorization == Some(format!("token {expected}").as_str()));
            Ok(match request.method {
                Method::Get => self.read(&rel_query(request.url)),
                method => self.write(method, &rel(request.url), request.body),
            })
        })
    }
}

struct Fx {
    repos: Arc<Repos>,
    fake: Arc<Fake>,
    owner: String,
    _dir: tempfile::TempDir,
    tok: PathBuf,
    profile: PathBuf,
}

impl Fx {
    fn new() -> Self {
        Self::owned(OWNER_LOGIN)
    }

    fn owned(owner: &str) -> Self {
        let repos = Arc::new(Repos::new());
        let dir = tempfile::tempdir().unwrap();
        let tok = write_secret_file(dir.path(), "lander.tok", TOKEN);
        let profile = write_secret_file(dir.path(), "profile.tok", PROFILE);
        Self {
            fake: Fake::new(repos.clone(), owner),
            repos,
            owner: owner.into(),
            _dir: dir,
            tok,
            profile,
        }
    }

    /// A lander's provider (a fresh process each call), staging on the second host.
    fn forge(&self) -> ForgejoForge<'static> {
        self.forge_with(true)
    }

    fn forge_with(&self, mirror: bool) -> ForgejoForge<'static> {
        let f = ForgejoForge::with_transport(
            self.fake.clone(),
            ResolvedRepo::new(
                "alpha",
                ForgeProvider::Forgejo,
                self.owner.clone(),
                WEB,
                API,
                self.repos.forge.display().to_string(),
            ),
            RoleCredential {
                role: Some("lander".into()),
                token_file: Some(self.profile.clone()),
                landing_token_file: Some(self.tok.clone()),
            },
        )
        .unwrap()
        .with_branch_prefix("codex/");
        if mirror {
            f.with_landing_mirror(&self.repos.mirror.display().to_string())
        } else {
            f
        }
    }

    fn target(&self, n: u64) -> LandingTarget {
        LandingTarget::from_full(&format!("{}/alpha", self.owner), n, &self.repos.head(n)).unwrap()
    }
}

async fn merge(f: &ForgejoForge<'_>, t: &LandingTarget, main: &str) -> Result<Merge> {
    let (sub, _) = f
        .merge_at_head(t, main, Guard::new(None, None), &NoLandingChecks)
        .await?;
    match sub.asked {
        Asked::Done(m) => Ok(m),
        other => panic!("a Forgejo landing is never left accepted: {other:?}"),
    }
}

/// The landing made, in order, and nothing else: the merge of exactly the base and head is
/// `main` on both hosts, the pull request shows it merged, and its staged ref is gone.
fn assert_landed_once(fx: &Fx, n: u64, base: &str) -> String {
    let main = fx.repos.main();
    assert_eq!(
        fx.repos.parents(&fx.repos.forge, &main),
        [base.to_owned(), fx.repos.head(n)]
    );
    assert_eq!(
        fx.repos.mirror_main(),
        main,
        "the second host's main follows"
    );
    assert_eq!(fx.fake.merged(n).as_deref(), Some(main.as_str()));
    assert_eq!(
        fx.repos.staged(n),
        None,
        "the staged ref is deleted once landed"
    );
    main
}

// ---------------------------------------------------------------------------------------
// Shared conformance cases, unchanged (PC-1, ruling B on #832: the landing half)
// ---------------------------------------------------------------------------------------

/// PC-1 end to end on Forgejo: a head pushed after the gate is refused at gate entry and at
/// landing, with nothing staged and `main` unmoved.
#[tokio::test]
async fn forgejo_conformance_pc1_moved_head_refused() {
    let fx = Fx::new();
    let target = fx.target(7);
    let moved = fx.repos.push_to_pull(7);
    let f = fx.forge();
    conformance::assert_pc1_moved_head_refused(&f, &f, &target, &fx.repos.base, &moved).await;
    assert_eq!(fx.repos.main(), fx.repos.base);
    assert_eq!(fx.repos.staged(7), None);
    assert_eq!(fx.fake.merged(7), None);
}

/// PC-1 end to end on Forgejo: a `main` that moved after the gate refuses the landing.
#[tokio::test]
async fn forgejo_conformance_pc1_moved_base_refused() {
    let fx = Fx::new();
    let target = fx.target(7);
    let gated = fx.repos.base.clone();
    let other = fx.repos.advance_main();
    conformance::assert_pc1_moved_base_refused(&fx.forge(), &target, &gated).await;
    assert_eq!(fx.repos.main(), other);
    assert_eq!(fx.repos.staged(7), None);
    assert_eq!(fx.fake.merged(7), None);
}

// ---------------------------------------------------------------------------------------
// The provider's landing
// ---------------------------------------------------------------------------------------

/// FORGE-15's order: staged on the second host, the forge's `main`, the second host's
/// `main`, the pull request marked merged; then the staged ref goes.
#[tokio::test]
async fn a_landing_is_staged_then_moves_both_mains_and_marks_the_pull_request() {
    let fx = Fx::new();
    let base = fx.repos.base.clone();
    // Before `main` moves (the second admission), the merge is on the second host.
    let repos = fx.repos.clone();
    let staged_before_main = Arc::new(Mutex::new(None));
    let seen = staged_before_main.clone();
    fx.fake.on_repo_read(2, move || {
        *seen.lock().unwrap() = Some((repos.staged(7), repos.main()));
    });
    let m = merge(&fx.forge(), &fx.target(7), &base).await.unwrap();
    assert_eq!(m, Merge::Merged { uuid: None });
    let landed = assert_landed_once(&fx, 7, &base);
    let (staged, main_then) = staged_before_main.lock().unwrap().clone().unwrap();
    assert_eq!(staged.as_deref(), Some(landed.as_str()));
    assert_eq!(main_then, base, "main moves only after the merge is staged");
    // The landed tree has both sides.
    assert!(git_ok(
        &fx.repos.forge,
        &["cat-file", "-e", &format!("{landed}:b.txt")]
    ));
    assert!(git_ok(
        &fx.repos.forge,
        &["cat-file", "-e", &format!("{landed}:a.txt")]
    ));
    // A second request for the landed head: the target is no longer open.
    let again = merge(&fx.forge(), &fx.target(7), &landed)
        .await
        .unwrap_err();
    assert!(again.to_string().contains(land_changed()), "{again}");
    assert_eq!(fx.repos.landings(), 1);
}

fn land_changed() -> &'static str {
    "changed after the gate"
}

/// No second host configured: nothing is landed off the host's own copy (FORGE-15).
#[tokio::test]
async fn without_a_second_host_nothing_lands() {
    let fx = Fx::new();
    let err = merge(&fx.forge_with(false), &fx.target(7), &fx.repos.base)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("second host"), "{err}");
    assert_eq!(fx.repos.main(), fx.repos.base);
}

/// A restored repository still archived refuses before anything is staged.
#[tokio::test]
async fn an_archived_repository_refuses_before_staging() {
    let fx = Fx::new();
    fx.fake.set(|s| s.archived = true);
    let err = merge(&fx.forge(), &fx.target(7), &fx.repos.base)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("archived"), "{err}");
    assert_eq!(fx.repos.staged(7), None);
    assert_eq!(fx.repos.main(), fx.repos.base);
}

/// PC-1 between the steps: a push to the head after the merge is staged and before `main`
/// moves refuses, and `main` stays at the base.
#[tokio::test]
async fn a_head_pushed_after_staging_refuses_before_main_moves() {
    let fx = Fx::new();
    let repos = fx.repos.clone();
    fx.fake.on_repo_read(2, move || {
        repos.push_to_pull(7);
    });
    let err = merge(&fx.forge(), &fx.target(7), &fx.repos.base)
        .await
        .unwrap_err();
    assert!(err.to_string().contains(land_changed()), "{err}");
    assert_eq!(fx.repos.main(), fx.repos.base);
    assert_eq!(fx.fake.merged(7), None);
}

/// PC-1 and PC-11 at the move: `main` moved by another lander between the last check and
/// the push is never overwritten; the lease refuses.
#[tokio::test]
async fn main_moved_at_the_push_is_never_overwritten() {
    let fx = Fx::new();
    let repos = fx.repos.clone();
    let other = Arc::new(Mutex::new(String::new()));
    let o = other.clone();
    // After the target is confirmed for the move (the PR read follows the admission).
    fx.fake.on_repo_read(2, move || {
        *o.lock().unwrap() = repos.advance_main();
    });
    let err = merge(&fx.forge(), &fx.target(7), &fx.repos.base)
        .await
        .unwrap_err();
    assert!(err.to_string().contains(land_changed()), "{err}");
    assert_eq!(fx.repos.main(), *other.lock().unwrap());
    assert_eq!(fx.fake.merged(7), None);
}

/// The exact base, not only a fast-forward: `main` moved to a commit the merge descends from
/// (here the pull request's own head, fast-forwarded by someone else) is still another base,
/// and the lease refuses where a plain push would accept.
#[tokio::test]
async fn main_moved_to_an_ancestor_of_the_merge_is_still_refused() {
    let fx = Fx::new();
    let repos = fx.repos.clone();
    let head = fx.repos.head(7);
    let h = head.clone();
    // Right after the last check of `main` (its second read), before the push.
    fx.fake.set(move |s| {
        s.after_main_read.push((
            2,
            Box::new(move || {
                let spec = format!("{h}:refs/heads/main");
                git(
                    &repos.work,
                    &["fetch", "-q", repos.forge.to_str().unwrap(), &h],
                );
                git(
                    &repos.work,
                    &["push", "-q", repos.forge.to_str().unwrap(), &spec],
                );
            }),
        ))
    });
    let err = merge(&fx.forge(), &fx.target(7), &fx.repos.base)
        .await
        .unwrap_err();
    assert!(err.to_string().contains(land_changed()), "{err}");
    assert_eq!(
        fx.repos.main(),
        head,
        "main is left where the other writer put it"
    );
    assert_eq!(fx.fake.merged(7), None);
}

/// PC-11: two landers on one tip, two pull requests based on it, at once: one moves `main`,
/// the other is refused, and nothing is lost or landed twice.
#[tokio::test]
async fn two_landers_race_one_tip_and_one_lands() {
    let fx = Fx::new();
    let base = fx.repos.base.clone();
    let (a, b) = (fx.forge(), fx.forge());
    let (ta, tb) = (fx.target(7), fx.target(8));
    let (ra, rb) = tokio::join!(merge(&a, &ta, &base), merge(&b, &tb, &base));
    let won: Vec<bool> = [&ra, &rb]
        .iter()
        .map(|r| matches!(r, Ok(Merge::Merged { .. })))
        .collect();
    assert_eq!(won.iter().filter(|w| **w).count(), 1, "{ra:?} {rb:?}");
    let (winner, loser) = if won[0] { (7, &rb) } else { (8, &ra) };
    assert!(
        loser
            .as_ref()
            .is_err_and(|e| e.to_string().contains(land_changed())),
        "{loser:?}"
    );
    assert_landed_once(&fx, winner, &base);
    assert_eq!(fx.repos.landings(), 1);
    assert_eq!(fx.fake.merged(15 - winner), None);
}

/// PC-10, stopped after the merge was staged and before `main` moved: the restart lands the
/// same staged merge once.
#[tokio::test]
async fn stopped_after_staging_the_restart_lands_the_staged_merge_once() {
    let fx = Fx::new();
    let base = fx.repos.base.clone();
    fx.fake.on_repo_read(2, {
        let fake = Arc::downgrade(&fx.fake);
        move || fake.upgrade().unwrap().set(|s| s.archived = true)
    });
    let err = merge(&fx.forge(), &fx.target(7), &base).await.unwrap_err();
    assert!(err.to_string().contains("archived"), "{err}");
    let staged = fx.repos.staged(7).expect("staged before the stop");
    assert_eq!(fx.repos.main(), base);
    fx.fake.set(|s| s.archived = false);
    merge(&fx.forge(), &fx.target(7), &base).await.unwrap();
    assert_eq!(assert_landed_once(&fx, 7, &base), staged);
}

/// PC-10, stopped after `main` moved, at each later step: the second host's `main`, then
/// the mark. The lander's next attempt finds its intent and the provider finishes it once:
/// the same merge, no second commit on `main`.
#[tokio::test]
async fn stopped_after_main_moved_the_landing_is_finished_once() {
    // Stopped before the second host's `main` (it is unreachable) and before the mark.
    for stop_at_mirror in [true, false] {
        let fx = Fx::new();
        let base = fx.repos.base.clone();
        // The second host cannot take its `main` (a ref lock held there), or the mark fails.
        let lock = fx.repos.mirror.join("refs/heads/main.lock");
        if stop_at_mirror {
            std::fs::write(&lock, "").unwrap();
        } else {
            fx.fake.set(|s| s.mark_fails = 1);
        }
        let err = merge(&fx.forge(), &fx.target(7), &base).await.unwrap_err();
        assert!(
            err.to_string().contains("landing it again finishes it"),
            "{err}"
        );
        let moved = fx.repos.main();
        assert_ne!(moved, base, "main moved before the stop");
        assert_eq!(fx.fake.merged(7), None);
        assert_eq!(
            fx.repos.mirror_main() == moved,
            !stop_at_mirror,
            "the second host's main"
        );
        // The restart: nothing pending for another head; this head's landing is finished.
        let _ = std::fs::remove_file(&lock);
        let other = fx.target(8);
        assert!(
            !fx.forge()
                .resume_landing(&other, Guard::new(None, None))
                .await
                .unwrap()
        );
        assert!(
            fx.forge()
                .resume_landing(&fx.target(7), Guard::new(None, None))
                .await
                .unwrap()
        );
        assert_eq!(assert_landed_once(&fx, 7, &base), moved);
        // Asked again: nothing pending.
        assert!(
            !fx.forge()
                .resume_landing(&fx.target(7), Guard::new(None, None))
                .await
                .unwrap()
        );
        assert_eq!(fx.repos.landings(), 1);
        assert_eq!(fx.fake.state.lock().unwrap().marks, 1);
    }
}

/// A `post-receive` hook on the second host that takes a push and then undoes it for the
/// refs matching `pattern`: Git's answer is success, and the host does not show the ref.
fn lying_second_host(repos: &Repos, pattern: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let hook = repos.mirror.join("hooks/post-receive");
    let script = format!(
        "#!/bin/sh\nwhile read old new ref; do\n  case \"$ref\" in\n    {pattern})\n      if [ \"$old\" = 0000000000000000000000000000000000000000 ]; then git update-ref -d \"$ref\"; else git update-ref \"$ref\" \"$old\"; fi;;\n  esac\ndone\n"
    );
    std::fs::write(&hook, script).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    hook
}

/// What a second-host failure's text must hold: the host named, no URL, no path, no user,
/// no credential and no Git output (PC-4).
fn assert_names_the_second_host_only(fx: &Fx, err: &Error) {
    let text = err.to_string();
    assert!(text.contains("second host"), "{text}");
    for leaked in [
        "://",
        "git push",
        "git ls-remote",
        "git fetch",
        TOKEN,
        &fx.repos.mirror.display().to_string(),
        &fx.repos.forge.display().to_string(),
        &fx.owner,
    ] {
        assert!(!text.contains(leaked), "{leaked:?} in {text}");
    }
}

/// hgl-ai#1225: the second host takes the push of the staged ref and does not show it. The
/// forge's `main` does not move and nothing is acknowledged. Without the read back, `git
/// push` answers success and `main` moves on a staged ref the second host does not hold.
#[tokio::test]
async fn a_staged_ref_the_second_host_does_not_show_stops_the_landing_before_main_moves() {
    let fx = Fx::new();
    let base = fx.repos.base.clone();
    lying_second_host(&fx.repos, "refs/landing/*");
    let err = merge(&fx.forge(), &fx.target(7), &base).await.unwrap_err();
    assert!(
        err.to_string()
            .contains("the second host did not take `refs/landing/7`; nothing moved"),
        "{err}"
    );
    assert_names_the_second_host_only(&fx, &err);
    assert_eq!(fx.repos.main(), base, "the forge's main did not move");
    assert_eq!(fx.repos.mirror_main(), base);
    assert_eq!(fx.fake.merged(7), None);
    assert_eq!(fx.repos.landings(), 0);
    // The second host back: the same landing finishes, once.
    std::fs::remove_file(fx.repos.mirror.join("hooks/post-receive")).unwrap();
    merge(&fx.forge(), &fx.target(7), &base).await.unwrap();
    assert_landed_once(&fx, 7, &base);
    assert_eq!(fx.repos.landings(), 1);
}

/// hgl-ai#1225: the second host fails after the forge's `main` moved, at its `main`: it
/// takes the push and does not show it, refuses it, or cannot be read. Nothing is
/// acknowledged ([`ForgejoForge::resume_landing`] has not finished), the text says `main`
/// moved and names the second host; with the host back the landing finishes once (PC-10).
#[tokio::test]
async fn a_second_host_failing_after_main_moved_names_it_and_the_restart_finishes_once() {
    for case in ["not shown", "refused", "unreadable"] {
        let fx = Fx::new();
        let base = fx.repos.base.clone();
        let mirror_gone = fx.repos.mirror.with_extension("away");
        let undo = match case {
            "not shown" => {
                lying_second_host(&fx.repos, "refs/heads/main");
                None
            }
            "refused" => {
                std::fs::write(fx.repos.mirror.join("refs/heads/main.lock"), "").unwrap();
                None
            }
            _ => {
                // Gone after the staged ref is on it, before the forge's `main` moves.
                let (from, to) = (fx.repos.mirror.clone(), mirror_gone.clone());
                fx.fake
                    .on_repo_read(2, move || std::fs::rename(from, to).unwrap());
                Some(())
            }
        };
        let err = merge(&fx.forge(), &fx.target(7), &base).await.unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("main moved to the staged merge"),
            "{case}: {text}"
        );
        assert!(
            text.contains("landing it again finishes it"),
            "{case}: {text}"
        );
        assert_names_the_second_host_only(&fx, &err);
        if undo.is_some() {
            std::fs::rename(&mirror_gone, &fx.repos.mirror).unwrap();
        }
        let moved = fx.repos.main();
        assert_ne!(moved, base, "{case}: the forge's main moved");
        assert_ne!(
            fx.repos.mirror_main(),
            moved,
            "{case}: the host has no main"
        );
        assert_eq!(fx.fake.merged(7), None, "{case}: nothing acknowledged");
        // The second host back: the same landing finishes once.
        let _ = std::fs::remove_file(fx.repos.mirror.join("hooks/post-receive"));
        let _ = std::fs::remove_file(fx.repos.mirror.join("refs/heads/main.lock"));
        assert!(
            fx.forge()
                .resume_landing(&fx.target(7), Guard::new(None, None))
                .await
                .unwrap(),
            "{case}"
        );
        assert_eq!(assert_landed_once(&fx, 7, &base), moved, "{case}");
        assert_eq!(fx.repos.landings(), 1, "{case}");
        assert_eq!(fx.fake.state.lock().unwrap().marks, 1, "{case}");
    }
}

/// The second host cannot be read before the landing starts: nothing moved, and it says so.
#[tokio::test]
async fn an_unreadable_second_host_before_staging_stops_with_nothing_moved() {
    let fx = Fx::new();
    let base = fx.repos.base.clone();
    std::fs::remove_dir_all(&fx.repos.mirror).unwrap();
    let err = merge(&fx.forge(), &fx.target(7), &base).await.unwrap_err();
    assert!(
        err.to_string()
            .contains("the second host could not be read for `refs/landing/7`; nothing moved"),
        "{err}"
    );
    assert_names_the_second_host_only(&fx, &err);
    assert_eq!(fx.repos.main(), base);
}

/// hgl-ai#1225: a resumed landing whose second host cannot be read names the host and the
/// step, not Git's `ls-remote failed`.
#[tokio::test]
async fn a_resumed_landing_with_an_unreadable_second_host_names_it() {
    let fx = Fx::new();
    std::fs::remove_dir_all(&fx.repos.mirror).unwrap();
    let err = fx
        .forge()
        .resume_landing(&fx.target(7), Guard::new(None, None))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains(
            "the second host could not be read for `refs/landing/7`; the landing is not finished"
        ),
        "{err}"
    );
    assert_names_the_second_host_only(&fx, &err);
    assert!(!err.to_string().contains("ls-remote"), "{err}");
}

/// The alert says the host failed, the step and whether `main` moved; one id for each
/// repository, pull request and head, whichever step failed; no URL (PC-4).
#[test]
fn the_second_host_alert_is_one_per_head_and_names_what_moved() {
    let route = crate::forge::AlertRoute::new(&settings(), "alpha");
    let head = "1F461FA77BBA922FE81383DF4C475FEB58B7C233";
    let (id, before) = route.second_host(
        7,
        head,
        "did not take `refs/landing/7`; nothing moved",
        Some(false),
    );
    let (again, after) =
        route.second_host(7, &head.to_lowercase(), "did not take `main`", Some(true));
    assert_eq!(id, again, "one alert whichever step failed");
    assert!(id.ends_with(&head.to_lowercase()), "{id}");
    assert!(before.contains("Alert: the second host failed"), "{before}");
    assert!(before.contains("main did not move"), "{before}");
    assert!(after.contains("main moved to the landing"), "{after}");
    let (_, unknown) = route.second_host(7, head, "could not be read", None);
    assert!(
        unknown.contains("whether the forge's main moved is not known"),
        "{unknown}"
    );
    for text in [&before, &after] {
        assert!(text.contains("nothing is acknowledged"), "{text}");
        assert!(!text.contains("://"), "{text}");
    }
    assert_ne!(id, route.second_host(8, head, "x", Some(false)).0);
    assert_ne!(
        id,
        route.second_host(7, &"2".repeat(40), "x", Some(false)).0
    );
}

/// Nothing staged, or a staged merge `main` does not hold: nothing to finish.
#[tokio::test]
async fn resume_finishes_only_a_merge_main_holds() {
    let fx = Fx::new();
    let t = fx.target(7);
    assert!(
        !fx.forge()
            .resume_landing(&t, Guard::new(None, None))
            .await
            .unwrap()
    );
    // Staged, then stopped before `main` moved.
    fx.fake.on_repo_read(2, {
        let fake = Arc::downgrade(&fx.fake);
        move || fake.upgrade().unwrap().set(|s| s.archived = true)
    });
    let _ = merge(&fx.forge(), &t, &fx.repos.base).await.unwrap_err();
    fx.fake.set(|s| s.archived = false);
    assert!(fx.repos.staged(7).is_some());
    assert!(
        !fx.forge()
            .resume_landing(&t, Guard::new(None, None))
            .await
            .unwrap()
    );
    assert_eq!(fx.repos.main(), fx.repos.base);
    assert_eq!(fx.fake.merged(7), None);
}

/// A head that conflicts with `main` is refused with nothing staged.
#[tokio::test]
async fn a_conflict_is_refused_with_nothing_staged() {
    let fx = Fx::new();
    // `main` and pull request 9 both write b.txt differently.
    git(
        &fx.repos.work,
        &["checkout", "-q", "--detach", &fx.repos.base],
    );
    std::fs::write(fx.repos.work.join("b.txt"), "main\n").unwrap();
    git(&fx.repos.work, &["add", "."]);
    git(&fx.repos.work, &["commit", "-q", "-m", "main b"]);
    let main = git(&fx.repos.work, &["rev-parse", "HEAD"]);
    let spec = format!("{main}:refs/heads/main");
    git(
        &fx.repos.work,
        &["push", "-q", fx.repos.forge.to_str().unwrap(), &spec],
    );
    let m = merge(&fx.forge(), &fx.target(7), &main).await.unwrap();
    assert!(
        matches!(m, Merge::Refused { ref why, .. } if why.contains("conflicts")),
        "{m:?}"
    );
    assert_eq!(fx.repos.staged(7), None);
    assert_eq!(fx.repos.main(), main);
}

/// The owner's changes-requested review refuses before anything is read from Git.
#[tokio::test]
async fn the_owners_requested_changes_refuse() {
    let fx = Fx::new();
    let head = fx.repos.head(7);
    fx.fake.set(|s| {
        s.reviews.push((
            7,
            json!({"id": 9, "comments_count": 0, "state": "REQUEST_CHANGES",
                   "user": {"login": OWNER_LOGIN}, "commit_id": head}),
            json!(null),
        ))
    });
    let m = merge(&fx.forge(), &fx.target(7), &fx.repos.base)
        .await
        .unwrap();
    assert!(
        matches!(m, Merge::Refused { ref why, .. } if why.contains("requested changes")),
        "{m:?}"
    );
    assert_eq!(fx.repos.staged(7), None);
}

/// FORGE-5 at landing: a finding opened after the gate's read refuses the merge, read from
/// the forge right before it; a thread list cut short refuses it too.
#[tokio::test]
async fn findings_are_read_from_the_forge_at_landing() {
    // Opened between the gate and the merge (no record of it on the hub yet).
    let fx = Fx::new();
    fx.fake.thread(7, "r5");
    let base = fx.repos.base.clone();
    let (sub, _) = merge::approved_request(&fx.forge(), &fx.target(7), &base, None, None, None, "")
        .await
        .unwrap();
    assert!(
        matches!(&sub.asked, Asked::Done(Merge::Refused { why, .. }) if why.contains("unresolved review finding")),
        "{sub:?}"
    );
    assert_eq!(fx.repos.staged(7), None);
    assert_eq!(fx.repos.main(), base);

    // Cut short: an error, nothing landed.
    let fx = Fx::new();
    fx.fake.set(|s| s.reviews_short = true);
    let err = merge::approved_request(
        &fx.forge(),
        &fx.target(7),
        &fx.repos.base,
        None,
        None,
        None,
        "",
    )
    .await
    .unwrap_err();
    // The reviews list is read first for the owner's word, then for the threads: either
    // read refuses.
    assert!(err.to_string().contains("review"), "{err}");
    assert_eq!(fx.repos.main(), fx.repos.base);
    assert_eq!(fx.repos.staged(7), None);

    // None open: it lands.
    let fx = Fx::new();
    let (sub, _) = merge::approved_request(
        &fx.forge(),
        &fx.target(7),
        &fx.repos.base,
        None,
        None,
        None,
        "",
    )
    .await
    .unwrap();
    assert_eq!(sub.asked, Asked::Done(Merge::Merged { uuid: None }));
    assert_landed_once(&fx, 7, &fx.repos.base);
}

/// The branch update is asked at the expected head only.
#[tokio::test]
async fn the_branch_update_is_asked_at_the_expected_head_only() {
    let fx = Fx::new();
    let head = fx.repos.head(7);
    fx.forge().update_branch("alpha", 7, &head).await.unwrap();
    assert_eq!(fx.fake.state.lock().unwrap().updates, ["7"]);
    let err = fx
        .forge()
        .update_branch("alpha", 7, &"9".repeat(40))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("moved"), "{err}");
    assert_eq!(fx.fake.state.lock().unwrap().updates.len(), 1);
}

/// The lander's credential never appears in an error (PC-4).
#[tokio::test]
async fn landing_errors_carry_no_credential() {
    let fx = Fx::new();
    fx.fake.set(|s| s.archived = true);
    let err = merge(&fx.forge(), &fx.target(7), &fx.repos.base)
        .await
        .unwrap_err();
    assert!(!err.to_string().contains(TOKEN));
    let no_cred = ForgejoForge::with_transport(
        fx.fake.clone(),
        fx.forge().resolved().clone(),
        RoleCredential {
            token_file: Some(fx.profile.clone()),
            ..RoleCredential::default()
        },
    )
    .unwrap()
    .with_landing_mirror(&fx.repos.mirror.display().to_string());
    let err = merge(&no_cred, &fx.target(7), &fx.repos.base)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Auth(_)), "{err}");
    assert_eq!(fx.repos.main(), fx.repos.base);
}

// ---------------------------------------------------------------------------------------
// Whole landings (live isolated JetStream), GitHub failing every call (FORGE-13)
// ---------------------------------------------------------------------------------------

/// The landing entries and the pull request, thread and comment reads by the Forgejo
/// provider; the gate's other evidence (covered against Forgejo by the 3a conformance cases)
/// by the stub.
#[cfg(feature = "integration-tests")]
struct Split<'a> {
    real: ForgejoForge<'a>,
    stub: StubForge,
}

#[cfg(feature = "integration-tests")]
impl Forge for Split<'_> {
    fn git_read_token(&self) -> Option<&str> {
        self.real.git_read_token()
    }
    fn commit_url(&self, repo: &str, head: &str) -> String {
        self.real.commit_url(repo, head)
    }
    fn check_url(&self, repo: &str, head: &str, check: &CheckRun) -> String {
        self.real.check_url(repo, head, check)
    }
    fn pr_files_url(&self, repo: &str, number: u64) -> String {
        self.real.pr_files_url(repo, number)
    }
    async fn fetch_pr(&self, repo: &str, number: u64) -> Result<PullRequest> {
        self.real.fetch_pr(repo, number).await
    }
    async fn pull_times(&self, repo: &str, number: u64) -> Result<crate::forge::PullTimes> {
        self.real.pull_times(repo, number).await
    }
    async fn main_head(&self, repo: &str) -> Result<String> {
        self.real.main_head(repo).await
    }
    async fn main_head_if_present(&self, repo: &str) -> Result<Option<String>> {
        self.real.main_head_if_present(repo).await
    }
    async fn landing_main_head(&self, repo: &str) -> Result<String> {
        self.real.landing_main_head(repo).await
    }
    async fn commit_parents(&self, repo: &str, sha: &str) -> Result<Vec<String>> {
        self.stub.commit_parents(repo, sha).await
    }
    async fn commit_meta(&self, repo: &str, sha: &str) -> Result<Option<CommitMeta>> {
        self.stub.commit_meta(repo, sha).await
    }
    async fn commits_behind(&self, repo: &str, head: &str, base: &str) -> Result<u64> {
        self.stub.commits_behind(repo, head, base).await
    }
    async fn landing_commit_messages(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Option<Vec<(String, String)>>> {
        self.real.landing_commit_messages(repo, base, head).await
    }
    async fn compare_files(&self, repo: &str, base: &str, head: &str) -> Result<Vec<String>> {
        self.stub.compare_files(repo, base, head).await
    }
    async fn compare_changes(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<Vec<ChangedPath>> {
        self.stub.compare_changes(repo, base, head).await
    }
    async fn pull_diff_stats(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> Result<Vec<DiffFileStat>> {
        self.stub.pull_diff_stats(repo, number, base, head).await
    }
    async fn pull_patches(
        &self,
        repo: &str,
        number: u64,
        base: &str,
        head: &str,
    ) -> Result<Vec<crate::forge::FilePatch>> {
        self.real.pull_patches(repo, number, base, head).await
    }
    async fn pr_files(&self, repo: &str, number: u64) -> Result<Vec<PrFile>> {
        self.stub.pr_files(repo, number).await
    }
    async fn pr_diff(&self, repo: &str, number: u64) -> Result<String> {
        self.stub.pr_diff(repo, number).await
    }
    async fn open_pr_heads(&self, repo: &str) -> Result<Vec<OpenPrHead>> {
        self.stub.open_pr_heads(repo).await
    }
    async fn unlanded_commits(
        &self,
        repo: &str,
        base: &str,
        head: &str,
    ) -> Result<std::collections::BTreeSet<String>> {
        self.stub.unlanded_commits(repo, base, head).await
    }
    async fn is_ancestor(&self, repo: &str, ancestor: &str, descendant: &str) -> Result<bool> {
        self.stub.is_ancestor(repo, ancestor, descendant).await
    }
    async fn review_threads(&self, repo: &str, number: u64) -> Result<Vec<ReviewThread>> {
        self.real.review_threads(repo, number).await
    }
    async fn commit_checks(&self, repo: &str, head: &str) -> Result<Vec<CheckRun>> {
        self.stub.commit_checks(repo, head).await
    }
    async fn closing_issues(&self, repo: &str, number: u64) -> Result<Vec<IssueRef>> {
        self.stub.closing_issues(repo, number).await
    }
    async fn verified_closing_issues(&self, repo: &str, number: u64) -> Result<Vec<IssueRef>> {
        self.stub.verified_closing_issues(repo, number).await
    }
    async fn issue_labels(&self, issue: &IssueRef) -> Result<Option<Vec<String>>> {
        self.stub.issue_labels(issue).await
    }
    async fn tier_issue(&self, issue: &IssueRef) -> Result<Option<TierIssue>> {
        self.stub.tier_issue(issue).await
    }
    async fn label_history(&self, issue: &IssueRef, label: &str) -> Result<Vec<LabelHistoryEntry>> {
        self.stub.label_history(issue, label).await
    }
    async fn tier_pull(&self, repo: &str, number: u64) -> Result<TierPullSnapshot> {
        self.stub.tier_pull(repo, number).await
    }
    async fn is_version_only_bump(
        &self,
        repo: &str,
        base: &str,
        head: &str,
        branch: &str,
    ) -> Result<bool> {
        self.stub
            .is_version_only_bump(repo, base, head, branch)
            .await
    }
    async fn is_closed_issue(&self, repo: &str, number: u64) -> Result<bool> {
        self.stub.is_closed_issue(repo, number).await
    }
    async fn issue_comments(&self, repo: &str, number: u64) -> Result<Vec<Comment>> {
        self.real.issue_comments(repo, number).await
    }
    async fn review_activity(
        &self,
        repo: &str,
        number: u64,
        reviews: bool,
    ) -> Result<forge::ReviewActivity> {
        self.real.review_activity(repo, number, reviews).await
    }
    async fn post_comment(&self, repo: &str, number: u64, body: &str) -> Result<()> {
        self.real.post_comment(repo, number, body).await
    }
    async fn update_branch(&self, repo: &str, number: u64, expected_head: &str) -> Result<()> {
        self.real.update_branch(repo, number, expected_head).await
    }
    async fn latest_owner_review(&self, target: &LandingTarget) -> Result<Option<PullReview>> {
        self.real.latest_owner_review(target).await
    }
    async fn landing_pull(&self, target: &LandingTarget) -> Result<LandingPullSnapshot> {
        self.real.landing_pull(target).await
    }
    async fn landing_merge_ready(
        &self,
        repo: &str,
        pr: &PullRequest,
        main: &str,
        head: &str,
    ) -> Result<bool> {
        self.real.landing_merge_ready(repo, pr, main, head).await
    }
    async fn merge_at_head<C: LandingChecks>(
        &self,
        target: &LandingTarget,
        main: &str,
        guard: Guard<'_>,
        checks: &C,
    ) -> Result<(Submission, LandingAttempt)> {
        self.real.merge_at_head(target, main, guard, checks).await
    }
    async fn finish_landing(
        &self,
        target: &LandingTarget,
        guard: Guard<'_>,
        attempt: LandingAttempt,
        result: &Merge,
    ) -> Result<()> {
        self.real
            .finish_landing(target, guard, attempt, result)
            .await
    }
    async fn poll_merge(&self, repo: &str, number: u64, request_id: &str) -> Result<MergePoll> {
        self.real.poll_merge(repo, number, request_id).await
    }
    async fn resume_landing(&self, target: &LandingTarget, guard: Guard<'_>) -> Result<bool> {
        self.real.resume_landing(target, guard).await
    }
    async fn open_pull_evidence(&self, repo: &str) -> Result<Vec<OpenPullEvidence>> {
        self.real.open_pull_evidence(repo).await
    }
    async fn head_commit(&self, repo: &str, sha: &str) -> Result<Option<HeadCommit>> {
        self.real.head_commit(repo, sha).await
    }
    async fn issue(&self, repo: &str, number: u64) -> Result<Option<IssueSummary>> {
        self.real.issue(repo, number).await
    }
    async fn branch_pulls(
        &self,
        repo: &str,
        branch: &str,
        which: BranchPulls,
    ) -> Result<Vec<BranchPull>> {
        self.real.branch_pulls(repo, branch, which).await
    }
    async fn open_pulls(&self, repo: &str) -> Result<Vec<OpenPull>> {
        self.real.open_pulls(repo).await
    }
    async fn comment_records(&self, repo: &str, number: u64) -> Result<Vec<CommentRecord>> {
        self.real.comment_records(repo, number).await
    }
    async fn pull_identity(&self, repo: &str, number: u64) -> Result<PullIdentity> {
        self.real.pull_identity(repo, number).await
    }
    async fn merged_pulls_holding(
        &self,
        repo: &str,
        sha: &str,
    ) -> Result<Vec<crate::forge::MergedPull>> {
        self.real.merged_pulls_holding(repo, sha).await
    }
    async fn gitlink(&self, repo: &str, path: &str, rev: &str) -> Result<Option<String>> {
        self.real.gitlink(repo, path, rev).await
    }
    async fn config_main_head(&self, repo: &str) -> Result<String> {
        self.real.config_main_head(repo).await
    }
    async fn config_commit_parents(&self, repo: &str, sha: &str) -> Result<Vec<String>> {
        self.real.config_commit_parents(repo, sha).await
    }
    async fn file_at(&self, repo: &str, path: &str, rev: &str) -> Result<Option<forge::RepoFile>> {
        self.real.file_at(repo, path, rev).await
    }
    async fn moved_past(&self, repo: &str, merge: &str, tip: &str) -> Result<bool> {
        self.real.moved_past(repo, merge, tip).await
    }
    async fn inline_comments(&self, repo: &str, number: u64) -> Result<Vec<forge::InlineComment>> {
        self.real.inline_comments(repo, number).await
    }
}

#[cfg(feature = "integration-tests")]
fn split(fx: &Fx) -> Split<'static> {
    split_over(fx, fx.forge())
}

/// The split over `real`, the lander's Forgejo provider as built for this test.
#[cfg(feature = "integration-tests")]
fn split_over<'a>(fx: &Fx, real: ForgejoForge<'a>) -> Split<'a> {
    let stub = StubForge::ready();
    let head = fx.repos.head(7);
    *stub.pr_res.lock().unwrap() = Ok(StubForge::open_pr(7, &head));
    *stub.main.lock().unwrap() = fx.repos.base.clone();
    *stub.commit_parents.lock().unwrap() = Ok(vec![fx.repos.base.clone()]);
    *stub.commit_meta.lock().unwrap() = Ok(Some(CommitMeta {
        sha: head.clone(),
        tree: None,
        parents: vec![fx.repos.base.clone()],
    }));
    Split { real, stub }
}

#[cfg(feature = "integration-tests")]
fn land_opts() -> LandOpts {
    LandOpts {
        timeout: Duration::from_secs(10),
        interval: Duration::from_millis(10),
        sync_pins: false,
        notify: false,
        comment: true,
        ..LandOpts::default()
    }
}

/// `landed.log`'s lines for `alpha #n`.
#[cfg(feature = "integration-tests")]
async fn logged(bus: &Bus, n: u64) -> Vec<String> {
    bus.state_get(crate::state::KEY_LANDED)
        .await
        .unwrap()
        .map(|e| progress::log_merges_of(&e.value, "alpha", n))
        .unwrap_or_default()
}

/// FORGE-13 and PC-10 on live JetStream: with every GitHub call failing, a change lands
/// through the Forgejo provider; a landing stopped after `main` moved (the mark refused) is
/// finished by the next `gh merge-if-clean` and acknowledged in `landed.log` once. The
/// change's build recipe is activated from the Forgejo repository (#926).
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_change_lands_through_forgejo_with_github_failing_and_a_stopped_landing_finishes_once() {
    let Some(h) = crate::live_tests::hub() else {
        return;
    };
    let bus: Bus = crate::live_tests::bus(&h).await;
    let mut s = without_receipts(settings(), &["alpha"]);
    s.repos = vec!["alpha".into()];
    s.pins.clear();
    let fx = Fx::owned(&s.owner);
    // The change carries its repository's build recipe.
    let recipe = "repo = 'alpha'\n[[step]]\nname = 'test'\nrun = 'true'\n";
    fx.repos.pull_with(7, "recipes/alpha.toml", recipe);
    // Every GitHub call fails.
    let no_github = FakeGh::default().fail("api", "gh: connection refused");
    let base = fx.repos.base.clone();
    let head = fx.repos.head(7);
    // The first attempt stops after `main` moved: the mark is refused.
    fx.fake.set(|st| st.mark_fails = 1);
    let lock = LandLock::acquire(&bus, "alpha", "forgejo-land", Duration::from_secs(10))
        .await
        .unwrap();
    let attempt = || async {
        land::merge_locked_with_forge(
            &split(&fx),
            &no_github,
            &s,
            &bus,
            "alpha",
            7,
            &head,
            &land_opts(),
            &lock,
        )
        .await
    };
    let err = attempt().await.expect_err("stopped after main moved");
    assert!(
        err.to_string().contains("landing it again finishes it"),
        "{err}"
    );
    let moved = fx.repos.main();
    assert_ne!(moved, base);
    assert!(logged(&bus, 7).await.is_empty(), "nothing acknowledged yet");
    let kept = progress::read(&bus, "alpha", 7)
        .await
        .unwrap()
        .expect("the intent stays");
    assert_eq!(kept.head, head);
    assert!(no_github.calls().is_empty(), "{:?}", no_github.calls());

    // The restart: finished from the intent, acknowledged once, no second merge.
    let second = attempt().await.unwrap();
    assert_eq!(assert_landed_once(&fx, 7, &base), moved);
    assert_eq!(logged(&bus, 7).await, std::slice::from_ref(&moved));
    let main_record = bus
        .state_get(crate::state::KEY_MAIN)
        .await
        .unwrap()
        .unwrap();
    assert!(main_record.value.contains(&moved), "{}", main_record.value);
    // #926: the repository configuration step finished from Forgejo; GitHub was never asked.
    assert_eq!(
        second.outcome.kind(),
        Kind::Resumed,
        "{}",
        second.outcome.line
    );
    let active = bus.build_get("recipe.alpha").await.unwrap().unwrap();
    assert_eq!(active.value, recipe.as_bytes());
    assert!(
        second.after.contains(&format!(
            "Imported recipe.alpha revision {}.",
            active.revision
        )),
        "{:?}",
        second.after
    );
    assert!(no_github.calls().is_empty(), "{:?}", no_github.calls());
    // Once more: still one landing, one line.
    let _ = attempt().await;
    assert_eq!(logged(&bus, 7).await, [moved]);
    assert_eq!(fx.repos.landings(), 1);
    assert_eq!(fx.fake.state.lock().unwrap().marks, 1);
    lock.release().await;
}

/// FORGE-5 on live JetStream: a thread the owner opens after a clean receipt blocks the
/// landing although the hub holds no record of it yet (the forge is read, not a mirror);
/// a thread list cut short refuses it.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn an_owner_thread_without_a_record_blocks_the_landing() {
    let Some(h) = crate::live_tests::hub() else {
        return;
    };
    let bus: Bus = crate::live_tests::bus(&h).await;
    let s = without_receipts(settings(), &["alpha"]);
    let no_github = FakeGh::default();
    for short in [false, true] {
        let fx = Fx::owned(&s.owner);
        let head = fx.repos.head(7);
        if short {
            fx.fake.set(|st| st.reviews_short = true);
        } else {
            let owner = s.owner.clone();
            fx.fake.thread(7, &owner);
        }
        let lock = LandLock::acquire(&bus, "alpha", "forgejo-land", Duration::from_secs(10))
            .await
            .unwrap();
        let out = land::merge_locked_with_forge(
            &split(&fx),
            &no_github,
            &s,
            &bus,
            "alpha",
            7,
            &head,
            &land_opts(),
            &lock,
        )
        .await;
        lock.release().await;
        match out {
            Ok(l) => {
                assert!(!short);
                assert!(!l.outcome.is_landed(), "{}", l.outcome.line);
                assert!(
                    l.outcome.line.contains("unresolved 1"),
                    "{}",
                    l.outcome.line
                );
            }
            Err(e) => {
                assert!(short, "{e}");
                assert!(e.to_string().contains("review threads"), "{e}");
            }
        }
        assert_eq!(fx.repos.main(), fx.repos.base);
        assert_eq!(fx.repos.staged(7), None);
        assert!(logged(&bus, 7).await.is_empty());
        // Opened between the gate's read and the merge: refused at landing.
        if !short {
            let fx = Fx::owned(&s.owner);
            let head = fx.repos.head(7);
            let (fake, owner) = (Arc::downgrade(&fx.fake), s.owner.clone());
            fx.fake.on_reviews_read(1, move || {
                fake.upgrade().unwrap().thread(7, &owner);
            });
            let lock = LandLock::acquire(&bus, "alpha", "forgejo-land", Duration::from_secs(10))
                .await
                .unwrap();
            let l = land::merge_locked_with_forge(
                &split(&fx),
                &no_github,
                &s,
                &bus,
                "alpha",
                7,
                &head,
                &land_opts(),
                &lock,
            )
            .await
            .unwrap();
            lock.release().await;
            assert!(!l.outcome.is_landed(), "{}", l.outcome.line);
            assert_eq!(fx.repos.main(), fx.repos.base);
            assert_eq!(fx.repos.staged(7), None);
        }
    }
    assert!(no_github.calls().is_empty());
}

/// PC-1 in the last window (r15 P2 on #931): the head pushed after the final check and
/// before `main` moved. The reviewed head lands on both hosts, the pull request is not marked
/// merged, and the answer says so and is not retried.
#[tokio::test]
async fn a_head_pushed_in_the_last_window_is_reported_and_left_open() {
    let fx = Fx::new();
    let base = fx.repos.base.clone();
    let reviewed = fx.repos.head(7);
    let repos = fx.repos.clone();
    let pushed = Arc::new(Mutex::new(String::new()));
    let p = pushed.clone();
    // Right after the last check of `main` (its second read), before the push.
    fx.fake.set(move |s| {
        s.after_main_read.push((
            2,
            Box::new(move || *p.lock().unwrap() = repos.push_to_pull(7)),
        ))
    });
    let target = LandingTarget::from_full(&format!("{OWNER_LOGIN}/alpha"), 7, &reviewed).unwrap();
    let err = merge(&fx.forge(), &target, &base)
        .await
        .unwrap_err()
        .to_string();
    let now = pushed.lock().unwrap().clone();
    assert!(
        err.contains("pushed to") && err.contains(crate::short(&now)),
        "{err}"
    );
    assert!(err.contains("needs its own review"), "{err}");
    assert!(!err.contains("again"), "not a retry: {err}");
    let main = fx.repos.main();
    assert_eq!(fx.repos.parents(&fx.repos.forge, &main), [base, reviewed]);
    assert_eq!(fx.repos.mirror_main(), main);
    assert_eq!(fx.repos.staged(7), None);
    assert_eq!(
        fx.fake.merged(7),
        None,
        "never marked merged at the new head"
    );
    // Nothing for a restart to finish: the pull request is at another head.
    assert!(
        !fx.forge()
            .resume_landing(&target, Guard::new(None, None))
            .await
            .unwrap()
    );
    assert_eq!(fx.repos.landings(), 1);
}

/// r15 P1 on #931: the landing's adapter keeps FORGE-5's records in the hub.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn the_landing_adapter_keeps_finding_records_in_the_hub() {
    let Some(h) = crate::live_tests::hub() else {
        return;
    };
    let bus: Bus = crate::live_tests::bus(&h).await;
    let mut s = without_receipts(settings(), &["alpha"]);
    let owner = s.owner.clone();
    s.resolved_repos.insert(
        "alpha".into(),
        ResolvedRepo::new(
            "alpha",
            ForgeProvider::Forgejo,
            owner.clone(),
            WEB,
            API,
            format!("{WEB}/{owner}/alpha.git"),
        ),
    );
    let gh = FakeGh::default();
    let with = land::landing_forge(&gh, &s, "alpha", Some(&bus)).unwrap();
    assert!(matches!(&with, forge::Adapter::Forgejo(f) if f.keeps_findings()));
    let without = land::landing_forge(&gh, &s, "alpha", None).unwrap();
    assert!(matches!(&without, forge::Adapter::Forgejo(f) if !f.keeps_findings()));
}

/// r15 P1 on #931, live JetStream: an owner's thread whose hub record covers its newest
/// comment does not block (the gate's read and the read at landing); the same thread
/// without the hub does.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_thread_its_record_resolved_does_not_block_the_landing() {
    let Some(h) = crate::live_tests::hub() else {
        return;
    };
    let bus: Bus = crate::live_tests::bus(&h).await;
    let mut s = without_receipts(settings(), &["alpha"]);
    s.repos = vec!["alpha".into()];
    s.pins.clear();
    let no_github = FakeGh::default().fail("api", "gh: connection refused");
    let fx = Fx::owned(&s.owner);
    let head = fx.repos.head(7);
    let owner = s.owner.clone();
    let comment = fx.fake.thread(7, &owner);
    let key = crate::forge::forgejo::findings::ThreadKey {
        forge: API.into(),
        repo: format!("{owner}/alpha"),
        pr: 7,
        thread: comment,
    };
    let mut record = key.open();
    record.resolved = Some(crate::forge::forgejo::findings::Resolved {
        head: head.clone(),
        covered: comment,
    });
    assert!(
        crate::forge::forgejo::findings::FindingStore::create(
            &bus,
            &key.key(),
            &serde_json::to_string(&record).unwrap()
        )
        .await
        .unwrap()
    );
    let lock = LandLock::acquire(&bus, "alpha", "forgejo-land", Duration::from_secs(10))
        .await
        .unwrap();
    // Without the hub the thread reads open and blocks.
    let blocked = land::merge_locked_with_forge(
        &split(&fx),
        &no_github,
        &s,
        &bus,
        "alpha",
        7,
        &head,
        &land_opts(),
        &lock,
    )
    .await
    .unwrap();
    assert!(
        blocked.outcome.line.contains("unresolved 1"),
        "{}",
        blocked.outcome.line
    );
    assert_eq!(fx.repos.main(), fx.repos.base);
    // With it, the resolution counts: it lands.
    let landed = land::merge_locked_with_forge(
        &split_over(&fx, fx.forge().with_findings(&bus)),
        &no_github,
        &s,
        &bus,
        "alpha",
        7,
        &head,
        &land_opts(),
        &lock,
    )
    .await
    .unwrap();
    lock.release().await;
    assert!(
        !landed.outcome.line.contains("unresolved 1"),
        "{}",
        landed.outcome.line
    );
    assert_landed_once(&fx, 7, &fx.repos.base);
    assert_eq!(logged(&bus, 7).await.len(), 1);
}

/// hgl-ai#1225 on live JetStream: a second host that fails after `main` moved is told to the
/// controller once, however many attempts stop there; nothing is acknowledged; with the host
/// back the landing finishes once.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn a_second_host_failure_alerts_the_controller_once_across_attempts() {
    let Some(h) = crate::live_tests::hub() else {
        return;
    };
    let bus: Bus = crate::live_tests::bus(&h).await;
    let s = settings();
    let fx = Fx::owned(&s.owner);
    let base = fx.repos.base.clone();
    let target = fx.target(7);
    let guard = Guard::new(Some(&bus), None);
    let f = fx
        .forge()
        .with_landing_alert(crate::forge::AlertRoute::new(&s, "alpha"));
    let lock = fx.repos.mirror.join("refs/heads/main.lock");
    std::fs::write(&lock, "").unwrap();
    // The first attempt moves the forge's `main` and stops at the second host's.
    let err = f
        .merge_at_head(&target, &base, guard, &NoLandingChecks)
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(err.to_string().contains("main moved"), "{err}");
    // The next attempts are the lander's resume, which stops there again.
    for _ in 0..2 {
        let err = f.resume_landing(&target, guard).await.unwrap_err();
        assert!(err.to_string().contains("second host"), "{err}");
    }
    let alerts: Vec<_> = bus
        .peek(&s.controller, 10, Duration::ZERO)
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.note.body.contains("Alert: the second host failed"))
        .collect();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    let note = &alerts[0].note;
    assert!(
        note.body
            .starts_with(&format!("[{}] Alert:", s.controller_runtime)),
        "{}",
        note.body
    );
    assert!(
        note.body.contains("main moved to the landing"),
        "{}",
        note.body
    );
    assert!(
        note.body.contains("nothing is acknowledged"),
        "{}",
        note.body
    );
    assert!(!note.body.contains("://"), "{}", note.body);
    assert_eq!(note.head.as_deref(), Some(target.head.as_str()));
    assert_eq!(fx.fake.merged(7), None, "nothing acknowledged");
    // The host back: the same landing finishes once.
    std::fs::remove_file(&lock).unwrap();
    assert!(f.resume_landing(&target, guard).await.unwrap());
    assert_landed_once(&fx, 7, &base);
}

/// hgl-ai#1380: refuse merges whose PR body has negated or undeclared closing keywords
/// (including cross-repo references and the hgl-compiler#1364/#1039 evidence), while
/// preserving declared task closures (`Closes #N` for its task or `Closes-task:`).
#[tokio::test]
async fn pr_body_closing_keywords_guard_land_at_head() {
    for (branch, body, expected_quote) in [
        (None, "does not close #1039", "\"does not close #1039\""),
        (None, "does not close #7", "\"does not close #7\""),
        (
            Some("codex/q1039-type-calls-without-speculative-re"),
            "Implements **#1039 F1 step 1 only**. This is the first Chain A change; it does not close #1039 and deliberately leaves callback memoization unchanged.",
            "\"it does not close #1039\"",
        ),
        (None, "Closes #1039", "\"Closes #1039\""),
        (None, "Fixes other/repo#7", "\"Fixes other/repo#7\""),
        (
            None,
            "Resolves hgl-compiler#7",
            "\"Resolves hgl-compiler#7\"",
        ),
        (
            None,
            "Closes https://forge.example.test/forge/other/repo/issues/7",
            "\"Closes https://forge.example.test/forge/other/repo/issues/7\"",
        ),
    ] {
        let fx = Fx::new();
        fx.fake.set(|s| {
            let p = s.pulls.get_mut(&7).unwrap();
            p.body = Some(body.to_owned());
            p.branch = branch.map(str::to_owned);
        });
        let m = merge(&fx.forge(), &fx.target(7), &fx.repos.base)
            .await
            .unwrap();
        match m {
            Merge::Refused { why, stop: None } => {
                assert!(why.contains(expected_quote), "{body:?} -> {why}");
            }
            other => panic!("expected refusal for {body:?}, got {other:?}"),
        }
        assert_eq!(fx.repos.main(), fx.repos.base);
        assert_eq!(fx.repos.staged(7), None);
        assert_eq!(fx.fake.merged(7), None);
    }

    // Declared task closure (`Closes #7` on branch `codex/q7`) passes.
    let fx = Fx::new();
    fx.fake.set(|s| {
        s.pulls.get_mut(&7).unwrap().body = Some("Closes #7".into());
    });
    assert_eq!(
        merge(&fx.forge(), &fx.target(7), &fx.repos.base)
            .await
            .unwrap(),
        Merge::Merged { uuid: None }
    );
    assert_landed_once(&fx, 7, &fx.repos.base);

    // Explicit `Closes-task:` passes.
    let fx = Fx::new();
    fx.fake.set(|s| {
        s.pulls.get_mut(&7).unwrap().body =
            Some("Closes-task: #1039\nCloses #1039\nPart of other/repo#1.".into());
    });
    assert_eq!(
        merge(&fx.forge(), &fx.target(7), &fx.repos.base)
            .await
            .unwrap(),
        Merge::Merged { uuid: None }
    );
    assert_landed_once(&fx, 7, &fx.repos.base);
}

/// PC-1: a PR body edited to introduce an undeclared closing keyword between the initial
/// check and moving `main` is still refused before `main` moves.
#[tokio::test]
async fn pr_body_edited_after_check_refuses_before_moving_main() {
    let fx = Fx::new();
    let fake_for_hook = fx.fake.clone();
    fx.fake.set(|s| {
        s.on_repo_read.push((
            2,
            Box::new(move || {
                let mut guard = fake_for_hook.state.lock().unwrap();
                guard.pulls.get_mut(&7).unwrap().body = Some("does not close #1039".into());
            }),
        ));
    });
    let m = merge(&fx.forge(), &fx.target(7), &fx.repos.base)
        .await
        .unwrap();
    assert!(
        matches!(m, Merge::Refused { ref why, .. } if why.contains("\"does not close #1039\"")),
        "{m:?}"
    );
    assert_eq!(fx.repos.main(), fx.repos.base);
    assert_eq!(fx.fake.merged(7), None);
}

/// hgl-ai#1380: commit messages entering `main` (`main..head`) with closing/reopen keywords are
/// checked before staging and on the exact-head pre-move check, and `branch_prefix` matches config.
#[tokio::test]
async fn commit_messages_and_configured_branch_prefix_guard_land_at_head() {
    for (commit_msg, expected_substr) in [
        ("Implement part 1\n\nCloses #1039.", "undeclared issue"),
        (
            "We are not planning right now to fix #7 in this PR.",
            "has negated closing keyword",
        ),
        ("Reopens #7.", "would reopen issue"),
    ] {
        let fx = Fx::new();
        fx.repos
            .pull_with_message(7, "b.txt", "updated\n", commit_msg);
        fx.fake.set(|s| {
            s.pulls.get_mut(&7).unwrap().body = Some("Clean PR body".into());
        });
        let m = merge(&fx.forge(), &fx.target(7), &fx.repos.base)
            .await
            .unwrap();
        match m {
            Merge::Refused { why, stop: None } => {
                assert!(why.contains("commit "), "{commit_msg:?} -> {why}");
                assert!(why.contains(expected_substr), "{commit_msg:?} -> {why}");
            }
            other => panic!("expected refusal for {commit_msg:?}, got {other:?}"),
        }
        assert_eq!(fx.repos.main(), fx.repos.base);
        assert_eq!(fx.repos.staged(7), None);
        assert_eq!(fx.fake.merged(7), None);
    }

    // Legitimate `Closes #7` inside a commit on `agent/q7` passes when configured prefix is `agent/`.
    let fx = Fx::new();
    fx.repos
        .pull_with_message(7, "b.txt", "updated\n", "Implement #7\n\nCloses #7.");
    fx.fake.set(|s| {
        let p = s.pulls.get_mut(&7).unwrap();
        p.body = Some("Summary".into());
        p.branch = Some("agent/q7-task".into());
    });
    let forge_agent = fx.forge().with_branch_prefix("agent/");
    assert_eq!(
        merge(&forge_agent, &fx.target(7), &fx.repos.base)
            .await
            .unwrap(),
        Merge::Merged { uuid: None }
    );
    assert_landed_once(&fx, 7, &fx.repos.base);
}

/// hgl-ai#1380: an empty configured branch prefix (`""`) disables branch-derived task
/// declarations consistently at direct Forgejo landing.
#[tokio::test]
async fn empty_branch_prefix_does_not_declare_branch_task_at_land_at_head() {
    let fx = Fx::new();
    fx.repos
        .pull_with_message(7, "b.txt", "updated\n", "Docs update\n\nCloses #42.");
    fx.fake.set(|s| {
        let p = s.pulls.get_mut(&7).unwrap();
        p.branch = Some("q42-docs".into());
        p.body = Some("Summary only".into());
    });
    let forge_empty = fx.forge().with_branch_prefix("");
    let m = merge(&forge_empty, &fx.target(7), &fx.repos.base)
        .await
        .unwrap();
    match m {
        Merge::Refused { why, stop: None } => {
            assert!(why.contains("undeclared issue"), "{why}");
        }
        other => panic!("expected refusal under empty prefix, got {other:?}"),
    }
    assert_eq!(fx.repos.main(), fx.repos.base);
    assert_eq!(fx.repos.staged(7), None);
    assert_eq!(fx.fake.merged(7), None);
}

/// hgl-ai#1380 end-to-end gate -> landing: removing a PR's sole `Closes-task:` declaration
/// between gating and moving `main` refuses before `main` moves because body-derived
/// declarations do not cross the gate/lander boundary.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn gate_to_lander_refuses_when_sole_body_declaration_is_removed_before_main_move() {
    let mut s = without_receipts(settings(), &["alpha"]);
    s.repos = vec!["alpha".into()];
    s.pins.clear();
    let fx = Fx::owned(&s.owner);
    fx.repos
        .pull_with_message(7, "b.txt", "updated\n", "Fix follow-up\n\nCloses #1039.");
    let fake_for_hook = fx.fake.clone();
    fx.fake.set(|st| {
        let p = st.pulls.get_mut(&7).unwrap();
        p.branch = Some("feature/no-task".into());
        p.body = Some("Closes-task: #1039\nSummary.".into());
        st.on_repo_read.push((
            2,
            Box::new(move || {
                fake_for_hook
                    .state
                    .lock()
                    .unwrap()
                    .pulls
                    .get_mut(&7)
                    .unwrap()
                    .body = Some("Summary.".into());
            }),
        ));
    });
    let split_forge = split_over(&fx, fx.forge());
    split_forge
        .stub
        .pr_res
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .branch = "feature/no-task".into();
    let head = fx.repos.head(7);
    let pr = split_forge.fetch_pr("alpha", 7).await.unwrap();
    let out = crate::gate::evaluate_with_forge(
        &split_forge,
        &s,
        None,
        "alpha",
        7,
        &head,
        pr,
        &crate::gate::Opts::default(),
        true,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(out.kind(), crate::gate::Kind::Blocked, "{}", out.line);
    assert!(out.line.contains("undeclared issue"), "{}", out.line);
    assert!(out.line.contains("#1039"), "{}", out.line);
    assert_eq!(fx.repos.main(), fx.repos.base);
    assert_eq!(fx.fake.merged(7), None);
}

/// hgl-ai#1380 end-to-end gate -> landing: an empty configured `branch_prefix` refuses a
/// same-repo `q42-docs` branch closing `#42` consistently across warning, gate, and landing.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn empty_branch_prefix_consistently_refuses_across_warning_gate_and_landing() {
    let mut s = without_receipts(settings(), &["alpha"]);
    s.repos = vec!["alpha".into()];
    s.pins.clear();
    s.branch_prefix = "".into();
    let full = s.full("alpha");

    let fx = Fx::owned(&s.owner);
    fx.repos
        .pull_with_message(7, "b.txt", "updated\n", "Docs update\n\nCloses #42.");
    fx.fake.set(|st| {
        let p = st.pulls.get_mut(&7).unwrap();
        p.branch = Some("q42-docs".into());
        p.body = Some("Summary.".into());
    });

    // 1. Write-time warning refuses `#42` under empty prefix.
    let warn = crate::forge::closing::pr_write_warning(
        &full,
        "q42-docs",
        &s.branch_prefix,
        "Closes #42.",
        "Docs",
    )
    .unwrap();
    assert!(warn.contains("undeclared issue"), "{warn}");

    // 2. End-to-end gate -> landing refuses commit `Closes #42` on `q42-docs` under empty prefix.
    let split_forge = split_over(&fx, fx.forge().with_branch_prefix(&s.branch_prefix));
    split_forge
        .stub
        .pr_res
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .branch = "q42-docs".into();
    let head = fx.repos.head(7);
    let pr = split_forge.fetch_pr("alpha", 7).await.unwrap();
    let out = crate::gate::evaluate_with_forge(
        &split_forge,
        &s,
        None,
        "alpha",
        7,
        &head,
        pr,
        &crate::gate::Opts::default(),
        true,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(out.kind(), crate::gate::Kind::Blocked, "{}", out.line);
    assert!(out.line.contains("undeclared issue"), "{}", out.line);
    assert_eq!(fx.repos.main(), fx.repos.base);
    assert_eq!(fx.repos.staged(7), None);
    assert_eq!(fx.fake.merged(7), None);
}
