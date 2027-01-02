use super::*;
use crate::http::{Method, Reply};
use futures::FutureExt;
use hgl_ai_kit::{About, Draft, Handled, Message, Place, Seat};
use std::sync::Mutex as StdMutex;

const BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const NEXT: &str = "cccccccccccccccccccccccccccccccccccccccc";
const BRANCH: &str = "tasks/demo-12";
const API: &str = "https://forge.example/api/v1";
const REPO: &str = "Owner/demo";

fn worker(repo: &str, issue: u64) -> Seat {
    Seat::Worker {
        role: "impl".into(),
        repo: repo.into(),
        issue,
    }
}

fn ready_note(ingress: &Ingress) -> Message {
    let (env, body) = Draft::new(
        ready::SUBJECT,
        json!({"text":"Ready for a different task #999", "branch":BRANCH}),
    )
    .about(About {
        repo: Some("demo".into()),
        issue: Some(12),
        head: Some(HEAD.into()),
        ..Default::default()
    })
    .from_parts(worker("demo", 12), "implementor")
    .stamp("bridge.host-a", ingress.hub.clock().as_ref());
    Message {
        env,
        body,
        place: Place::new("EVT", 1),
    }
}

fn pull(number: u64, branch: &str) -> Value {
    json!({"number":number,"state":"open","merged":false,"draft":false,"user":{"id":7},"updated_at":DATE,
        "base":{"repo":{"full_name":REPO},"ref":"main","sha":BASE},
        "head":{"repo":{"full_name":REPO},"ref":branch,"sha":HEAD},"labels":[]})
}

