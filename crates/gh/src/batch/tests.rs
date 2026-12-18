#[cfg(feature = "integration-tests")]
use std::process::Command;
#[cfg(feature = "integration-tests")]
use std::sync::Mutex;
#[cfg(feature = "integration-tests")]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "integration-tests")]
use hgl_ai_proto::{
    BatchMemberVerdict, BatchReviewReceipt, HostRecord, Role, Runtime, Seat, SeatRecord, TaskKey,
};
#[cfg(feature = "integration-tests")]
use serde_json::{Value, json};

use super::*;
#[cfg(feature = "integration-tests")]
use crate::exec::Output;
#[cfg(feature = "integration-tests")]
use crate::forge::http::{Method, Reply};
#[cfg(feature = "integration-tests")]
use crate::live_tests::{bus, hub};
#[cfg(feature = "integration-tests")]
use crate::testutil::forgejo::{Fixture, Hook, NoGh};

#[cfg(feature = "integration-tests")]
const REPO: &str = "hgl-ai";
/// The draft the scripted GitHub opens.
#[cfg(feature = "integration-tests")]
const DRAFT: u64 = 99;
/// The draft Forgejo opens: numbered after the three member pull requests.
#[cfg(feature = "integration-tests")]
const FORGEJO_DRAFT: u64 = 4;
#[cfg(feature = "integration-tests")]
const SECRET: &str = concat!("ghp_", "123456789012345678901234567890123456");

#[cfg(feature = "integration-tests")]
fn git(path: &std::path::Path, args: &[&str]) -> String {
    let result = Command::new("git")
        .current_dir(path)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "{args:?}: {:?}", result.stderr);
    String::from_utf8(result.stdout).unwrap().trim().into()
}

#[cfg(feature = "integration-tests")]
struct Repo {
    dir: tempfile::TempDir,
    main: String,
    members: Vec<MemberHead>,
}

#[cfg(feature = "integration-tests")]
impl Repo {
    fn new(paths: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-qb", "main"]);
        for path in paths {
            std::fs::write(dir.path().join(path), "in main\n").unwrap();
        }
        std::fs::write(dir.path().join("shared"), "first\na\nb\nc\nd\nlast\n").unwrap();
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-qm", "base"]);
        let main = git(dir.path(), &["rev-parse", "HEAD"]);
        let mut members = Vec::new();
        for (i, path) in paths.iter().enumerate() {
            let pr = i as u64 + 1;
            git(dir.path(), &["switch", "-qC", &format!("pr-{pr}"), &main]);
            std::fs::write(dir.path().join(path), format!("change {pr}\n")).unwrap();
            git(dir.path(), &["add", "."]);
            git(dir.path(), &["commit", "-qm", "member"]);
            members.push(MemberHead {
                pr,
                head: git(dir.path(), &["rev-parse", "HEAD"]),
            });
        }
        git(dir.path(), &["switch", "-q", "main"]);
        Self { dir, main, members }
    }

    fn url(&self) -> &str {
        self.dir.path().to_str().unwrap()
    }

    #[cfg(feature = "integration-tests")]
    fn head(&self, branch: &str) -> Option<String> {
        branch_head(self.dir.path(), branch)
    }
}

#[cfg(feature = "integration-tests")]
fn branch_head(dir: &std::path::Path, branch: &str) -> Option<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8(out.stdout).unwrap().trim().into())
}

/// The scripted GitHub of the cases that stay on GitHub for #1782.
#[cfg(feature = "integration-tests")]
#[derive(Default)]
struct Writes {
    draft: Option<Value>,
    comments: Vec<Value>,
    creates: usize,
    posts: usize,
    patches: usize,
    check_reads: usize,
    fail: Option<&'static str>,
    /// Every call, and those to a second GitHub profile's API (#920).
    calls: usize,
    profile_calls: usize,
}

#[cfg(feature = "integration-tests")]
enum ReceiptAt {
    Check(usize),
    DraftPost,
}

#[cfg(feature = "integration-tests")]
struct Github<'a> {
    git: &'a Repo,
    settings: &'a Settings,
    writes: Mutex<Writes>,
    moved: AtomicBool,
    green_tip: AtomicBool,
    foreign_writer: AtomicBool,
    receipt: Option<(ReceiptAt, &'a Bus, Note)>,
}

#[cfg(feature = "integration-tests")]
impl<'a> Github<'a> {
    fn new(git: &'a Repo, settings: &'a Settings) -> Self {
        Self {
            git,
            settings,
            writes: Mutex::default(),
            moved: false.into(),
            green_tip: false.into(),
            foreign_writer: false.into(),
            receipt: None,
        }
    }

    fn pull(&self, member: &MemberHead) -> Value {
        let mut response =
            crate::testutil::tiered_pr(self.settings, &member.head, &self.git.main, &["tier-2"]);
        response["number"] = json!(member.pr);
        response["head"]["ref"] = json!(format!("pr-{}", member.pr));
        response["title"] = json!(SECRET);
        if member.pr == 1 && self.moved.load(Ordering::SeqCst) {
            response["head"]["sha"] = json!(self.git.main);
        }
        response
    }

    fn fail_at(&self, stage: &'static str) {
        self.writes.lock().unwrap().fail = Some(stage);
    }
}

