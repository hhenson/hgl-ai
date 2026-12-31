//! A GitHub of one's own: one owner's repositories, the App, its tokens, and the right that
//! GitHub's documentation names for each call. A token without that right is refused, as
//! there. The commits are in memory, or in a real repository ([`Store`]).
#![allow(dead_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, MutexGuard},
};

use anyhow::{Result, anyhow, bail, ensure};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Duration;
use hgl_ai_kit::{Clock, ScriptedClock, Time};
use hgl_ai_release::{
    git::{Git, Refused, Remote},
    github::{
        app::Rights,
        http::{Get, Got, Method, Reply, Request, Transport},
    },
    sources::Extra,
};
use serde_json::{Value, json};

pub const API: &str = "https://api.example/v3";
pub const WEB: &str = "https://pages.example";
pub const OWNER: &str = "some";

/// The commits and refs of a repository. A ref is a whole `refs/...`.
pub trait Store: Send {
    fn refs(&self) -> BTreeMap<String, String>;
    fn set(&mut self, name: &str, commit: Option<&str>);
    /// Whether `of` holds `commit`. `None`: there is no such commit.
    fn holds(&self, of: &str, commit: &str) -> Option<bool>;
    /// Merge `head` into `main`, and give the new commit.
    fn merge(&mut self, head: &str) -> String;
    fn tree(&self, commit: &str) -> String;
    fn parents(&self, _commit: &str) -> Vec<String> {
        Vec::new()
    }
}

/// Commits as a graph alone.
#[derive(Default)]
pub struct Memory {
    refs: BTreeMap<String, String>,
    parents: BTreeMap<String, Vec<String>>,
    /// Those that change a workflow.
    workflows: BTreeSet<String>,
    /// The trees that are not a commit's own.
    trees: BTreeMap<String, String>,
}

impl Memory {
    pub fn commit(&mut self, parents: &[&str]) -> String {
        let id = format!("{:040x}", 0xabc0_0000_u64 + self.parents.len() as u64);
        let parents = parents.iter().map(|p| (*p).to_owned()).collect();
        self.parents.insert(id.clone(), parents);
        id
    }

    /// A commit with the tree of another one.
    pub fn commit_like(&mut self, parents: &[&str], like: &str) -> String {
        let id = self.commit(parents);
        let tree = self.tree(like);
        self.trees.insert(id.clone(), tree);
        id
    }

    pub fn parents(&self, commit: &str) -> &[String] {
        &self.parents[commit]
    }
}

impl Store for Memory {
    fn refs(&self) -> BTreeMap<String, String> {
        self.refs.clone()
    }

    fn set(&mut self, name: &str, commit: Option<&str>) {
        match commit {
            Some(commit) => self.refs.insert(name.into(), commit.into()),
            None => self.refs.remove(name),
        };
    }

    fn holds(&self, of: &str, commit: &str) -> Option<bool> {
        self.parents.get(commit)?;
        let mut open = vec![of.to_owned()];
        while let Some(at) = open.pop() {
            if at == commit {
                return Some(true);
            }
            open.extend(self.parents[&at].iter().cloned());
        }
        Some(false)
    }

    fn merge(&mut self, head: &str) -> String {
        let main = self.refs["refs/heads/main"].clone();
        let merged = self.commit(&[&main, head]);
        self.set("refs/heads/main", Some(&merged));
        merged
    }

    fn tree(&self, commit: &str) -> String {
        let own = || format!("ee{}", &commit[2..]);
        self.trees.get(commit).cloned().unwrap_or_else(own)
    }

    fn parents(&self, commit: &str) -> Vec<String> {
        self.parents.get(commit).cloned().unwrap_or_default()
    }
}

pub struct Pull {
    pub head: String,
    pub open: bool,
    pub merged: bool,
}