type Change = (&'static str, usize, fn(&mut Forge));

/// The task that the forge answers for.
#[derive(Clone, Copy)]
struct Task {
    issue: u64,
    branch: &'static str,
    pr: u64,
}

impl Task {
    /// The path as the first task has it.
    fn path(self, path: &str) -> String {
        let Self { issue, branch, pr } = self;
        if (issue, branch, pr) == (12, BRANCH, 40) {
            return path.to_owned();
        }
        for (own, first) in [
            (format!("issues/{issue}"), "issues/12".to_owned()),
            (format!("issues/{pr}"), "issues/40".to_owned()),
            (format!("pulls/{pr}"), "pulls/40".to_owned()),
            (
                format!("git/refs/heads/{branch}"),
                format!("git/refs/heads/{BRANCH}"),
            ),
        ] {
            if let Some(rest) = path.strip_prefix(&own) {
                return first + rest;
            }
        }
        path.to_owned()
    }
}

struct Forge {
    task: Task,
    pulls: Vec<Value>,
    /// The path of each GET.
    reads: Vec<String>,
    open_items: Value,
    timeline: Value,
    timeline_unavailable: bool,
    status_actions: Vec<(usize, &'static str, u64)>,
    opening: &'static str,
    ref_updates: Vec<&'static str>,
    activity_actor: u64,
    activity_unavailable: bool,
    /// The adaptor may not see the activity of who pushed the branch.
    unseen: bool,
    /// The feed has no push to this head.
    lost_push: Option<&'static str>,
    /// The branch has no activity from before the PR.
    late_branch: bool,
    /// Rows of another branch between the opening and the first update.
    unrelated: usize,
    /// Later pages of the feed fail.
    feed_pages: usize,
    growing: Option<usize>,
    growing_push: Option<usize>,
    pull_unavailable: bool,
    posts: usize,
    rejected: Option<crate::Result<Reply>>,
    after_create: Option<Reply>,
    lose_reply: bool,
    delay_commit: bool,
    in_flight: Option<Value>,
    paged: bool,
    fail_page: bool,
    /// The list of the pull requests lacks this one.
    unlisted: Option<u64>,
    fail_after_post: bool,
    oversize: bool,
    criss_cross: bool,
    /// Additional older `main` boundary commits on the head merge, dominated by `BASE`.
    merges: usize,
    /// Comparison reads get a proxy's page or lose their count, with HTTP 200.
    corrupt: bool,
    capped: bool,
    unavailable: bool,
    main: &'static str,
    task_refs: Option<(u16, Value)>,
    omit: Option<&'static str>,
    head: &'static str,
    move_during_compare: bool,
    path: &'static str,
    issue: Value,
    actor: u64,
    comments: Value,
    /// The status of each context at the head.
    statuses: Vec<&'static str>,
    /// The labels that the repository defines, and each write of one to PR 40.
    defined: Vec<&'static str>,
    labelled: Vec<String>,
    /// The answers to the next such writes. None: it is done, and the answer is lost.
    label_answers: Vec<Option<u16>>,
    /// The timeline of the task's issue.
    issue_timeline: Value,
    /// Each comment and closure, as `METHOD path`, and the answers to the next ones.
    written: Vec<String>,
    extra_issues: std::collections::BTreeMap<u64, Value>,
    extra_comments: std::collections::BTreeMap<u64, Value>,
    extra_timeline: std::collections::BTreeMap<u64, Value>,
    write_answers: Vec<Option<u16>>,
    /// The next comment on PR 40 gets no answer and arrives only with [`Forge::arrive`].
    delay_comment: bool,
    late_comment: Option<Value>,
    /// So many of them are done first, each with its answer.
    plain: usize,
    /// Before the n-th read from now of a path that starts so, this happens.
    change: Option<Change>,
}

impl Default for Forge {
    fn default() -> Self {
        Self {
            task: Task {
                issue: 12,
                branch: BRANCH,
                pr: 40,
            },
            pulls: vec![pull(39, "another")],
            reads: vec![],
            open_items: json!([{"number":40}]),
            timeline: json!([push(81, HEAD)]),
            timeline_unavailable: false,
            status_actions: vec![],
            opening: HEAD,
            ref_updates: vec![],
            activity_actor: 8,
            activity_unavailable: false,
            unseen: false,
            lost_push: None,
            late_branch: false,
            unrelated: 0,
            feed_pages: usize::MAX,
            growing: None,
            growing_push: None,
            pull_unavailable: false,
            posts: 0,
            rejected: None,
            after_create: None,
            lose_reply: false,
            delay_commit: false,
            in_flight: None,
            paged: false,
            fail_page: false,
            unlisted: None,
            fail_after_post: false,
            oversize: false,
            criss_cross: false,
            merges: 0,
            corrupt: false,
            capped: false,
            unavailable: false,
            main: BASE,
            task_refs: None,
            omit: None,
            head: HEAD,
            move_during_compare: false,
            path: "units/demo/src/lib.rs",
            issue: json!({"number":12,"state":"open","labels":[{"name":"unit:demo"}]}),
            actor: 7,
            comments: json!([]),
            statuses: vec![],
            defined: vec!["tier-1", "tier-2", "tier-3"],
            labelled: vec![],
            label_answers: vec![],
            issue_timeline: json!([]),
            written: vec![],
            extra_issues: Default::default(),
            extra_comments: Default::default(),
            extra_timeline: Default::default(),
            write_answers: vec![],
            delay_comment: false,
            late_comment: None,
            plain: 0,
            change: None,
        }
    }
}

fn push(id: u64, head: &str) -> Value {
    json!({"type":"pull_push","id":id,"user":{"id":8},"created_at":DATE,
        "body":json!({"is_force_push":false,"commit_ids":[head]}).to_string()})
}

impl Forge {
    // As Forgejo: a name that the repository does not define is skipped.
    fn add_label(&mut self, input: &Value) -> crate::Result<Reply> {
        let name = input["labels"][0].as_str().unwrap().to_owned();
        assert_eq!(*input, json!({"labels":[name]}));
        self.labelled.push(name.clone());
        let answer = (!self.label_answers.is_empty()).then(|| self.label_answers.remove(0));
        if let Some(Some(status)) = answer {
            return Ok(Reply::new(status, "{}"));
        }
        let pull = self.pulls.iter_mut().find(|p| p["number"] == 40).unwrap();
        let labels = pull["labels"].as_array_mut().unwrap();
        if self.defined.contains(&name.as_str()) {
            labels.push(json!({"id":labels.len() + 1,"name":name}));
        }
        match answer {
            Some(_) => Err(crate::resp("POST", "lost reply")),
            None => Ok(Reply::new(200, json!(labels).to_string())),
        }
    }

    // A comment of the adaptor or a closure. An answer of None: it is done, and the
    // answer is lost.
    fn write(&mut self, method: Method, path: &str, input: &Value) -> crate::Result<Reply> {
        self.written.push(format!("{} {path}", method.as_str()));
        let answer = if self.plain > 0 {
            self.plain -= 1;
            None
        } else {
            (!self.write_answers.is_empty()).then(|| self.write_answers.remove(0))
        };
        if let Some(Some(status)) = answer {
            return Ok(Reply::new(status, "{}"));
        }
        if method == Method::Post {
            let number = path
                .strip_prefix("issues/")
                .unwrap()
                .strip_suffix("/comments")
                .unwrap()
                .parse()
                .unwrap();
            if number == 40 && std::mem::take(&mut self.delay_comment) {
                self.late_comment =
                    Some(json!({"id":90,"user":{"id":self.actor},"body":input["body"]}));
                return Err(crate::resp("write", "lost reply"));
            }
            let comments = match number {
                40 => &mut self.comments,
                41 | 43 => self
                    .extra_comments
                    .entry(number)
                    .or_insert_with(|| json!([])),
                _ => panic!("unexpected write {path}"),
            };
            let rows = comments.as_array_mut().unwrap();
            if number == 40 {
                rows.push(
                    json!({"id":rows.len() + 1,"user":{"id":self.actor},"body":input["body"]}),
                );
            } else {
                let timeline = self
                    .extra_timeline
                    .entry(number)
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                    .unwrap();
                let comment = json!({"id":100 + timeline.len(),"type":"comment","user":{"id":self.actor},"body":input["body"]});
                rows.push(comment.clone());
                timeline.push(comment);
            }
        } else if path == "pulls/40" && input["body"].is_string() {
            self.pulls.iter_mut().find(|p| p["number"] == 40).unwrap()["body"] =
                input["body"].clone();
        } else {
            assert_eq!(*input, json!({"state":"closed"}));
            let (row, number) = match path {
                "issues/12" => (&mut self.issue, 12),
                "issues/41" | "issues/43" => {
                    let number = path["issues/".len()..].parse().unwrap();
                    (
                        self.extra_issues
                            .entry(number)
                            .or_insert_with(|| issue(number)),
                        number,
                    )
                }
                "pulls/40" => (
                    self.pulls.iter_mut().find(|p| p["number"] == 40).unwrap(),
                    40,
                ),
                _ => panic!("unexpected write {path}"),
            };
            row["state"] = json!("closed");
            row["closed_at"] = json!(DATE);
            if number != 40 {
                let rows = match number {
                    12 => &mut self.issue_timeline,
                    _ => self
                        .extra_timeline
                        .entry(number)
                        .or_insert_with(|| json!([])),
                };
                let rows = rows.as_array_mut().unwrap();
                rows.push(
                    json!({"id": 100 + rows.len(), "type":"close", "user":{"id":self.actor}}),
                );
            }
            let open = self.open_items.as_array_mut().unwrap();
            open.retain(|row| row["number"] != number);
        }
        match answer {
            Some(_) => Err(crate::resp("write", "lost reply")),
            None => Ok(Reply::new(201, "{}")),
        }
    }

    fn arrive(&mut self) {
        let rows = self.comments.as_array_mut().unwrap();
        rows.extend(self.late_comment.take());
    }

    fn first_push(&mut self) {
        self.timeline = json!([push(81, HEAD), push(82, NEXT)]);
        self.ref_updates = vec![NEXT];
    }
}

fn activities(f: &Forge) -> Vec<Value> {
    let actor = f.activity_actor;
    let Task { issue, branch, pr } = f.task;
    let action = |id: usize, before: &str, after: &str| {
        json!({"id":id, "op_type":"commit_repo","act_user_id":actor,"ref_name":format!("refs/heads/{branch}"),
            "content":json!({"CompareURL":format!("{REPO}/compare/{before}...{after}"),
                "HeadCommit":{"Sha1":after}}).to_string()})
    };
    let mut feed = vec![
        action(11, BASE, f.opening),
        json!({"id":12, "op_type":"create_pull_request", "act_user_id":7,
            "content":json!([pr.to_string(),format!("Task #{issue}")]).to_string()}),
    ];
    if f.late_branch {
        feed.swap(0, 1);
        feed[0]["id"] = json!(10);
        let mut made = action(11, BASE, BASE);
        made["content"] = json!("");
        feed.insert(1, made);
        feed[2]["id"] = json!(12);
    }
    for _ in 0..f.unrelated {
        let mut other = action(13 + feed.len(), BASE, NEXT);
        other["ref_name"] = json!("refs/heads/other");
        feed.push(other);
    }
    let mut prior = f.opening;
    for i in 0..=f.ref_updates.len() {
        for &(at, op, comment) in &f.status_actions {
            if at == i {
                feed.push(json!({"id":13 + feed.len(), "op_type":op, "act_user_id":7,
                    "content":"[\"40\",\"\"]", "comment_id":comment}));
            }
        }
        if let Some(head) = f.ref_updates.get(i) {
            feed.push(action(13 + feed.len(), prior, head));
            prior = head;
        }
    }
    feed.reverse();
    feed.retain(|row| !f.unseen || row["op_type"] != "commit_repo");
    if let Some(head) = f.lost_push {
        let to = format!("...{head}\"");
        feed.retain(|row| !row["content"].as_str().unwrap().contains(&to));
    }
    feed
}

fn start(bus: &MemoryHub, state: &Arc<StdMutex<Forge>>) -> Arc<Ingress> {
    start_repo(bus, state, "demo")
}

fn start_repo(bus: &MemoryHub, state: &Arc<StdMutex<Forge>>, name: &'static str) -> Arc<Ingress> {
    let shared = state.clone();
    let script = Scripted::handler(API, move |req| {
        let mut f = shared.lock().unwrap();
        assert!(req.authorization.is_some());
        let path = req.url.strip_prefix(API).unwrap();
        if path == "/user" {
            return Ok(Reply::new(200, json!({"id":f.actor}).to_string()));
        }
        let own = [
            format!("/repos/Owner/{name}/"),
            format!("/repos/owner/{name}/"),
        ];
        let path = own.iter().find_map(|own| path.strip_prefix(own)).unwrap();
        let task = f.task;
        // The pull request of a life before.
        let number = path.strip_prefix("pulls/").and_then(|n| n.parse().ok());
        if let Some(number) = number.filter(|n: &u64| *n < task.pr) {
            let found = f.pulls.iter().find(|p| p["number"] == number);
            return Ok(found.map_or_else(
                || Reply::new(404, ""),
                |pull| Reply::new(200, pull.to_string()),
            ));
        }
        let path = task.path(path);
        let path = path.as_str();
        if req.method == Method::Post && path == "issues/40/labels" {
            return f.add_label(req.body.unwrap());
        }
        if req.method == Method::Patch
            || (req.method == Method::Post && path.ends_with("/comments"))
        {
            return f.write(req.method, path, req.body.unwrap());
        }
        if req.method == Method::Post {
            assert_eq!(path, "pulls");
            let input = req.body.unwrap();
            assert_eq!(input["head"], task.branch);
            assert_eq!(input["base"], "main");
            assert_eq!(input["title"], format!("Task #{}", task.issue));
            assert!(!input["body"].as_str().unwrap().contains("#999"));
            f.posts += 1;
            if let Some(rejection) = f.rejected.take() {
                return rejection;
            }
            let mut made = pull(task.pr, task.branch);
            for side in ["base", "head"] {
                made[side]["repo"]["full_name"] = json!(format!("Owner/{name}"));
            }
            made["body"] = input["body"].clone();
            made["title"] = input["title"].clone();
            made["head"]["sha"] = json!(f.opening);
            f.head = f.opening;
            if f.delay_commit {
                f.in_flight = Some(made);
                return Err(crate::resp("POST", "reply lost before commit"));
            }
            f.pulls.push(made.clone());
            if f.lose_reply {
                return Err(crate::resp("POST", "lost reply"));
            }
            if let Some(reply) = f.after_create.take() {
                return Ok(reply);
            }
            if let Some(field) = f.omit {
                made.as_object_mut().unwrap().remove(field);
            }
            return Ok(Reply::new(201, made.to_string()));
        }
        assert_eq!(req.method, Method::Get);
        f.reads.push(path.to_owned());
        if let Some((_, left, change)) = f.change.as_mut().filter(|c| path.starts_with(c.0)) {
            *left -= 1;
            if *left == 0 {
                let change = *change;
                f.change = None;
                change(&mut f);
            }
        }
        let head = f.head;
        if let Some((item, query)) = path.split_once("/timeline?") {
            let empty = json!([]);
            let rows = match item {
                "issues/41" => f.extra_timeline.get(&41).unwrap_or(&empty),
                "issues/43" => f.extra_timeline.get(&43).unwrap_or(&empty),
                "issues/12" => &f.issue_timeline,
                "issues/40" if f.timeline_unavailable => return Ok(Reply::new(503, "")),
                "issues/40" => &f.timeline,
                _ => panic!("unexpected request {path}"),
            };
            return Ok(match rows.as_array() {
                Some(rows) => timeline_page(rows, query),
                None => Reply::new(200, rows.to_string()),
            });
        }
        let value = match path {
            "issues/40/comments?limit=50" => f.comments.clone(),
            "issues/41/comments?limit=50" => f
                .extra_comments
                .get(&41)
                .cloned()
                .unwrap_or_else(|| f.comments.clone()),
            "issues/43/comments?limit=50" => f
                .extra_comments
                .get(&43)
                .cloned()
                .unwrap_or_else(|| json!([])),
            "pulls/41/reviews?page=0" => json!([]),
            "pulls/41" => f.pulls.iter().find(|p| p["number"] == 41).unwrap().clone(),
            _ if path.starts_with("commits/") => {
                let sha = &path["commits/".len()..][..40];
                if path != format!("commits/{sha}/status?limit=50&page=1") {
                    return Ok(Reply::new(200, "{}")
                        .with_header("x-total-count", f.statuses.len().to_string()));
                }
                let rows = f.statuses.iter().enumerate();
                // The count has this one, and the page has not.
                let rows = rows.filter(|(_, status)| **status != "left out");
                let rows =
                    rows.map(|(i, status)| json!({"context":format!("ci/{i}"),"status":status}));
                let rows = rows.collect::<Vec<_>>();
                return Ok(
                    Reply::new(200, json!({"sha":sha,"statuses":rows}).to_string())
                        .with_header("x-total-count", f.statuses.len().to_string()),
                );
            }
            // Somebody deleted it.
            "issues/12" if f.issue.is_null() => return Ok(Reply::new(404, "")),
            "issues/12" => f.issue.clone(),
            "issues?state=open&limit=50" => f.open_items.clone(),
            "issues/41" => f
                .extra_issues
                .get(&41)
                .cloned()
                .unwrap_or_else(|| issue(41)),
            "issues/43" => f
                .extra_issues
                .get(&43)
                .cloned()
                .unwrap_or_else(|| issue(43)),
            "issues/404" => return Ok(Reply::new(404, "")),
            "issues/40" if !f.pulls.iter().any(|p| p["number"] == task.pr) => {
                return Ok(Reply::new(404, ""));
            }
            "issues/40" => json!({"number":task.pr,"pull_request":{}}),
            _ if path.starts_with("activities/feeds?page=") => {
                let page = path["activities/feeds?page=".len()..]
                    .strip_suffix("&limit=50")
                    .unwrap()
                    .parse::<usize>()
                    .unwrap();
                if f.activity_unavailable || page > f.feed_pages {
                    return Ok(Reply::new(503, ""));
                }
                let feed = activities(&f);
                if let Some(total) = f.growing {
                    f.growing = Some(total + 1);
                    let offset = (page - 1) * 50;
                    let rows: Vec<_> = (offset..total.min(offset + 50))
                        .map(|i| {
                            let index = total - i;
                            if f.growing_push == Some(index) {
                                let mut push = feed[0].clone();
                                push["id"] = json!(index + 100);
                                push
                            } else if index <= 2 {
                                feed[feed.len() - index].clone()
                            } else {
                                json!({"id":index + 100,"op_type":"comment_issue"})
                            }
                        })
                        .collect();
                    return Ok(Reply::new(200, json!(rows).to_string())
                        .with_header("x-total-count", total.to_string()));
                }
                // A short feed still takes two pages.
                let size = 50.min(feed.len() - 1).max(1);
                let page = feed.chunks(size).nth(page - 1).unwrap();
                return Ok(Reply::new(200, json!(page).to_string())
                    .with_header("x-total-count", feed.len().to_string()));
            }
            "pulls/40/reviews?page=0" => json!([]),
            // As Forgejo: of any state, and one of several.
            _ if path.starts_with("pulls/main/") => {
                let branch = &path["pulls/main/".len()..];
                if f.fail_after_post && f.posts > 0 {
                    return Ok(Reply::new(503, ""));
                }
                let full = format!("Owner/{name}");
                let found = f.pulls.iter().find(|p| {
                    p["base"]["ref"] == "main"
                        && p["base"]["repo"]["full_name"] == full
                        && p["head"]["ref"] == branch
                        && p["head"]["repo"]["full_name"] == full
                });
                match found {
                    Some(pull) => pull.clone(),
                    None => return Ok(Reply::new(404, "")),
                }
            }
            // As Forgejo: the newest first.
            _ if path.starts_with("pulls?state=all&limit=50") => {
                let page = path.split("&page=").nth(1);
                let page = page.map_or(1, |page| page.parse::<usize>().unwrap());
                if f.fail_after_post && f.posts > 0 || f.fail_page && page == 2 {
                    return Ok(Reply::new(503, ""));
                }
                let listed = |p: &&Value| p["number"].as_u64() != f.unlisted;
                let mut pulls = f.pulls.iter().filter(listed).collect::<Vec<_>>();
                pulls.sort_by_key(|p| std::cmp::Reverse(p["number"].as_u64()));
                let size = if f.paged { 1 } else { 50 };
                let rows = pulls.chunks(size).nth(page - 1).unwrap_or_default();
                return Ok(Reply::new(200, json!(rows).to_string())
                    .with_header("x-total-count", pulls.len().to_string()));
            }
            "pulls/40" if f.pull_unavailable => return Ok(Reply::new(503, "")),
            "pulls/40" => {
                let mut pulls = f.pulls.iter();
                let Some(pull) = pulls.find(|p| p["number"] == task.pr) else {
                    return Ok(Reply::new(404, ""));
                };
                pull.clone()
            }
            "git/refs/pull/40/head" => {
                json!([{"ref":"refs/pull/40/head","object":{"type":"commit","sha":head}}])
            }
            "git/refs/heads/main" if f.task_refs.is_some() => json!([
                {"ref":"refs/heads/main","object":{"type":"commit","sha":f.main}},
                {"ref":"refs/heads/main-next","object":{"type":"commit","sha":NEXT}}
            ]),
            "git/refs/heads/main" => {
                json!([{"ref":&path[4..],"object":{"type":"commit","sha":f.main}}])
            }
            "git/refs/heads/another" => json!([]),
            "git/refs/heads/tasks/demo-12" => {
                if let Some((status, refs)) = &f.task_refs {
                    return Ok(Reply::new(*status, refs.to_string()));
                }
                let name = format!("refs/heads/{}", task.branch);
                json!([{"ref":name,"object":{"type":"commit","sha":head}}])
            }
            _ if path.starts_with("commits?") && f.unavailable => return Ok(Reply::new(503, "")),
            _ if path.starts_with("commits?") && f.capped => {
                let page = path
                    .split("&page=")
                    .nth(1)
                    .unwrap_or("1")
                    .parse::<usize>()
                    .unwrap();
                let commits = (0..50)
                    .map(|i| json!({"sha":format!("{:040x}",page*50+i),"parents":[{"sha":BASE}]}))
                    .collect::<Vec<_>>();
                return Ok(Reply::new(200, json!(commits).to_string())
                    .with_header("x-total-count", "50001"));
            }
            _ if path.starts_with("commits?") && path.contains("&limit=1&") && f.corrupt => {
                return Ok(Reply::new(200, json!([{"sha":BASE}]).to_string()));
            }
            _ if path.starts_with("git/trees/") && f.corrupt => {
                return Ok(Reply::new(200, "<html>Bad gateway</html>"));
            }
            _ if path.starts_with("commits?") && f.criss_cross => {
                let side = "1111111111111111111111111111111111111111";
                if path.contains("&limit=1&") {
                    json!([{"sha":side}])
                } else {
                    json!([{"sha":head,"parents":[{"sha":side},{"sha":NEXT}]}])
                }
            }
            _ if path.starts_with("git/commits/") && f.criss_cross => {
                json!({"sha":BASE,"parents":[]})
            }
            _ if path.starts_with("commits?") && f.merges > 0 => {
                if path.contains("&limit=1&") {
                    if path.contains(&format!("&not={BASE}&")) {
                        json!([])
                    } else {
                        json!([{"sha":BASE}])
                    }
                } else {
                    let mut parents: Vec<Value> = (1..=f.merges)
                        .map(|i| json!({"sha":format!("{i:040x}")}))
                        .collect();
                    parents.push(json!({"sha":BASE}));
                    json!([{"sha":head,"parents":parents}])
                }
            }
            _ if path.starts_with("commits?") => {
                assert!(path.starts_with(&format!("commits?sha={head}&not={BASE}&")));
                json!([{"sha":head,"parents":[{"sha":BASE}]}])
            }
            _ if path.starts_with("git/trees/") => {
                let sha = path.split('/').nth(2).unwrap().split('?').next().unwrap();
                let entries = if sha == BASE || f.path.is_empty() {
                    json!([])
                } else {
                    assert_eq!(sha, head);
                    if f.move_during_compare {
                        f.head = NEXT;
                    }
                    let name = if f.oversize {
                        format!("units/demo/{}", "\"".repeat(524_160))
                    } else {
                        f.path.to_owned()
                    };
                    json!([{"mode":"100644","path":name,"type":"blob","sha":HEAD}])
                };
                json!({"sha":sha,"page":1,"total_count":entries.as_array().unwrap().len(),"tree":entries})
            }
            _ => panic!("unexpected request {path}"),
        };
        let mut reply = Reply::new(200, value.to_string());
        if let Some(list) = value.as_array() {
            reply = reply.with_header("x-total-count", list.len().to_string());
        }
        Ok(reply)
    });
    let mut repo = provider(Arc::new(script));
    repo.repo = name.into();
    let mut ingress = fixture(Arc::new(bus.connect(ROLE)), repo);
    Arc::get_mut(&mut ingress).unwrap().rows = rows(&[name]);
    bind(bus, name, 12, "host-a").now_or_never().unwrap();
    // As at the start of the program. The memory hub answers at once.
    ready::load(&ingress).now_or_never().unwrap().unwrap();
    ingress
}

/// The row of each repository.
pub(super) fn rows(repos: &[&str]) -> ready::Rows {
    let scope = json!([{"label":"unit:{unit}","paths":["units/{unit}/"]}]);
    let row = |repo: &&str| json!({"repo":repo,"writer_id":7,"scope":scope});
    table(repos.iter().map(row).collect())
}

/// The same, and the landing settings say that v3 only follows them.
pub(super) fn following(repos: &[&str]) -> ready::Rows {
    rows(repos).following(followed::Followed::of(repos))
}

pub(super) fn table(rows: Vec<Value>) -> ready::Rows {
    let rows = rows.into_iter().map(serde_json::from_value);
    let rows = rows.collect::<std::result::Result<Vec<_>, _>>();
    // The landing settings are named, as an installed adaptor has them.
    let served = followed::Followed::of(&[]);
    ready::Rows::new(Arc::new(rows.unwrap()), None).following(served)
}

/// The bridge binds the task's worker on a host, unless it has a record.
async fn bind(bus: &MemoryHub, repo: &str, issue: u64, host: &str) {
    let seat = worker(repo, issue);
    let key = format!("doc.bridge.seat.{}", seat.key().unwrap());
    let doc = json!({"seat":seat,"repo":repo,"issue":issue,
        "bindings":[{"number":1,"host":host}]});
    bus.rights(&json!({"unit":"bridge","identity":"bridge","per_host":true}));
    let made = bus.connect("bridge.host-a").doc_create(&key, doc).await;
    assert!(matches!(
        made,
        Ok(_) | Err(hgl_ai_kit::HubError::Conflict { .. })
    ));
}

/// As [`start`], after the repository's row has left the settings.
fn unlisted(bus: &MemoryHub, state: &Arc<StdMutex<Forge>>) -> Arc<Ingress> {
    let mut ingress = start(bus, state);
    Arc::get_mut(&mut ingress).unwrap().rows = rows(&[]);
    ingress
}

async fn apply(ingress: &Ingress, msg: &Message) -> Handled {
    ready::attempt(ingress, msg).await
}

#[tokio::test(start_paused = true)]
async fn the_copy_of_the_issues_reads_a_new_pull_request_whatever_becomes_of_its_ready() {
    let heard = || [("demo".to_owned(), 40)];
    // The branch moves while the pull request is made.
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        opening: NEXT,
        ..Default::default()
    }));
    let service = start(&bus, &state);
    let msg = ready_note(&service);
    assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
    assert_eq!(service.find.take_heard(), heard());
    // The answer is lost, and the next try finds it.
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        lose_reply: true,
        ..Default::default()
    }));
    let service = start(&bus, &state);
    let msg = ready_note(&service);
    assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
    assert!(service.find.take_heard().is_empty());
    // Whether this one binds it or not.
    let _ = apply(&service, &msg).await;
    assert_eq!(service.find.take_heard(), heard());
}