#[cfg(feature = "integration-tests")]
impl Gh for Github<'_> {
    fn git_write_token(&self) -> Result<Option<&str>> {
        Ok(None)
    }

    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> Result<Output> {
        let method = args
            .iter()
            .position(|a| a == "-X")
            .map(|i| args[i + 1].as_str());
        if let Some((at, bus, note)) = &self.receipt {
            let send = match at {
                ReceiptAt::Check(read) => {
                    args.iter().any(|arg| arg.contains("/check-runs"))
                        && self.writes.lock().unwrap().check_reads + 1 == *read
                }
                ReceiptAt::DraftPost => {
                    method == Some("POST") && args.iter().any(|arg| arg.ends_with("/pulls"))
                }
            };
            if send {
                bus.send(note).await.unwrap();
            }
        }
        let mut writes = self.writes.lock().unwrap();
        // A second GitHub profile's calls (#920) name its host (REST under its API, GraphQL
        // beside it); they are counted and served as the default API's are.
        let profile = format!("{}/", crate::testutil::PROFILE_API);
        writes.calls += 1;
        if args
            .iter()
            .any(|a| a.starts_with(&format!("{}/", crate::testutil::PROFILE_WEB)))
        {
            writes.profile_calls += 1;
        }
        let rel = |a: &'_ String| -> String { a.strip_prefix(&profile).unwrap_or(a).to_owned() };
        let path = args
            .iter()
            .map(rel)
            .find_map(|a| {
                a.strip_prefix(&format!("repos/{}/", self.settings.full(REPO)))
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| {
                args.iter()
                    .map(rel)
                    .find(|a| a == "graphql" || a == "user" || a.ends_with("/api/graphql"))
                    .map(|a| if a == "user" { a } else { "graphql".into() })
                    .unwrap()
            });
        let path = path.as_str();
        let fail = |writes: &mut Writes, stage: &str| {
            if writes.fail == Some(stage) {
                writes.fail = None;
                true
            } else {
                false
            }
        };
        let error = || {
            Ok(Output {
                ok: false,
                stderr: SECRET.into(),
                ..Default::default()
            })
        };
        let input = || serde_json::from_slice::<Value>(stdin.as_deref().unwrap()).unwrap();
        let value = match (method, path) {
            (Some("POST"), "pulls") => {
                assert!(writes.draft.is_none());
                writes.creates += 1;
                writes.draft = Some(input());
                if fail(&mut writes, "draft-created") {
                    return error();
                }
                json!({"number": DRAFT, "head": {"sha": "1".repeat(40), "ref": input()["head"]}})
            }
            (Some("PATCH"), "pulls/99") => {
                if fail(&mut writes, "before-title") {
                    return error();
                }
                writes.patches += 1;
                writes.draft.as_mut().unwrap()["title"] = input()["title"].clone();
                if fail(&mut writes, "title-written") {
                    return error();
                }
                json!({"number": DRAFT})
            }
            (Some("POST"), path) if path.starts_with("issues/") && path.ends_with("/comments") => {
                let pr = path.split('/').nth(1).unwrap().parse::<u64>().unwrap();
                writes.posts += 1;
                let id = writes.comments.len() + 1;
                writes.comments.push(
                    json!({"id": id, "pr": pr, "user":{"login":self.settings.owner},"body": input()["body"]}),
                );
                if fail(&mut writes, "comment-posted") {
                    return error();
                }
                json!({"id": 1})
            }
            (None, "git/ref/heads/main") => json!({"object": {"sha": self.git.main}}),
            (None, "user") => {
                json!({"login": if self.foreign_writer.load(Ordering::SeqCst) { SECRET } else { &self.settings.owner }})
            }
            (None, "graphql") => {
                json!({"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"pageInfo":{"hasNextPage":false},"nodes":[]},"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}})
            }
            (None, path) if path.starts_with("pulls?") => {
                if fail(&mut writes, "branch-pushed") {
                    return error();
                }
                if let Some(draft) = &writes.draft {
                    let branch = draft["head"].as_str().unwrap();
                    json!([{"number":DRAFT, "body":"", "base":{"ref":"main"},
                        "head":{"ref":branch, "sha":self.git.head(branch).unwrap(),
                            "repo":{"full_name":self.settings.full(REPO)}}}])
                } else {
                    json!([])
                }
            }
            (None, "pulls/99") => {
                let draft = writes.draft.as_ref().unwrap();
                let branch = draft["head"].as_str().unwrap();
                let mut pr = self.pull(&self.git.members[0]);
                pr["number"] = json!(DRAFT);
                pr["draft"] = draft["draft"].clone();
                pr["title"] = draft["title"].clone();
                pr["head"]["ref"] = json!(branch);
                pr["head"]["sha"] = json!(self.git.head(branch).unwrap());
                pr["user"] = json!({"login": self.settings.owner});
                pr
            }
            (None, path)
                if path.starts_with("pulls/") && path.ends_with("/reviews?per_page=100") =>
            {
                json!([])
            }
            (None, path) if path.starts_with("pulls/") => {
                let n: usize = path["pulls/".len()..].parse().unwrap();
                self.pull(&self.git.members[n - 1])
            }
            (None, path) if path.starts_with("compare/") => json!({"files":[
                {"filename":"src/feature.rs","status":"modified","additions":1,"deletions":1}
            ]}),
            (None, path) if path.ends_with("/events?per_page=100") => json!([]),
            (None, path) if path.starts_with("issues/") && path.contains("/comments?") => {
                if fail(&mut writes, "before-comment") {
                    return error();
                }
                let pr: usize = path.split('/').nth(1).unwrap().parse().unwrap();
                let comments: Vec<_> = writes
                    .comments
                    .iter()
                    .filter(|c| c["pr"].as_u64() == Some(pr as u64))
                    .collect();
                json!(comments)
            }
            (None, path) if path.starts_with("issues/") => {
                json!({"number": path.split('/').nth(1).unwrap().parse::<u64>().unwrap(),
                    "labels":[], "pull_request": {},
                    "repository_url": format!("{}/repos/{}", self.settings.resolved_repo(REPO).api_base, self.settings.full(REPO))})
            }
            (None, path) if path.starts_with("commits/") => {
                let sha = path.split('/').nth(1).unwrap();
                if path.contains("check-runs") {
                    writes.check_reads += 1;
                    if writes.check_reads == 4 && fail(&mut writes, "before-branch") {
                        return error();
                    }
                    if fail(&mut writes, "member-pushed") {
                        self.moved.store(true, Ordering::SeqCst);
                    }
                    let green = self.green_tip.load(Ordering::SeqCst)
                        || self.git.members.iter().any(|m| m.head == sha);
                    let checks: Vec<_> = self
                        .settings
                        .gate_rules(REPO)
                        .required_checks
                        .iter()
                        .enumerate()
                        .map(|(i, name)| {
                            json!({
                                "id": i + 1,"name": name, "head_sha": sha, "status": "completed",
                                "conclusion": if green {"success"} else {"failure"},
                            })
                        })
                        .collect();
                    json!({"total_count": checks.len(), "check_runs": checks})
                } else {
                    json!({"sha": sha, "total_count": 0, "statuses":[]})
                }
            }
            _ => panic!("unexpected fake request {args:?}"),
        };
        Ok(Output {
            ok: true,
            stdout: value.to_string(),
            ..Default::default()
        })
    }
}