pub struct State<S> {
    pub store: S,
    /// What the App has there. `None`: it is not installed.
    pub installed: Option<Rights>,
    pub suspended: bool,
    /// Each token that was given: for what, with which rights, until when.
    pub minted: Vec<(String, Rights)>,
    tokens: BTreeMap<String, (String, Rights, Time)>,
    /// Each call after the App's own, `METHOD path`, and each push.
    pub calls: Vec<String>,
    /// The kinds of rules on `main`, and whether the App may go past them.
    pub rules: Vec<&'static str>,
    pub bypass: bool,
    /// How a workflow ends. `None`: it goes on.
    pub ends: Option<&'static str>,
    /// A scripted reply in place of the generated workflow runs.
    pub run_rows: Option<Vec<Value>>,
    /// How often a new workflow is not known yet.
    pub unknown_for: usize,
    /// The files of the workflows that a tag of the App starts.
    pub tag_starts: Vec<&'static str>,
    /// Those that end in another way than `ends`, by their file.
    pub ends_of: BTreeMap<&'static str, Option<&'static str>>,
    /// Those that were started: the file, the branch and its commit.
    pub started: Vec<(String, String, String)>,
    /// How long a token lasts, and how long each of the next ones takes to come.
    pub life: Duration,
    pub mint_takes: Vec<Duration>,
    /// Each run whose failed jobs were run again.
    pub rerun: Vec<u64>,
    /// What GitHub has recorded of the whole repository, the newest first.
    pub activity: Vec<Value>,
    pub pages: BTreeMap<String, Value>,
    pub pulls: Vec<Pull>,
    pub issues: Vec<bool>,
    /// The list of what is open, the newest first, as GitHub gives it.
    pub opened: Vec<Value>,
    /// Annotated tags: the object under the ref, and the commit under that.
    pub annotated: BTreeMap<String, String>,
    /// The answer to this many writes from now is lost, though each is done.
    pub lose: Option<usize>,
    /// The limit of requests is reached for each path that ends so.
    pub limits: Option<&'static str>,
    /// An answer in place of the next one.
    pub next: Option<Reply>,
    /// How often a read of this path still answers 404 once there is something.
    pub unseen: BTreeMap<String, usize>,
    /// Its workflows: the name, the file and the state.
    pub workflows: Vec<(&'static str, &'static str, &'static str)>,
    /// Whether a push of a commit that `main` has needs the right to workflows too.
    pub guarded: bool,
    /// A token makes a tag whatever its rights are.
    pub loose: bool,
    /// A sync commit gets a tree of its own, as a fault of the unit would give it.
    pub another_tree: bool,
    /// What each address gives that is read as a file: its status and its text.
    pub places: BTreeMap<String, (u16, String)>,
    /// Each that was read so, and whether with a token.
    pub reads: Vec<(String, bool)>,
}

pub struct GitHub<S = Memory> {
    api: String,
    clock: ScriptedClock,
    state: Mutex<State<S>>,
}

pub fn rights(rights: &[(&str, &str)]) -> Rights {
    let owned = |(a, b): &(&str, &str)| ((*a).to_owned(), (*b).to_owned());
    rights.iter().map(owned).collect()
}

/// The App of the design (hgl-ai#4341, section 4).
pub fn design() -> Rights {
    rights(&[
        ("actions", "write"),
        ("checks", "read"),
        ("contents", "write"),
        ("issues", "write"),
        ("metadata", "read"),
        ("pull_requests", "write"),
        ("workflows", "write"),
    ])
}

fn answer(status: u16, body: Value) -> Reply {
    let body = match body {
        Value::Null => String::new(),
        body => body.to_string(),
    };
    Reply {
        status,
        body,
        ..Reply::default()
    }
}

fn refuse(status: u16, message: &str) -> Reply {
    answer(status, json!({ "message": message }))
}

fn has(rights: &Rights, name: &str, may: &str) -> bool {
    let held = rights.get(name).map(String::as_str);
    held == Some(may) || (may == "read" && held == Some("write"))
}

impl GitHub {
    /// `main` with two commits.
    pub fn new(clock: ScriptedClock) -> Self {
        let mut store = Memory::default();
        let first = store.commit(&[]);
        let second = store.commit(&[&first]);
        store.set("refs/heads/main", Some(&second));
        Self::with(API, clock, store)
    }
}

impl<S: Store> GitHub<S> {
    pub fn with(api: &str, clock: ScriptedClock, store: S) -> Self {
        let state = State {
            store,
            installed: Some(design()),
            suspended: false,
            minted: Vec::new(),
            tokens: BTreeMap::new(),
            calls: Vec::new(),
            rules: vec!["pull_request"],
            bypass: true,
            ends: Some("success"),
            run_rows: None,
            unknown_for: 0,
            tag_starts: vec!["hgl-ai-proof.yml"],
            ends_of: BTreeMap::new(),
            started: Vec::new(),
            life: Duration::hours(1),
            mint_takes: Vec::new(),
            rerun: Vec::new(),
            activity: Vec::new(),
            pages: BTreeMap::new(),
            pulls: Vec::new(),
            issues: Vec::new(),
            opened: Vec::new(),
            annotated: BTreeMap::new(),
            lose: None,
            limits: None,
            next: None,
            unseen: BTreeMap::new(),
            workflows: vec![("Proof", "hgl-ai-proof.yml", "active")],
            guarded: true,
            loose: false,
            another_tree: false,
            places: BTreeMap::new(),
            reads: Vec::new(),
        };
        Self {
            api: api.into(),
            clock,
            state: Mutex::new(state),
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State<S>> {
        self.state.lock().unwrap()
    }

    /// The commit under a ref such as `heads/main`.
    pub fn at(&self, name: &str) -> Option<String> {
        self.state().store.refs().remove(&format!("refs/{name}"))
    }

    /// Whether the header holds a token that counts, for this repository, with this right.
    pub fn may(&self, authorization: &str, repo: &str, name: &str, may: &str) -> bool {
        let token = match authorization.split_once(' ') {
            Some(("Bearer", token)) => token.to_owned(),
            Some(("Basic", pair)) => {
                let pair = String::from_utf8(STANDARD.decode(pair).unwrap()).unwrap();
                let token = pair.strip_prefix("x-access-token:");
                token.unwrap_or_default().to_owned()
            }
            _ => return false,
        };
        let now = self.clock.now();
        let state = self.state();
        let held = state.tokens.get(&token);
        held.is_some_and(|(of, rights, until)| of == repo && now < *until && has(rights, name, may))
    }

    /// A write is done: is its answer lost?
    fn lost(&self) -> bool {
        let mut state = self.state();
        let lost = state.lose == Some(0);
        state.lose = state.lose.and_then(|n| n.checked_sub(1));
        lost
    }

    pub fn answer(
        &self,
        method: &Method,
        url: &str,
        authorization: &str,
        body: Option<&Value>,
    ) -> Result<Reply> {
        let rest = url.strip_prefix(&self.api);
        let rest = rest.ok_or_else(|| anyhow!("asked elsewhere: {url}"))?;
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        let path: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        // GitHub takes no other body.
        assert!(body.is_none_or(Value::is_object), "{method} {url}");
        let null = Value::Null;
        let body = body.unwrap_or(&null);
        if let Some(reply) = self.as_app(method, &path, authorization, body) {
            return Ok(reply);
        }
        self.state()
            .calls
            .push(format!("{method} {}", path[3..].join("/")));
        if let Some(reply) = self.state().next.take() {
            return Ok(reply);
        }
        let limits = self.state().limits;
        if limits.is_some_and(|end| path.join("/").ends_with(end)) {
            return Ok(refuse(429, "Too Many Requests"));
        }
        let ["repos", OWNER, repo, path @ ..] = &path[..] else {
            return Ok(refuse(404, "Not Found"));
        };
        let write = *method != Method::GET;
        // By the reference of GitHub's REST API, "Fine-grained access tokens", for each call.
        let of = match path {
            ["actions", ..] => "actions",
            ["commits", _, "check-runs"] => "checks",
            ["issues", ..] => "issues",
            ["pulls", _, "merge"] => "contents",
            ["pulls", ..] => "pull_requests",
            ["rules", ..] => "metadata",
            _ => "contents",
        };
        let may = if write { "write" } else { "read" };
        let loose = write && path == ["git", "refs"] && self.state().loose;
        if of != "metadata" && !loose && !self.may(authorization, repo, of, may) {
            return Ok(refuse(403, "Resource not accessible by integration"));
        }
        let reply = self.route(method, repo, path, query, body);
        if write && reply.status < 300 && self.lost() {
            bail!("GitHub's answer broke off");
        }
        if !write
            && reply.status == 200
            && let Some(n) = self.state().unseen.get_mut(&path.join("/"))
            && *n > 0
        {
            *n -= 1;
            return Ok(refuse(404, "Not Found"));
        }
        Ok(reply)
    }

    fn as_app(&self, method: &Method, path: &[&str], who: &str, body: &Value) -> Option<Reply> {
        let mint = matches!(path, ["app", "installations", "42", "access_tokens"]);
        if !mint && !matches!(path, ["repos", OWNER, _, "installation"]) {
            return None;
        }
        // The App's own statement, and not a token.
        assert_eq!(who.split('.').count(), 3);
        let mut state = self.state();
        if mint && !state.mint_takes.is_empty() {
            self.clock.advance(state.mint_takes.remove(0));
        }
        let now = self.clock.now();
        let Some(installed) = state.installed.clone() else {
            return Some(refuse(404, "Not Found"));
        };
        if !mint {
            assert_eq!(method, Method::GET);
            let suspended = state.suspended.then_some("2026-12-01T00:00:00Z");
            return Some(answer(
                200,
                json!({ "id": 42, "permissions": installed, "suspended_at": suspended }),
            ));
        }
        assert_eq!(method, Method::POST);
        let rights: Rights = serde_json::from_value(body["permissions"].clone()).unwrap();
        let [repo] = &body["repositories"].as_array().unwrap()[..] else {
            panic!("a token for more than one repository")
        };
        let repo = repo.as_str().unwrap().to_owned();
        if !rights.iter().all(|(name, may)| has(&installed, name, may)) {
            let why = "The permissions requested are not granted to this installation.";
            return Some(refuse(422, why));
        }
        let token = format!("scripted-installation-token-{}", state.minted.len());
        let until = now + state.life;
        state.minted.push((repo.clone(), rights.clone()));
        let kept = (repo.clone(), rights.clone(), until);
        state.tokens.insert(token.clone(), kept);
        let mut given = rights;
        given.insert("metadata".into(), "read".into());
        let full = format!("{OWNER}/{repo}");
        Some(answer(
            201,
            json!({
                "token": token, "expires_at": until, "permissions": given,
                "repositories": [{ "full_name": full }],
            }),
        ))
    }

    /// The runs at a commit: those of each tag, and then those that were started.
    fn runs(&self, commit: &str) -> Vec<Value> {
        let state = self.state();
        if let Some(rows) = &state.run_rows {
            return rows.clone();
        }
        let refs = state.store.refs();
        let tags = refs.iter().filter(|(_, at)| *at == commit);
        let tags = tags.filter_map(|(name, _)| name.strip_prefix("refs/tags/"));
        let files = |tag| {
            state
                .tag_starts
                .iter()
                .map(move |file| (*file, "push", tag))
        };
        let tags = tags.flat_map(files);
        let started = state.started.iter().filter(|(_, _, at)| at == commit);
        let started = started.map(|(file, on, _)| (&**file, "workflow_dispatch", &**on));
        let run = |(id, (file, event, name)): (usize, (&str, &str, &str))| {
            let ends = state.ends_of.get(file).copied().unwrap_or(state.ends);
            let status = ends.map_or("in_progress", |_| "completed");
            // GitHub shows the file with or without the ref that it is from.
            let from = if event == "push" { "@refs/tags/x" } else { "" };
            json!({
                "id": id, "name": "Proof", "event": event,
                "path": format!(".github/workflows/{file}{from}"),
                "head_branch": name, "head_sha": commit, "status": status,
                "conclusion": ends, "html_url": format!("{WEB}/runs/{id}"),
            })
        };
        tags.chain(started).enumerate().map(run).collect()
    }

    /// One page of a list, and where the next one is.
    fn part(
        &self,
        repo: &str,
        what: &str,
        all: &[Value],
        asked: &dyn Fn(&str) -> Option<String>,
    ) -> Reply {
        let size: usize = asked("per_page").unwrap().parse().unwrap();
        let page: usize = asked("page").map_or(1, |p| p.parse().unwrap());
        let from = (page - 1) * size;
        let part: Vec<_> = all.iter().skip(from).take(size).cloned().collect();
        let mut reply = answer(200, json!(part));
        if from + size < all.len() {
            let url = format!("{}/repos/{OWNER}/{repo}/{what}?per_page={size}", self.api);
            let next = format!("<{url}&page={}>; rel=\"next\"", page + 1);
            reply.links.push(Some(next));
        }
        reply
    }

    fn route(
        &self,
        method: &Method,
        repo: &str,
        path: &[&str],
        query: &str,
        body: &Value,
    ) -> Reply {
        let none = || refuse(404, "Not Found");
        let word = |key: &str| body[key].as_str().unwrap_or_default().to_owned();
        let asked = |key: &str| {
            let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
            pairs.find(|(k, _)| *k == key).map(|(_, v)| v.to_owned())
        };
        let number = |id: &str| id.parse::<usize>().unwrap() - 1;
        match (method.as_str(), path) {
            ("GET", ["git", "ref", name @ ..]) => {
                let name = format!("refs/{}", name.join("/"));
                let state = self.state();
                let Some(at) = state.store.refs().remove(&name) else {
                    return none();
                };
                let object = state.annotated.iter().find(|(_, commit)| **commit == at);
                let object = match object.filter(|_| name.starts_with("refs/tags/")) {
                    Some((tag, _)) => json!({ "type": "tag", "sha": tag }),
                    None => json!({ "type": "commit", "sha": at }),
                };
                answer(200, json!({ "ref": name, "object": object }))
            }
            ("GET", ["git", "tags", id]) => match self.state().annotated.get(*id) {
                Some(at) => answer(200, json!({ "object": { "type": "commit", "sha": at } })),
                None => none(),
            },
            ("GET", ["git", "commits", id]) => {
                let state = self.state();
                let tree = json!({ "sha": state.store.tree(id) });
                let parents = state.store.parents(id).into_iter();
                let parents: Vec<_> = parents.map(|p| json!({ "sha": p })).collect();
                let at = json!({ "date": "2026-12-01T10:00:00Z" });
                answer(
                    200,
                    json!({ "tree": tree, "parents": parents, "committer": at }),
                )
            }
            ("POST", ["git", "refs"]) => {
                self.state().store.set(&word("ref"), Some(&word("sha")));
                answer(201, json!({}))
            }
            ("DELETE", ["git", "refs", name @ ..]) => {
                let name = format!("refs/{}", name.join("/"));
                let mut state = self.state();
                let at = state.store.refs().remove(&name);
                // The pull request of a branch that is gone is closed.
                for pull in &mut state.pulls {
                    pull.open &= Some(&pull.head) != at.as_ref();
                }
                state.store.set(&name, None);
                answer(204, Value::Null)
            }
            ("GET", ["tags"]) => {
                let refs = self.state().store.refs();
                let tags = refs
                    .keys()
                    .filter_map(|name| name.strip_prefix("refs/tags/"));
                let tags: Vec<_> = tags.map(|name| json!({ "name": name })).collect();
                self.part(repo, "tags", &tags, &asked)
            }
            ("GET", ["activity"]) => {
                // The next page's address is the fake's own.
                assert!(asked("page").is_some() || asked("direction").as_deref() == Some("desc"));
                let all = self.state().activity.clone();
                self.part(repo, "activity", &all, &asked)
            }
            ("GET", ["compare", range]) => {
                let (main, commit) = range.split_once("...").unwrap();
                match self.state().store.holds(main, commit) {
                    None => none(),
                    Some(true) => answer(200, json!({ "status": "behind" })),
                    Some(false) => answer(200, json!({ "status": "diverged" })),
                }
            }
            ("GET", ["rules", "branches", "main"]) => {
                let kinds = self.state().rules.clone();
                let rules: Vec<_> = kinds.iter().map(|k| json!({ "type": k })).collect();
                answer(200, json!(rules))
            }
            ("GET", ["actions", "runs"]) => {
                let runs = self.runs(&asked("head_sha").unwrap());
                answer(
                    200,
                    json!({ "total_count": runs.len(), "workflow_runs": runs }),
                )
            }
            ("GET", ["actions", "runs", id]) => {
                let id: u64 = id.parse().unwrap();
                match self.state().rerun.contains(&id) {
                    true => answer(200, json!({ "id": id })),
                    false => none(),
                }
            }
            ("GET", ["actions", "workflows"]) => {
                let all = self.state().workflows.clone().into_iter();
                let row = |(name, file, state)| {
                    json!({
                        "name": name, "path": format!(".github/workflows/{file}"), "state": state,
                    })
                };
                let all: Vec<_> = all.map(row).collect();
                answer(200, json!({ "total_count": all.len(), "workflows": all }))
            }
            ("GET", ["actions", "workflows", _]) => {
                let mut state = self.state();
                match state.unknown_for {
                    0 => answer(200, json!({ "id": 1 })),
                    _ => {
                        state.unknown_for -= 1;
                        none()
                    }
                }
            }
            ("POST", ["actions", "workflows", file, "dispatches"]) => {
                let branch = word("ref");
                let mut state = self.state();
                let refs = state.store.refs();
                let named = ["heads", "tags"].map(|of| format!("refs/{of}/{branch}"));
                let at = named
                    .iter()
                    .find_map(|name| refs.get(name))
                    .unwrap()
                    .clone();
                state.started.push(((*file).to_owned(), branch, at));
                answer(204, Value::Null)
            }
            ("POST", ["actions", "runs", id, "rerun-failed-jobs"]) => {
                self.state().rerun.push(id.parse().unwrap());
                answer(201, json!({}))
            }
            ("GET", ["commits", _, "check-runs"]) => {
                let runs = [json!({ "name": "proof", "conclusion": self.state().ends })];
                answer(200, json!({ "total_count": 1, "check_runs": runs }))
            }
            ("GET", ["releases", "tags", tag]) => match self.state().pages.get(*tag) {
                // It has no draft.
                Some(page) if page["draft"] != true => answer(200, page.clone()),
                _ => none(),
            },
            ("GET", ["releases"]) => {
                let pages: Vec<_> = self.state().pages.clone().into_values().collect();
                self.part(repo, "releases", &pages, &asked)
            }
            ("POST", ["releases"]) => {
                let mut state = self.state();
                let mut page = body.clone();
                page["id"] = json!(state.pages.len() + 1);
                state.pages.insert(word("tag_name"), page.clone());
                answer(201, page)
            }
            ("DELETE", ["releases", id]) => {
                let id = json!(id.parse::<u64>().unwrap());
                self.state().pages.retain(|_, page| page["id"] != id);
                answer(204, Value::Null)
            }
            ("POST", ["pulls"]) => {
                let mut state = self.state();
                let head = state.store.refs()[&format!("refs/heads/{}", word("head"))].clone();
                state.pulls.push(Pull {
                    head,
                    open: true,
                    merged: false,
                });
                answer(201, json!({ "number": state.pulls.len() }))
            }
            ("GET", ["pulls", id]) => {
                let state = self.state();
                let pull = &state.pulls[number(id)];
                let open = if pull.open { "open" } else { "closed" };
                answer(
                    200,
                    json!({
                        "head": { "sha": pull.head }, "base": { "ref": "main" }, "state": open,
                        "merged": pull.merged,
                    }),
                )
            }
            ("PUT", ["pulls", id, "merge"]) => {
                let mut state = self.state();
                if !state.rules.is_empty() && !state.bypass {
                    return refuse(405, "Repository rule violations found");
                }
                let head = state.pulls[number(id)].head.clone();
                if head != word("sha") {
                    return refuse(409, "Head branch was modified");
                }
                let merged = state.store.merge(&head);
                let pull = &mut state.pulls[number(id)];
                (pull.open, pull.merged) = (false, true);
                answer(200, json!({ "merged": true, "sha": merged }))
            }
            ("GET", ["issues"]) => {
                for (key, value) in [
                    ("state", "open"),
                    ("sort", "created"),
                    ("direction", "desc"),
                ] {
                    // The next page's address is the fake's own.
                    assert!(asked("page").is_some() || asked(key).as_deref() == Some(value));
                }
                let opened = self.state().opened.clone();
                self.part(repo, "issues", &opened, &asked)
            }
            ("POST", ["issues"]) => {
                let mut state = self.state();
                state.issues.push(true);
                answer(201, json!({ "number": state.issues.len() }))
            }
            ("PATCH", ["issues", id]) => {
                self.state().issues[number(id)] = word("state") == "open";
                answer(200, json!({}))
            }
            _ => panic!("not scripted: {method} {}", path.join("/")),
        }
    }
}

#[async_trait]
impl<S: Store> Transport for GitHub<S> {
    async fn send(&self, request: Request<'_>) -> Result<Reply> {
        let Request {
            method,
            url,
            authorization,
            body,
            ..
        } = request;
        self.answer(&method, url, authorization, body)
    }

    async fn read(&self, get: Get<'_>) -> Result<Got> {
        let mut state = self.state();
        let has_token = get.authorization.is_some();
        state.reads.push((get.url.to_owned(), has_token));
        let found = state.places.get(get.url).cloned();
        let (status, text) = found.unwrap_or((404, String::new()));
        ensure!(text.len() <= get.max, "the file is too large");
        Ok(Got::of(status, text.as_bytes(), get.keep))
    }
}

/// Git as the unit's copy does it, on the commits in memory.
#[async_trait]
impl Git for GitHub {
    async fn fetch(&self, repo: &str, remote: &Remote) -> Result<String> {
        assert_eq!(remote.url, format!("{WEB}/{OWNER}/{repo}.git"));
        let who = remote.authorization.as_deref().unwrap();
        ensure!(self.may(who, repo, "contents", "read"), "git fetch failed");
        self.state().calls.push("fetch".into());
        Ok(self.at("heads/main").unwrap())
    }

    /// A commit has a higher number than its parents.
    async fn beyond(&self, _: &str, of: &str, without: &str) -> Result<Vec<Extra>> {
        let store = &self.state().store;
        let only = |c: &&String| {
            store.holds(of, c) == Some(true) && store.holds(without, c) == Some(false)
        };
        let commits = store.parents.keys().filter(only);
        let extra = |commit: &String| Extra {
            commit: commit.clone(),
            tree: store.tree(commit),
            at: self.clock.now(),
            second: store.parents[commit]
                .get(1)
                .map(|p| (p.clone(), store.tree(p))),
        };
        Ok(commits.map(extra).collect())
    }

    async fn join(&self, _: &str, onto: &str, main: &str, by: &str, _: &str) -> Result<String> {
        assert!(hgl_ai_release::git::is_person(by));
        let mut state = self.state();
        if state.another_tree {
            return Ok(state.store.commit(&[onto, main]));
        }
        Ok(state.store.commit_like(&[onto, main], main))
    }

    async fn tree(&self, _: &str, commit: &str) -> Result<String> {
        Ok(self.state().store.tree(commit))
    }

    async fn change(&self, _: &str, onto: &str, files: &[(&str, &str)], _: &str) -> Result<String> {
        let mut state = self.state();
        let made = state.store.commit(&[onto]);
        if files
            .iter()
            .any(|(path, _)| path.starts_with(".github/workflows/"))
        {
            state.store.workflows.insert(made.clone());
        }
        Ok(made)
    }

    async fn push(
        &self,
        repo: &str,
        remote: &Remote,
        name: &str,
        commit: &str,
        from: Option<&str>,
    ) -> Result<()> {
        assert_eq!(remote.url, format!("{WEB}/{OWNER}/{repo}.git"));
        self.state().calls.push(format!("push {name}"));
        let who = remote.authorization.as_deref().unwrap();
        let workflow = {
            let state = self.state();
            let main = state.store.refs().remove("refs/heads/main");
            let known = main.and_then(|main| state.store.holds(&main, commit)) == Some(true);
            state.store.workflows.contains(commit) && (state.guarded || !known)
        };
        let may = self.may(who, repo, "contents", "write")
            && (!workflow || self.may(who, repo, "workflows", "write"));
        if !may {
            let why = "[remote rejected] (refusing to allow a GitHub App to create or update \
                       workflow `.github/workflows/a.yml` without `workflows` permission)";
            return Err(Refused(why.into()).into());
        }
        {
            let mut state = self.state();
            let closed = name == "refs/heads/main" && !state.rules.is_empty() && !state.bypass;
            ensure!(
                !closed,
                "git push failed: [remote rejected] (rule violations)"
            );
            let held = state.store.refs().remove(name);
            ensure!(
                held.as_deref() == from,
                "git push failed: [rejected] (stale info)"
            );
            if let Some(from) = from {
                ensure!(
                    state.store.holds(commit, from) == Some(true),
                    "not after it"
                );
            }
            state.store.set(name, Some(commit));
        }
        ensure!(!self.lost(), "git push timed out");
        Ok(())
    }
}