#[tokio::test(start_paused = true)]
async fn first_ready_recovers_lost_create_after_early_webhook_and_restart() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge {
        lose_reply: true,
        ..Default::default()
    }));
    let service = start(&bus, &state);
    let msg = ready_note(&service);
    assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
    assert!(bus.stored().is_empty());
    let hook = || {
        signed(
            "pull_request",
            json!({"repository":{"full_name":REPO},"action":"opened","pull_request":{"number":40}}),
        )
    };
    delivery(&unlisted(&bus, &state), hook()).await.unwrap();
    assert_eq!(
        bus.stored()[1].decode().unwrap().env.about.unwrap().issue,
        None
    );
    drop(service);
    bus.cut("evt.forge.pr", 1);
    assert!(matches!(
        apply(&start(&bus, &state), &msg).await,
        Handled::Stuck(_)
    ));
    let service = start(&bus, &state);
    assert_eq!(apply(&service, &msg).await, Handled::Done);
    assert_eq!(apply(&service, &msg).await, Handled::Done);
    delivery(&service, hook()).await.unwrap();
    let messages = bus
        .stored()
        .iter()
        .map(|s| s.decode().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(messages.len(), 6);
    assert_eq!(bus.sent_calls().len(), 6);
    for i in [0, 3] {
        assert_eq!(
            messages[i].body,
            json!({"kind":"review-threads","blocking":0})
        );
    }
    let bound = &messages[4];
    assert_eq!(bound.body["kind"], "pull-request-opened");
    assert_ne!(messages[1].env.id, bound.env.id);
    let about = bound.env.about.as_ref().unwrap();
    assert_eq!(
        (
            about.repo.as_deref(),
            about.issue,
            about.pr,
            about.head.as_deref()
        ),
        (Some("demo"), Some(12), Some(40), Some(HEAD))
    );
    assert_eq!(bound.body["files"], json!(["units/demo/src/lib.rs"]));
    assert_eq!(bound.body["whole"], true);
    let dir = contracts();
    assert!(
        contract::check(
            &[dir.path().to_owned()],
            "evt.forge.pr.v1",
            &bound.to_json()
        )
        .is_empty()
    );
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn a_binding_whose_answer_is_lost_is_the_task_of_the_risk_document() {
    const DOC: &str = "doc.forge.risk.demo.40";
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let mut service = start(&bus, &state);
    let lost = Arc::new(skip::fault::FailReads::new(service.hub.clone()));
    Arc::get_mut(&mut service).unwrap().hub = lost.clone();
    // The claim, the pull request that was opened, and the binding.
    let key = format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12)));
    let answers = [
        (key.clone(), false),
        (key.clone(), false),
        (key.clone(), true),
    ];
    lost.answers.lock().unwrap().extend(answers);
    let msg = ready_note(&service);
    assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
    let hub = bus.connect(ROLE);
    assert_eq!(hub.doc_get(&key).await.unwrap().unwrap().value["pr"], 40);
    let doc = hub.doc_get(DOC).await.unwrap().unwrap().value;
    assert_eq!(doc["refreshing"]["causes"], json!(["bound"]));
    // The same Ready again, here or after a stop.
    let restarted = start(&bus, &state);
    risk::load(&restarted).await.unwrap();
    for service in [&service, &restarted] {
        assert_eq!(apply(service, &msg).await, Handled::Done);
        let seen = hub.doc_get(DOC).await.unwrap().unwrap().revision;
        let task = risk::Subject::Issue(12);
        let names = [json!("risk-high")];
        let fence = service.docs.risk.before(&hub, "demo", task, &names).await;
        assert!(fence.unwrap().is_some());
        let doc = hub.doc_get(DOC).await.unwrap().unwrap();
        assert!(doc.revision > seen);
        assert_eq!(doc.value["seen"]["labels"][0]["number"], 12);
    }
}