/// The fixture's `gh`, which must not run, permitting the batch's Git push to the local
/// repository with no token of its own (as the GitHub runner did).
#[cfg(feature = "integration-tests")]
struct LocalPush(NoGh);

#[cfg(feature = "integration-tests")]
impl Gh for LocalPush {
    fn git_write_token(&self) -> Result<Option<&str>> {
        Ok(None)
    }

    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> Result<Output> {
        self.0.exec(args, stdin).await
    }
}

/// The batch repository on Forgejo: each member an open tier-2 pull request on its branch,
/// green at its head. Git reads and pushes go to the local repository, and a pull request
/// the batch opens follows its branch there.
#[cfg(feature = "integration-tests")]
fn forgejo(repo: &Repo) -> Fixture {
    let mut fx = Fixture::new(&[REPO]);
    fx.s.clone_url = repo.url().into();
    let name = fx.s.repo_name(REPO);
    fx.s.resolved_repos.get_mut(&name).unwrap().clone_url = repo.url().into();
    let dir = repo.dir.path().to_owned();
    // The forge's view of each member's change: one line of src/feature.rs replaced.
    let tree = |blob: &str| {
        vec![json!({"path":"src/feature.rs","mode":"100644","type":"blob","sha":blob})]
    };
    let (before, after) = ("e".repeat(40), "f".repeat(40));
    fx.api.set(|r| {
        r.main = repo.main.clone();
        r.labels.insert(1, "tier-2".into());
        r.trees.insert(repo.main.clone(), tree(&before));
        r.blobs.insert(before.clone(), "before\n".into());
        r.blobs.insert(after.clone(), "after\n".into());
        for member in &repo.members {
            r.trees.insert(member.head.clone(), tree(&after));
            let pull = r.pull(member.pr, &member.head);
            pull.title = SECRET.into();
            pull.branch = Some(format!("pr-{}", member.pr));
            pull.files = vec![json!({"filename":"src/feature.rs","status":"modified",
                "additions":1,"deletions":1,"changes":2})];
            r.issue(member.pr).labels.push(1);
        }
        r.refs = Some(Box::new(move |branch| branch_head(&dir, branch)));
    });
    for member in &repo.members {
        checks(&fx, &member.head, true);
    }
    fx
}

/// The required checks at `sha`, all passed or all failed.
#[cfg(feature = "integration-tests")]
fn checks(fx: &Fixture, sha: &str, green: bool) {
    let statuses = fx
        .s
        .gate_rules(REPO)
        .required_checks
        .iter()
        .zip(1..)
        .map(|(name, id)| {
            json!({"id": id, "context": name, "status": if green {"success"} else {"failure"}})
        })
        .collect();
    fx.api.set(|r| r.statuses.insert(sha.into(), statuses));
}

/// The next `method` request to `path` fails, before the forge acts or after it has. Its
/// body is the secret, which no error may echo.
#[cfg(feature = "integration-tests")]
fn fail_next(fx: &Fixture, method: Method, path: &str, after: bool) {
    let full = format!("repos/{}/{path}", fx.s.full(REPO));
    let n = fx
        .api
        .calls()
        .iter()
        .filter(|c| c.method == method && c.path == full)
        .count()
        + 1;
    let reply = Reply::new(500, json!({"message": SECRET}).to_string());
    let hook = if after {
        Hook::After(Box::new(move |_| Ok(reply)))
    } else {
        Hook::Fail(reply)
    };
    fx.api.on(method, path, n, hook);
}

/// The requests of `method` to `path` the fixture recorded, failed attempts included.
#[cfg(feature = "integration-tests")]
fn count(fx: &Fixture, method: Method, path: &str) -> usize {
    let full = format!("repos/{}/{path}", fx.s.full(REPO));
    fx.api
        .calls()
        .iter()
        .filter(|c| c.method == method && c.path == full)
        .count()
}

/// The batch draft made ready for review (`false`) or a draft again, by its WIP prefix.
#[cfg(feature = "integration-tests")]
fn set_draft(fx: &Fixture, draft: bool) {
    fx.api.set(|r| {
        let pull = r.pulls.get_mut(&FORGEJO_DRAFT).unwrap();
        let title = pull.title.trim_start_matches("WIP: ").to_owned();
        pull.title = if draft {
            format!("WIP: {title}")
        } else {
            title
        };
    });
}

#[cfg(feature = "integration-tests")]
async fn register(bus: &Bus, repo: &Repo) {
    let seat = Seat::new("w1").unwrap();
    for member in &repo.members {
        bus.tree_put(&TreeRecord {
            host: "test".into(),
            seat: seat.clone(),
            review: false,
            task: TaskKey {
                repo: REPO.into(),
                issue: member.pr,
            },
            path: "unused".into(),
            branch: Some(format!("pr-{}", member.pr)),
            created_at: hgl_ai_proto::utc_now_stamp(),
            size_bytes: 0,
            families: vec![Family::Kimi],
            class: None,
            class_seq: None,
            class_stream: None,
            created_stream: None,
            seq: None,
            notes_stream: None,
            handoff_seq: None,
            assign_seq: None,
            assign_done_stream: None,
            assign_done_seq: None,
            sequence_start: None,
        })
        .await
        .unwrap();
    }
    bus.host_put(&HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "test".into(),
        bridge: None,
        memcap_gb: 1,
        work_root_free_gb: 1,
        min_free_gb: None,
        free_measured: false,
        updated_at: hgl_ai_proto::utc_now_stamp(),
        accounts_capable: true,
        seats: vec![SeatRecord {
            profile: None,
            seat: Seat::new("r1").unwrap(),
            role: Role::Reviewer,
            runtime: Runtime::Claude,
            family: Family::Claude,
            model: "test".into(),
            effort: None,
            turn: None,
            held: None,
            activity: None,
        }],
        seat_builds: None,
    })
    .await
    .unwrap();
}

#[cfg(feature = "integration-tests")]
fn receipt(s: &Settings, batch: &Batch, findings: &[u64]) -> Note {
    let reviewer = Seat::new("r1").unwrap();
    let body = serde_json::to_string(&BatchReviewReceipt {
        repo: REPO.into(),
        batch: batch.id,
        main: batch.main.clone(),
        tip: batch.tip.clone(),
        reviewer: reviewer.clone(),
        family: Family::Claude,
        model: "test".into(),
        limitations: String::new(),
        members: batch
            .members
            .iter()
            .map(|m| BatchMemberVerdict {
                pr: m.pr,
                head: m.head.clone(),
                evidence: SECRET.into(),
                verdict: if findings.contains(&m.pr) {
                    Verdict::Findings
                } else {
                    Verdict::Clean
                },
            })
            .collect(),
    })
    .unwrap();
    let mut note = Note::new(reviewer, s.controller.clone(), Kind::Receipt, body);
    note.repo = Some(REPO.into());
    note.issue = batch.draft_pr.unwrap();
    note.head = Some(batch.tip.clone());
    note
}

/// #920 (was review finding 1 on #869): a batch of a repository on a second GitHub profile
/// is no longer refused for being off the default GitHub: its draft is opened through that
/// profile's provider, every API call to the profile's host.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn batch_on_a_second_github_profile_writes_through_its_provider() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let repo = Repo::new(&["one", "two", "three"]);
    register(&bus, &repo).await;
    let dir = tempfile::tempdir().unwrap();
    let mut s = crate::testutil::settings();
    s.repos.push(REPO.into());
    s.clone_url = repo.url().into();
    crate::testutil::on_second_github_profile(&mut s, REPO, dir.path());
    // The branch is pushed to the local rehearsal repository (no forge principal).
    s.resolved_repos
        .get_mut(&s.repo_name(REPO))
        .unwrap()
        .clone_url = repo.url().into();
    let gh = Github::new(&repo, &s);
    let batch = open(&gh, &s, &bus, REPO, repo.members.clone(), None, false)
        .await
        .unwrap();
    assert_eq!(batch.draft_pr, Some(DRAFT));
    assert_eq!(
        repo.head("codex/batch-hgl-ai-1").as_deref(),
        Some(batch.tip.as_str())
    );
    let writes = gh.writes.lock().unwrap();
    assert_eq!(writes.creates, 1);
    assert!(writes.profile_calls > 0);
    assert_eq!(
        writes.profile_calls, writes.calls,
        "every call to the profile's API"
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn batch_hold_preserves_until_before_github_access() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let until = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    bus.state_put(state::KEY_HOLD, &until).await.unwrap();
    let fx = Fixture::new(&[REPO]);
    let members = (1..=3)
        .map(|pr| MemberHead {
            pr,
            head: format!("{pr:040x}"),
        })
        .collect();
    let err = fx
        .run(open(&fx.gh, &fx.s, &bus, REPO, members, None, true))
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Held { until: ref actual, .. } if actual == &until),
        "{err}"
    );
    assert!(fx.api.calls().is_empty());
}