#[tokio::test(start_paused = true)]
async fn later_ready_tracks_the_bound_branch_and_rechecks_live_ownership() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let service = start(&bus, &state);
    let old = ready_note(&service);
    assert_eq!(apply(&service, &old).await, Handled::Done);
    let first = bus.stored()[1].decode().unwrap();
    assert_eq!(first.body["kind"], "pull-request-opened");
    assert_eq!(first.env.about.unwrap().issue, Some(12));
    assert_eq!(first.body["files"], json!(["units/demo/src/lib.rs"]));
    assert_eq!(first.body["whole"], true);
    let mut msg = ready_note(&service);
    msg.body = json!({"text":"older role without branch"});
    let about = msg.env.about.as_mut().unwrap();
    about.head = Some(NEXT.into());
    about.pr = Some(40);
    {
        let mut f = state.lock().unwrap();
        f.head = NEXT;
        f.pulls[1]["head"]["sha"] = json!(NEXT);
        f.first_push();
        f.path = "units/demo/src/new.rs";
    }
    let restarted = start(&bus, &state);
    assert_eq!(apply(&restarted, &msg).await, Handled::Done);
    assert_eq!(apply(&restarted, &msg).await, Handled::Done);
    assert_eq!(apply(&restarted, &old).await, Handled::Done);
    let bound = bus.stored()[4].decode().unwrap();
    assert_eq!(bound.body["kind"], "pull-request-synchronized");
    assert_eq!(bound.body["push"], 82);
    assert_eq!(bound.body["files"], json!(["units/demo/src/new.rs"]));
    assert_eq!(bound.body["whole"], true);
    let dir = contracts();
    assert!(
        contract::check(
            &[dir.path().to_owned()],
            "evt.forge.pr.v1",
            &bound.to_json()
        )
        .is_empty()
    );
    let latest = bound.env.about.unwrap();
    assert_eq!(latest.pr, Some(40));
    assert_eq!(latest.head.as_deref(), Some(NEXT));
    assert_eq!(latest.issue, Some(12));
    for change in ["stamp", "closed", "foreign", "retarget", "paths"] {
        let mut invalid = msg.clone();
        invalid.env.id = change.into();
        {
            let mut f = state.lock().unwrap();
            let mut row = pull(40, BRANCH);
            row["head"]["sha"] = json!(NEXT);
            match change {
                "stamp" => invalid.env.about.as_mut().unwrap().pr = Some(39),
                "closed" => row["state"] = json!("closed"),
                "foreign" => row["user"]["id"] = json!(8),
                "retarget" => row["base"]["ref"] = json!("other"),
                _ => f.path = "units/other/src/main.rs",
            }
            f.pulls[1] = row;
        }
        assert!(
            matches!(apply(&restarted, &invalid).await, Handled::Refused(_)),
            "{change}"
        );
    }
    assert_eq!(bus.stored().len(), 6);
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn no_create_for_stale_foreign_or_ambiguous_ready() {
    for case in [
        "empty",
        "role",
        "sender",
        "branch",
        "stamped",
        "closed",
        "label",
        "paths",
        "escape",
        "moved",
        "stale",
        "foreign",
        "ambiguous",
        "actor",
    ] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let service = start(&bus, &state);
        let mut msg = ready_note(&service);
        {
            let mut f = state.lock().unwrap();
            match case {
                "empty" => msg.body["branch"] = json!(""),
                "role" => msg.env.role = Some("reviewer".into()),
                "sender" => msg.env.sender = "bridge.other".into(),
                "branch" => msg.body["branch"] = json!("another"),
                "stamped" => msg.env.about.as_mut().unwrap().pr = Some(39),
                "closed" => f.issue["state"] = json!("closed"),
                "label" => f.issue["labels"] = json!([]),
                "paths" => f.path = "units/demo2/lib.rs",
                "escape" => f.path = "units/demo/../foreign",
                "stale" => f.head = NEXT,
                "moved" => f.move_during_compare = true,
                "foreign" => f.pulls.push(pull(40, BRANCH)),
                "ambiguous" => {
                    f.pulls.push(pull(40, BRANCH));
                    f.pulls.push(pull(41, BRANCH));
                }
                _ => f.actor = 8,
            }
        }
        assert!(
            matches!(apply(&service, &msg).await, Handled::Refused(_)),
            "{case}"
        );
        assert_eq!(state.lock().unwrap().posts, 0, "{case}");
        assert!(bus.stored().is_empty());
    }
}