#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn batch_orders_two_parent_commits_and_skips_a_conflict() {
    let repo = Repo::new(&["one", "one", "two", "three"]);
    let members: Vec<_> = repo
        .members
        .iter()
        .cloned()
        .map(|at| Member { task: at.pr, at })
        .collect();
    let git = Git::fetch(repo.url(), &repo.main, &members, None)
        .await
        .unwrap();
    let (tip, included) = git.integrate(1, &repo.main, &members).await.unwrap();
    assert_eq!(included.iter().map(|m| m.pr).collect::<Vec<_>>(), [1, 3, 4]);
    git.push(repo.url(), "codex/batch-hgl-ai-1", "", &tip, None)
        .await
        .unwrap();
    let chain = self::git(
        repo.dir.path(),
        &[
            "rev-list",
            "--first-parent",
            "--parents",
            &format!("{}..{tip}", repo.main),
        ],
    );
    let mut previous = tip;
    for (row, member) in chain.lines().zip(included.iter().rev()) {
        let parents: Vec<_> = row.split_whitespace().collect();
        assert_eq!(
            parents,
            [previous.as_str(), parents[1], member.head.as_str()]
        );
        previous = parents[1].into();
    }
    assert_eq!(chain.lines().count(), 3);
    assert_eq!(previous, repo.main);
    let stale = git
        .push(repo.url(), "codex/batch-hgl-ai-1", "", &repo.main, None)
        .await;
    assert!(stale.is_err());
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn batch_restarts_and_carries_only_with_green_ci() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let repo = Repo::new(&["one", "two", "three"]);
    register(&bus, &repo).await;
    let mut s = crate::testutil::settings();
    s.repos.push(REPO.into());
    s.clone_url = repo.url().into();
    let gh = Github::new(&repo, &s);

    let mut reversed = repo.members.clone();
    reversed.reverse();
    let open_batch = || open(&gh, &s, &bus, REPO, reversed.clone(), None, false);
    gh.foreign_writer.store(true, Ordering::SeqCst);
    let err = open_batch().await.unwrap_err().to_string();
    assert!(err.contains("authenticated"));
    assert!(!err.contains(SECRET));
    gh.foreign_writer.store(false, Ordering::SeqCst);

    gh.fail_at("before-branch");
    let (first, second) = tokio::join!(open_batch(), open_batch());
    assert_ne!(
        matches!(first, Err(Error::Locked(_))),
        matches!(second, Err(Error::Locked(_))),
        "{first:?}, {second:?}"
    );
    assert!(first.is_err() && second.is_err());
    assert!(read(&bus, REPO, 1).await.unwrap().draft_pr.is_none());
    assert!(repo.head("codex/batch-hgl-ai-1").is_none());
    for stage in ["branch-pushed", "draft-created"] {
        gh.fail_at(stage);
        let err = open_batch().await.unwrap_err().to_string();
        assert!(!err.contains(SECRET));
        assert!(read(&bus, REPO, 1).await.unwrap().draft_pr.is_none());
    }
    let batch = open_batch().await.unwrap();
    assert_eq!(batch.id, 1);
    assert_eq!(batch.draft_pr, Some(DRAFT));
    assert_eq!(batch.title(), "Batch 1: #1 #2 #3");
    assert_eq!(gh.writes.lock().unwrap().creates, 1);
    // Each member changes one line of its own file: two changed lines, small. A repeated
    // open of the recorded draft reports them as the first did (the list is not recorded).
    let mut small = batch.small.clone();
    small.sort_unstable();
    assert_eq!(small, [(1, 2), (2, 2), (3, 2)]);
    assert_eq!(open_batch().await.unwrap().small, batch.small);
    let good = receipt(&s, &batch, &[1]);
    let mut foreign = good.clone();
    foreign.sender = Seat::new("w1").unwrap();
    bus.send(&foreign).await.unwrap();
    let mut stale = good.clone();
    let mut stale_body: Value = serde_json::from_str(&good.body).unwrap();
    stale_body["members"][1]["head"] = json!(repo.main);
    stale.body = stale_body.to_string();
    bus.send(&stale).await.unwrap();
    assert!(
        review(&gh, &s, &bus, REPO, 1, &batch.tip)
            .await
            .unwrap()
            .is_none()
    );
    bus.send(&good).await.unwrap();
    let tree = bus
        .trees()
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.task.issue == 2)
        .unwrap();
    let mut coauthored = tree.clone();
    coauthored.families.push(Family::Claude);
    bus.tree_put(&coauthored).await.unwrap();
    assert!(
        review(&gh, &s, &bus, REPO, 1, &batch.tip)
            .await
            .unwrap()
            .is_none()
    );
    bus.tree_put(&tree).await.unwrap();
    assert_eq!(
        review(&gh, &s, &bus, REPO, 1, &batch.tip)
            .await
            .unwrap()
            .unwrap()
            .verdict(&repo.members[0]),
        Some(Verdict::Findings)
    );
    gh.writes.lock().unwrap().comments.push(json!({
        "id": 1000, "pr": 1,
        "user": {"login":"foreign"},
        "body": format!(
            "[{}] Sent back: {REPO}#1 at {}\n\nBatch 1 (#99), reviewed at `{}`. Fix the findings on this PR and send Ready for a focused single-PR re-review.\n",
            s.controller_runtime, repo.members[0].head, batch.tip,
        )
    }));
    let drop_member = || drop(&gh, &s, &bus, REPO, 1, &repo.members[0], false);
    for stage in ["comment-posted", "before-title", "title-written"] {
        gh.fail_at(stage);
        let err = drop_member().await.unwrap_err().to_string();
        assert!(!err.contains(SECRET));
        assert!(read(&bus, REPO, 1).await.unwrap().pending.is_some());
        if stage == "comment-posted" {
            // Publish the note, then restart before saving the sent checkpoint.
            let service = Service {
                gh: &gh,
                settings: &s,
                bus: &bus,
                repo: REPO,
            };
            let lock = service.lock().await.unwrap();
            let recorded = read(&bus, REPO, 1).await.unwrap();
            let pending = recorded.pending.as_ref().unwrap();
            gh.fail_at("before-comment");
            assert!(service.sendback(&lock, &recorded, pending).await.is_err());
            service.sendback(&lock, &recorded, pending).await.unwrap();
            lock.release().await;
        }
    }
    let rebuilt = drop_member().await.unwrap();
    assert_ne!(rebuilt.tip, batch.tip);
    assert_eq!(rebuilt.title(), "Batch 1: #2 #3");
    assert_eq!(drop_member().await.unwrap().tip, rebuilt.tip);
    {
        let writes = gh.writes.lock().unwrap();
        assert_eq!((writes.creates, writes.posts, writes.patches), (1, 1, 1));
        assert!(
            !writes.comments[1]["body"]
                .as_str()
                .unwrap()
                .contains(SECRET)
        );
    }
    let notes = bus
        .read_notes(&[Seat::new("w1").unwrap()], 1, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(
        notes[0].note.head.as_deref(),
        Some(repo.members[0].head.as_str())
    );
    assert!(
        review(&gh, &s, &bus, REPO, 1, &rebuilt.tip)
            .await
            .unwrap()
            .is_none()
    );
    gh.green_tip.store(true, Ordering::SeqCst);
    let carried = review(&gh, &s, &bus, REPO, 1, &rebuilt.tip)
        .await
        .unwrap()
        .unwrap();
    assert!(carried.carried);
    assert_eq!(carried.verdict(&repo.members[1]), Some(Verdict::Clean));
    assert_eq!(carried.verdict(&repo.members[0]), None);

    let mut global = s.clone();
    global.global_paths.push("one".into());
    let service = Service {
        gh: &gh,
        settings: &global,
        bus: &bus,
        repo: REPO,
    };
    let git = Git::fetch(repo.url(), &batch.main, &batch.members, None)
        .await
        .unwrap();
    assert!(
        !service
            .prove_drop_paths(
                &git,
                &batch,
                &batch.members[0],
                &rebuilt.members,
                &rebuilt.tip,
                &mut BTreeSet::new(),
            )
            .await
            .unwrap()
    );
}

#[cfg(feature = "integration-tests")]
fn clean_receipt(repo: &Repo, s: &Settings) -> Note {
    let head = &repo.members[0].head;
    let body = json!({"repo":REPO, "pr":1, "head":head,"main":repo.main,"reviewer":"r1",
        "family":"claude","model":"test","verdict":"clean","evidence":"checked","limitations":""});
    let mut note = Note::new(
        Seat::new("r1").unwrap(),
        s.controller.clone(),
        Kind::Receipt,
        body.to_string(),
    );
    note.repo = Some(REPO.into());
    note.issue = 1;
    note.head = Some(head.clone());
    note
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn clean_member_arriving_during_publication_prevents_opening_the_batch() {
    // Three admission checks, then three before pushing and three before opening the draft.
    for (at, pushed, created) in [
        (ReceiptAt::Check(6), false, 0),
        (ReceiptAt::Check(9), true, 0),
        // The draft request is in flight, after the last pre-publication snapshot.
        (ReceiptAt::DraftPost, true, 1),
    ] {
        let Some(hub) = hub() else { return };
        let bus = bus(&hub).await;
        let repo = Repo::new(&["one", "two", "three"]);
        register(&bus, &repo).await;
        let mut s = crate::testutil::settings();
        s.repos.push(REPO.into());
        s.clone_url = repo.url().into();
        let mut gh = Github::new(&repo, &s);
        gh.receipt = Some((at, &bus, clean_receipt(&repo, &s)));
        let err = open(&gh, &s, &bus, REPO, repo.members.clone(), None, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("#1 is clean at"), "{err}");
        assert_eq!(repo.head("codex/batch-hgl-ai-1").is_some(), pushed);
        assert_eq!(gh.writes.lock().unwrap().creates, created);
        assert!(read(&bus, REPO, 1).await.unwrap().draft_pr.is_none());
        assert!(bus.state_get("decisions.log").await.unwrap().is_none());
        let batch = open(
            &gh,
            &s,
            &bus,
            REPO,
            repo.members.clone(),
            Some("coupled"),
            false,
        )
        .await
        .unwrap();
        assert_eq!(batch.draft_pr, Some(DRAFT));
        assert_eq!(gh.writes.lock().unwrap().creates, 1);
        assert_eq!(read(&bus, REPO, 1).await.unwrap().draft_pr, Some(DRAFT));
        assert!(
            bus.state_get("decisions.log")
                .await
                .unwrap()
                .unwrap()
                .value
                .contains("coupled")
        );
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn clean_member_needs_a_known_author_family() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let repo = Repo::new(&["one", "two", "three"]);
    register(&bus, &repo).await;
    let mut tree = bus
        .trees()
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.task.issue == 1)
        .unwrap();
    tree.families.clear();
    bus.tree_put(&tree).await.unwrap();
    let mut s = crate::testutil::settings();
    s.repos.push(REPO.into());
    s.clone_url = repo.url().into();
    let gh = Github::new(&repo, &s);
    bus.send(&clean_receipt(&repo, &s)).await.unwrap();
    let service = Service {
        gh: &gh,
        settings: &s,
        bus: &bus,
        repo: REPO,
    };
    let member = Member {
        at: repo.members[0].clone(),
        task: 1,
    };
    let pr = service.current_member(&member).await.unwrap();
    let reviews = crate::gate::clean::Reviews::read(&bus, &s, REPO)
        .await
        .unwrap();
    let err = reviews
        .clean(
            &crate::forge::for_repo(&gh, &s, REPO).unwrap(),
            repo.dir.path(),
            &repo.main,
            &pr,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("no author family recorded for #1"),
        "{err}"
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn clean_member_requires_an_exception_before_publication() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let repo = Repo::new(&["one", "two", "three"]);
    register(&bus, &repo).await;
    let mut s = crate::testutil::settings();
    s.repos.push(REPO.into());
    s.clone_url = repo.url().into();
    let gh = Github::new(&repo, &s);
    let head = &repo.members[0].head;
    bus.send(&clean_receipt(&repo, &s)).await.unwrap();
    let attempt = |reason, dry| open(&gh, &s, &bus, REPO, repo.members.clone(), reason, dry);
    let err = attempt(None, false).await.unwrap_err();
    assert!(
        err.to_string().contains(&format!("#1 is clean at {head}")),
        "{err}"
    );
    assert!(repo.head("codex/batch-hgl-ai-1").is_none());
    attempt(Some("coupled"), true).await.unwrap();
    assert!(bus.state_get("decisions.log").await.unwrap().is_none());
    for _ in 0..2 {
        let batch = attempt(Some("coupled"), false).await.unwrap();
        assert_eq!(batch.draft_pr, Some(DRAFT));
    }
    let log = bus.state_get("decisions.log").await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1);
    assert!(log.contains(&format!("#1@{head}: coupled")));
    let mut s = s.clone();
    s.gates.entry(REPO.into()).or_default().batch_landing = true;
    open(&gh, &s, &bus, REPO, repo.members.clone(), None, true)
        .await
        .unwrap();
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn batch_refuses_push_between_member_checks_and_publication() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let repo = Repo::new(&["one", "two", "three"]);
    register(&bus, &repo).await;
    let fx = forgejo(&repo);
    let gh = LocalPush(fx.gh.clone());
    // #1 is pushed during the first member check.
    let api = fx.api.clone();
    let main = repo.main.clone();
    fx.api.on(
        Method::Get,
        &format!("commits/{}/status", repo.members[0].head),
        1,
        Hook::Before(Box::new(move || {
            api.set(|r| r.pulls.get_mut(&1).unwrap().head = main)
        })),
    );
    let err = fx
        .run(open(
            &gh,
            &fx.s,
            &bus,
            REPO,
            repo.members.clone(),
            None,
            false,
        ))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("#1 changed head"), "{err}");
    assert!(repo.head("codex/batch-hgl-ai-1").is_none());
    assert_eq!(count(&fx, Method::Post, "pulls"), 0);
}