// The body that units/roles::note_send::stamp_ready writes before a PR
// exists. evt.roles.ready.v1 requires only `text`.
#[tokio::test(start_paused = true)]
async fn a_ready_without_a_branch_goes_by_the_saved_claims() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let service = start(&bus, &state);
    let mut msg = ready_note(&service);
    msg.body = json!({"text":format!(
        "[claude] Ready: demo#12 at {HEAD}\n\nFamily claude, model claude-opus-5-6. \
         Release tests passed on build b1."
    )});
    let dir = contracts();
    let errors = contract::check(
        &[dir.path().to_owned()],
        "evt.roles.ready.v1",
        &msg.to_json(),
    );
    assert!(errors.is_empty(), "{errors:?}");
    // Nothing names the branch of a task that has no claim yet.
    assert!(matches!(apply(&service, &msg).await, Handled::Refused(_)));
    assert_eq!(state.lock().unwrap().posts, 0);
    // The answer to its create is lost, so only the hub has the claim's branch.
    state.lock().unwrap().lose_reply = true;
    let first = ready_note(&service);
    assert!(matches!(apply(&service, &first).await, Handled::Stuck(_)));
    let service = start(&bus, &state);
    msg.env.id = "again".into();
    assert_eq!(apply(&service, &msg).await, Handled::Done);
    assert_eq!(state.lock().unwrap().posts, 1);
    let bound = bus
        .stored()
        .iter()
        .map(|s| s.decode().unwrap())
        .find(|m| m.body["kind"] == "pull-request-opened")
        .unwrap();
    let about = bound.env.about.unwrap();
    assert_eq!((about.issue, about.pr), (Some(12), Some(40)));
    assert_eq!(about.head.as_deref(), Some(HEAD));
    assert_eq!(bound.body["whole"], true);
}