#[tokio::test]
#[cfg(feature = "integration-tests")]
async fn batch_rejects_stacked_members_in_either_order() {
    let mut repo = Repo::new(&["one", "two", "three", "four"]);
    git(repo.dir.path(), &["switch", "-q", "pr-1"]);
    git(repo.dir.path(), &["merge", "-q", "--no-edit", "pr-2"]);
    repo.members[0].head = git(repo.dir.path(), &["rev-parse", "HEAD"]);
    let mut members: Vec<_> = repo
        .members
        .iter()
        .cloned()
        .map(|at| Member { task: at.pr, at })
        .collect();
    let git = Git::fetch(repo.url(), &repo.main, &members, None)
        .await
        .unwrap();
    for _ in 0..2 {
        let err = git.integrate(1, &repo.main, &members).await.unwrap_err();
        assert!(
            err.to_string().contains("contains another member's head"),
            "{err}"
        );
        members.swap(0, 1);
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn batch_can_drop_several_findings_and_review_an_undrafted_tip() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    // Both findings touch "shared", but their changes merge cleanly.
    let mut repo = Repo::new(&["one", "two", "three"]);
    for (index, text) in [
        "new first\na\nb\nc\nd\nlast\n",
        "first\na\nb\nc\nd\nnew last\n",
    ]
    .into_iter()
    .enumerate()
    {
        git(
            repo.dir.path(),
            &["switch", "-q", &format!("pr-{}", index + 1)],
        );
        std::fs::write(repo.dir.path().join("shared"), text).unwrap();
        git(repo.dir.path(), &["add", "shared"]);
        git(repo.dir.path(), &["commit", "-qm", "edit shared file"]);
        repo.members[index].head = git(repo.dir.path(), &["rev-parse", "HEAD"]);
    }
    git(repo.dir.path(), &["switch", "-q", "main"]);
    register(&bus, &repo).await;
    let fx = forgejo(&repo);
    let gh = LocalPush(fx.gh.clone());
    let s = &fx.s;
    let batch = fx
        .run(open(&gh, s, &bus, REPO, repo.members.clone(), None, false))
        .await
        .unwrap();
    checks(&fx, &batch.tip, false);
    bus.send(&receipt(s, &batch, &[1, 2])).await.unwrap();
    let review_at = async |tip: &str| fx.run(review(&gh, s, &bus, REPO, 1, tip)).await;
    let drop_member = |n: usize| fx.run(drop(&gh, s, &bus, REPO, 1, &repo.members[n], false));

    set_draft(&fx, false);
    assert_eq!(
        review_at(&batch.tip)
            .await
            .unwrap()
            .unwrap()
            .verdict(&repo.members[1]),
        Some(Verdict::Findings)
    );
    assert!(drop_member(0).await.is_err());
    set_draft(&fx, true);

    let first = drop_member(0).await.unwrap();
    assert!(!first.carry_candidate());
    checks(&fx, &first.tip, true);
    assert!(review_at(&first.tip).await.unwrap().is_none());
    let second = drop_member(1).await.unwrap();
    assert!(second.carry_candidate());
    checks(&fx, &second.tip, true);
    set_draft(&fx, false);
    let carried = review_at(&second.tip).await.unwrap().unwrap();
    assert!(carried.carried);
    assert_eq!(carried.verdict(&repo.members[2]), Some(Verdict::Clean));
    assert_eq!(carried.verdict(&repo.members[1]), None);
    let posts = count(&fx, Method::Post, "issues/1/comments")
        + count(&fx, Method::Post, "issues/2/comments");
    assert_eq!(posts, 2);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn batch_replays_a_commented_drop_after_member_moves_and_old_head_is_pruned() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let repo = Repo::new(&["one", "two", "three"]);
    register(&bus, &repo).await;
    let fx = forgejo(&repo);
    let gh = LocalPush(fx.gh.clone());
    let s = &fx.s;
    let batch = fx
        .run(open(&gh, s, &bus, REPO, repo.members.clone(), None, false))
        .await
        .unwrap();
    bus.send(&receipt(s, &batch, &[1])).await.unwrap();

    let drop_member = || fx.run(drop(&gh, s, &bus, REPO, 1, &repo.members[0], false));
    fail_next(&fx, Method::Post, "issues/1/comments", true);
    assert!(
        drop_member()
            .await
            .unwrap_err()
            .to_string()
            .contains("could not post batch sendback")
    );
    fx.api
        .set(|r| r.pulls.get_mut(&1).unwrap().head = repo.main.clone());
    git(
        repo.dir.path(),
        &["update-ref", "refs/heads/pr-1", &repo.main],
    );
    fail_next(&fx, Method::Patch, &format!("pulls/{FORGEJO_DRAFT}"), false);
    assert!(
        drop_member()
            .await
            .unwrap_err()
            .to_string()
            .contains("could not update batch draft title")
    );
    git(
        repo.dir.path(),
        &["reflog", "expire", "--expire=now", "--all"],
    );
    git(repo.dir.path(), &["gc", "--prune=now"]);
    let old = Command::new("git")
        .current_dir(repo.dir.path())
        .args(["cat-file", "-e", &repo.members[0].head])
        .output()
        .unwrap();
    assert!(!old.status.success(), "old member head is still available");

    let rebuilt = drop_member().await.unwrap();
    assert_eq!(rebuilt.title(), "Batch 1: #2 #3");
    assert!(rebuilt.pending.is_none());
    assert_eq!(count(&fx, Method::Post, "issues/1/comments"), 1);
    let notes = bus
        .read_notes(&[Seat::new("w1").unwrap()], 1, 10, Duration::ZERO)
        .await
        .unwrap();
    assert!(
        notes.is_empty(),
        "no note should be published at a superseded head"
    );
}

/// r6 5868 item 4 and #920: the preflight checks the login of the repository provider's
/// writer, and the Git push is made as that same principal (its own credential where it has
/// one); on a second GitHub profile both are that profile's. A remote, profile or provider it
/// cannot push to as that principal is `cannot satisfy` before any request.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn batch_checks_the_account_that_writes() {
    use crate::testutil::{PROFILE_API, PROFILE_TOKEN, on_forgejo, on_second_github_profile};
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let base = {
        let mut s = crate::testutil::settings();
        s.repos.push(REPO.into());
        s.clone_url = format!("https://github.com/{}.git", s.full(REPO));
        s
    };
    let writer = base.note_authors[0].clone();
    let user = |login: &str| {
        crate::exec::fake::FakeGh::default().on("user", &json!({"login": login}).to_string())
    };
    let preflight = async |s: &Settings, gh: &crate::exec::fake::FakeGh| {
        let service = Service {
            gh,
            settings: s,
            bus: &bus,
            repo: REPO,
        };
        let checked = service.writer_preflight().await;
        checked.and_then(|()| service.push_credential())
    };
    let unsupported = |r: Result<Option<String>>| {
        assert!(matches!(r, Err(Error::Unsupported(_))), "{r:?}");
    };

    // The executor's principal at the default API: its login and its push.
    let gh = user(&writer);
    assert_eq!(preflight(&base, &gh).await.unwrap(), None);
    let tokens = gh.recorded_tokens();
    assert!(!tokens.is_empty());
    assert!(tokens.iter().all(|(_, t)| t.is_none()), "{tokens:?}");
    // A writer who is not a note author is refused.
    assert!(preflight(&base, &user("stranger")).await.is_err());

    // The repository's own credential (#831): the login read, the API writes and the push are
    // all made as it, one principal.
    let dir = tempfile::tempdir().unwrap();
    let mut own = base.clone();
    let token = dir.path().join("own.token");
    std::fs::write(&token, "own-writer-token\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    own.repo_credentials.insert(
        REPO.into(),
        crate::forge::RoleCredential {
            role: None,
            token_file: Some(token),
            landing_token_file: None,
        },
    );
    let gh = user(&writer);
    assert_eq!(
        preflight(&own, &gh).await.unwrap().as_deref(),
        Some("own-writer-token")
    );
    let tokens = gh.recorded_tokens();
    assert!(!tokens.is_empty());
    assert!(
        tokens
            .iter()
            .all(|(_, t)| t.as_deref() == Some("own-writer-token")),
        "{tokens:?}"
    );

    // r6 5984 finding 2: the Git push must reach this repository; an SSH, other-repository
    // or other-host destination is refused before any request.
    for url in [
        format!("git@github.com:{}.git", base.full(REPO)),
        "https://github.com/someone/else.git".to_string(),
        format!("https://git.example.test/{}.git", base.full(REPO)),
    ] {
        let mut s = base.clone();
        s.clone_url = url.clone();
        let gh = user(&writer);
        unsupported(preflight(&s, &gh).await);
        assert!(gh.calls().is_empty(), "{url}");
    }

    // A second GitHub profile: its writer's login, read from its API with its credential,
    // and its push made with that credential.
    let mut profile = base.clone();
    on_second_github_profile(&mut profile, REPO, dir.path());
    let gh = user(&writer);
    assert_eq!(
        preflight(&profile, &gh).await.unwrap().as_deref(),
        Some(PROFILE_TOKEN)
    );
    let tokens = gh.recorded_tokens();
    assert!(!tokens.is_empty());
    for (call, token) in &tokens {
        assert!(call.contains(PROFILE_API), "{call}");
        assert_eq!(token.as_deref(), Some(PROFILE_TOKEN), "{call}");
    }
    // That profile without its own credential has no known principal for a push.
    profile.repo_credentials.clear();
    let gh = user(&writer);
    unsupported(preflight(&profile, &gh).await);
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());

    // Forgejo: its provider answers that it cannot push as its writer; nothing goes to GitHub.
    let mut forgejo = base.clone();
    on_forgejo(&mut forgejo, REPO, dir.path());
    let gh = user(&writer);
    unsupported(preflight(&forgejo, &gh).await);
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