// The create cases of v2 forge/write/conformance.rs::pull_requests.
// A malformed 201 cannot supply a binding. The next attempt reconciles
// the real PR before considering a write.
#[tokio::test(start_paused = true)]
async fn incomplete_create_reply_requires_independent_recovery() {
    for field in ["head", "number"] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            omit: Some(field),
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let msg = ready_note(&service);
        assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
        assert!(bus.stored().is_empty());
        assert_eq!(apply(&start(&bus, &state), &msg).await, Handled::Done);
        assert_eq!(state.lock().unwrap().posts, 1);
        assert_eq!(
            bus.stored()[0].decode().unwrap().env.about.unwrap().pr,
            Some(40)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn unconfirmed_post_never_adopts_another_writers_pr() {
    for change in ["marker", "author", "fork", "conflict"] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            lose_reply: true,
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let msg = ready_note(&service);
        assert!(matches!(apply(&service, &msg).await, Handled::Stuck(_)));
        {
            let mut f = state.lock().unwrap();
            match change {
                "marker" => f.pulls[1]["body"] = json!("Refs #12"),
                "author" => f.pulls[1]["user"]["id"] = json!(8),
                "fork" => f.pulls[1]["base"]["repo"]["full_name"] = json!("other/demo"),
                _ => f.pulls.push(pull(41, BRANCH)),
            }
        }
        assert!(matches!(
            apply(&start(&bus, &state), &msg).await,
            Handled::Refused(_)
        ));
        assert!(bus.stored().is_empty());
        assert_eq!(state.lock().unwrap().posts, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn ours_requires_a_served_row_and_configured_repository() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let mut ingress = start(&bus, &state);
    Arc::get_mut(&mut ingress).unwrap().rows = table(vec![
        json!({"repo":"demo","writer_id":9}),
        json!({"repo":"missing","writer_id":11}),
    ]);
    let (repo, writer) = ready::ours(&ingress, "demo").unwrap();
    assert_eq!(repo.repo, "demo");
    assert_eq!(writer, 9);
    // A configured row without a matching repository is not ours.
    assert!(ready::ours(&ingress, "missing").is_none());
    // A configured repository without a row is not ours.
    assert!(ready::ours(&unlisted(&bus, &state), "demo").is_none());
    // A followed-only repository is not ours, even with a row and a repository.
    Arc::get_mut(&mut ingress).unwrap().rows = following(&["demo"]);
    assert!(ready::ours(&ingress, "demo").is_none());
}

/// Who writes a comment on PR 40, for the cases that all of them share.
trait Producer: Sized {
    /// Its health check without trouble.
    const QUIET: &'static str;
    /// What it writes once the comment is there.
    const AFTER: &'static [&'static str];

    /// Its event came, and the forge holds the comment back and does not answer.
    async fn begin() -> Self;
    fn state(&self) -> &StdMutex<Forge>;
    /// The time passes, and what is due by then is tried.
    async fn pass(&self, seconds: i64);
    async fn restart(&mut self);
    fn trouble(&self) -> String;

    /// The writes so far: so many comments, and then `after`.
    #[track_caller]
    fn wrote(&self, comments: usize, after: &[&str]) {
        let expected = [vec!["POST issues/40/comments"; comments], after.to_vec()].concat();
        assert_eq!(self.state().lock().unwrap().written, expected);
    }

    #[track_caller]
    fn done(&self, comments: usize) {
        self.wrote(comments, Self::AFTER);
        let f = self.state().lock().unwrap();
        assert_eq!(f.comments.as_array().unwrap().len(), 1);
        drop(f);
        assert_eq!(self.trouble(), Self::QUIET);
    }
}

/// The default `retry_s` of each of them.
const RETRY: i64 = 30;

async fn arrives_late<P: Producer>() {
    let mut rig = P::begin().await;
    rig.pass(RETRY).await;
    rig.restart().await;
    rig.wrote(1, &[]);
    let trouble = rig.trouble();
    assert!(trouble.contains("does not say yet"), "{trouble}");
    rig.state().lock().unwrap().arrive();
    rig.pass(RETRY).await;
    rig.done(1);
}

async fn never_arrives<P: Producer>() {
    let mut rig = P::begin().await;
    let settle = i64::from(WriteFigures::default().settle_s);
    rig.pass(settle - 1).await;
    rig.restart().await;
    rig.wrote(1, &[]);
    rig.pass(RETRY).await;
    rig.done(2);
}

/// The shared cases for the `Rig` of a module: how it is made, the event that makes it
/// comment, and what it writes after the comment.
macro_rules! settles_comments {
    ($rig:expr, $event:expr, $after:expr) => {
        impl Producer for Rig {
            const QUIET: &'static str = QUIET;
            const AFTER: &'static [&'static str] = &$after;

            async fn begin() -> Self {
                let rig = $rig.await;
                rig.forge(|f| f.delay_comment = true);
                rig.hear($event).await;
                rig
            }

            fn state(&self) -> &StdMutex<Forge> {
                &self.state
            }

            async fn pass(&self, seconds: i64) {
                self.clock.advance(chrono::Duration::seconds(seconds));
                self.idle().await;
            }

            async fn restart(&mut self) {
                Rig::restart(self).await;
            }

            fn trouble(&self) -> String {
                Rig::trouble(self)
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_delayed_comment_commit_survives_retry_and_restart_without_a_second_post() {
            arrives_late::<Rig>().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_comment_that_never_arrived_is_sent_again_after_settlement() {
            never_arrives::<Rig>().await;
        }
    };
}

mod branch;
mod claim;
mod closing;
mod feed;
mod follows;
mod landed;
mod life;
mod reads;
mod receipt_text;
mod recovery;
mod refused;
mod standby;
mod taken;
mod tier_label;

pub(super) mod skip;
mod transitions;