#[cfg(feature = "integration-tests")]
/// A repository whose member `n` adds `lines[n - 1]` lines in a file of its own.
fn sized_repo(lines: &[usize]) -> Repo {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-qb", "main"]);
    std::fs::write(dir.path().join("base"), "base\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-qm", "base"]);
    let main = git(dir.path(), &["rev-parse", "HEAD"]);
    let mut members = Vec::new();
    for (i, n) in lines.iter().enumerate() {
        let pr = i as u64 + 1;
        git(dir.path(), &["switch", "-qC", &format!("pr-{pr}"), &main]);
        std::fs::write(dir.path().join(format!("m{pr}")), "x\n".repeat(*n)).unwrap();
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-qm", "member"]);
        members.push(MemberHead {
            pr,
            head: git(dir.path(), &["rev-parse", "HEAD"]),
        });
    }
    git(dir.path(), &["switch", "-q", "main"]);
    Repo { dir, main, members }
}

#[cfg(feature = "integration-tests")]
async fn small_of(repo: &Repo, limit: u64) -> Vec<(u64, u64)> {
    let members: Vec<_> = repo
        .members
        .iter()
        .cloned()
        .map(|at| Member { task: at.pr, at })
        .collect();
    let git = Git::fetch(repo.url(), &repo.main, &members, None)
        .await
        .unwrap();
    small_members(&git, &repo.main, &members, limit)
        .await
        .unwrap()
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn batch_open_names_each_small_member_and_keeps_it() {
    let repo = sized_repo(&[40, 41, 3]);
    assert_eq!(small_of(&repo, 40).await, [(1, 40), (3, 3)]);
    // A per-repository limit, and 0 turns smallness off: today's behaviour.
    assert_eq!(small_of(&repo, 3).await, [(3, 3)]);
    assert!(small_of(&repo, 0).await.is_empty());
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn batch_small_count_follows_a_moved_head() {
    let repo = sized_repo(&[40]);
    assert_eq!(small_of(&repo, 40).await, [(1, 40)]);
    // The member grows by one line: the new head, counted again, is not small.
    git(repo.dir.path(), &["switch", "-q", "pr-1"]);
    std::fs::write(repo.dir.path().join("m1"), "x\n".repeat(41)).unwrap();
    git(repo.dir.path(), &["commit", "-qam", "grow"]);
    let head = git(repo.dir.path(), &["rev-parse", "HEAD"]);
    let moved = Repo {
        members: vec![MemberHead { pr: 1, head }],
        ..repo
    };
    assert!(small_of(&moved, 40).await.is_empty());
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn batch_counts_deleted_lines_too() {
    let repo = sized_repo(&[]);
    let dir = repo.dir.path();
    std::fs::write(dir.join("big"), "y\n".repeat(30)).unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "big on main"]);
    let main = git(dir, &["rev-parse", "HEAD"]);
    git(dir, &["switch", "-qC", "pr-2", &main]);
    std::fs::write(dir.join("big"), "z\n".repeat(11)).unwrap();
    git(dir, &["commit", "-qam", "shrink"]);
    let head = git(dir, &["rev-parse", "HEAD"]);
    git(dir, &["switch", "-q", "main"]);
    let repo = Repo {
        main,
        members: vec![MemberHead { pr: 2, head }],
        ..repo
    };
    // 11 added and 30 deleted: 41 lines, not small; at 41 it is.
    assert!(small_of(&repo, 40).await.is_empty());
    assert_eq!(small_of(&repo, 41).await, [(2, 41)]);
}

/// The unit-tier boundary cases take counts, not a Git repository (hgl-ai#305).
#[test]
fn small_among_applies_the_limit_to_additions_plus_deletions() {
    let counts = [(1, 40, 0), (2, 41, 0), (3, 25, 15), (4, 25, 16), (5, 0, 0)];
    assert_eq!(small_among(&counts, 40), [(1, 40), (3, 40), (5, 0)]);
    // A per-repository limit; 0 turns smallness off, so every batch is as it was.
    assert_eq!(small_among(&counts, 25), [(5, 0)]);
    assert!(small_among(&counts, 0).is_empty());
}

#[test]
fn small_notes_name_the_member_and_its_lines() {
    let mut batch = Batch {
        id: 1,
        main: "m".into(),
        tip: "t".into(),
        members: Vec::new(),
        omitted: Vec::new(),
        draft_pr: None,
        dropped: Vec::new(),
        reviewer_families: Vec::new(),
        requested: Vec::new(),
        drop_source: None,
        pending: None,
        small: vec![(7, 12)],
    };
    assert_eq!(
        batch.small_notes(),
        ["#7 is small (12 lines): it does not have to wait for this batch"]
    );
    // The count is not recorded: the batch round-trips without it.
    let again: Batch = serde_json::from_str(&serde_json::to_string(&batch).unwrap()).unwrap();
    assert!(again.small.is_empty());
    batch.small.clear();
    assert!(batch.small_notes().is_empty());
}
