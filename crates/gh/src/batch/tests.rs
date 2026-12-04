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
use crate::live_tests::{bus, hub};

#[cfg(feature = "integration-tests")]
const REPO: &str = "hgl-ai";
#[cfg(feature = "integration-tests")]
const DRAFT: u64 = 99;
#[cfg(feature = "integration-tests")]
const SECRET: &str = concat!("ghp_", "123456789012345678901234567890123456");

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

struct Repo {
    dir: tempfile::TempDir,
    main: String,
    members: Vec<MemberHead>,
}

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
        let out = Command::new("git")
            .current_dir(self.dir.path())
            .args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap().trim().into())
    }
}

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
}

#[cfg(feature = "integration-tests")]
struct Github<'a> {
    git: &'a Repo,
    settings: &'a Settings,
    writes: Mutex<Writes>,
    moved: AtomicBool,
    green_tip: AtomicBool,
    foreign_writer: AtomicBool,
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
        let mut writes = self.writes.lock().unwrap();
        let method = args
            .iter()
            .position(|a| a == "-X")
            .map(|i| args[i + 1].as_str());
        let path = args
            .iter()
            .find_map(|a| a.strip_prefix(&format!("repos/{}/", self.settings.full(REPO))))
            .unwrap_or_else(|| {
                args.iter()
                    .find(|a| *a == "graphql" || *a == "user")
                    .unwrap()
            });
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
                    "repository_url": format!("https://api.github.com/repos/{}", self.settings.full(REPO))})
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
            families: vec![Family::Gpt],
            class: None,
            class_seq: None,
            seq: None,
            handoff_seq: None,
            assign_done_seq: None,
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
        }],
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
    note.issue = DRAFT;
    note.head = Some(batch.tip.clone());
    note
}

/// Review finding 1 on #869: a batch of a repository whose forge is not the default GitHub is
/// refused before its intent is saved or a branch is pushed, not after a push the draft's
/// creation could not follow.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn batch_on_another_forge_is_refused_before_any_intent_or_push() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let repo = Repo::new(&["one", "two", "three"]);
    register(&bus, &repo).await;
    let mut s = crate::testutil::settings();
    s.repos.push(REPO.into());
    s.clone_url = repo.url().into();
    s.resolved_repos.insert(
        s.repo_name(REPO),
        crate::forge::ResolvedRepo::new(
            REPO,
            crate::forge::ForgeProvider::Github,
            s.owner.clone(),
            "https://ghe.example/web",
            "https://ghe.example/service/v3",
            repo.url(),
        ),
    );
    let gh = Github::new(&repo, &s);
    let err = open(&gh, &s, &bus, REPO, repo.members.clone(), false)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Unsupported(_)), "{err:?}");
    assert!(read(&bus, REPO, 1).await.is_err(), "no intent was saved");
    assert!(repo.head("codex/batch-hgl-ai-1").is_none(), "no push");
    assert_eq!(gh.writes.lock().unwrap().creates, 0);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn batch_hold_preserves_until_before_github_access() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let until = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    bus.state_put(state::KEY_HOLD, &until).await.unwrap();
    let mut s = crate::testutil::settings();
    s.repos.push(REPO.into());
    let gh = crate::exec::fake::FakeGh::default();
    let members = (1..=3)
        .map(|pr| MemberHead {
            pr,
            head: format!("{pr:040x}"),
        })
        .collect();
    let err = open(&gh, &s, &bus, REPO, members, true).await.unwrap_err();
    assert!(
        matches!(err, Error::Held { until: ref actual, .. } if actual == &until),
        "{err}"
    );
    assert!(gh.calls().is_empty());
}

#[tokio::test]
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
    let open_batch = || open(&gh, &s, &bus, REPO, reversed.clone(), false);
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
#[tokio::test]
async fn batch_refuses_push_between_member_checks_and_publication() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let repo = Repo::new(&["one", "two", "three"]);
    register(&bus, &repo).await;
    let mut s = crate::testutil::settings();
    s.repos.push(REPO.into());
    s.clone_url = repo.url().into();
    let gh = Github::new(&repo, &s);
    gh.fail_at("member-pushed");
    let err = open(&gh, &s, &bus, REPO, repo.members.clone(), false)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("#1 changed head"), "{err}");
    assert!(repo.head("codex/batch-hgl-ai-1").is_none());
    assert_eq!(gh.writes.lock().unwrap().creates, 0);
}

#[tokio::test]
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
    let mut s = crate::testutil::settings();
    s.repos.push(REPO.into());
    s.clone_url = repo.url().into();
    let gh = Github::new(&repo, &s);
    let batch = open(&gh, &s, &bus, REPO, repo.members.clone(), false)
        .await
        .unwrap();
    bus.send(&receipt(&s, &batch, &[1, 2])).await.unwrap();

    gh.writes.lock().unwrap().draft.as_mut().unwrap()["draft"] = json!(false);
    assert_eq!(
        review(&gh, &s, &bus, REPO, 1, &batch.tip)
            .await
            .unwrap()
            .unwrap()
            .verdict(&repo.members[1]),
        Some(Verdict::Findings)
    );
    assert!(
        drop(&gh, &s, &bus, REPO, 1, &repo.members[0], false)
            .await
            .is_err()
    );
    gh.writes.lock().unwrap().draft.as_mut().unwrap()["draft"] = json!(true);

    let first = drop(&gh, &s, &bus, REPO, 1, &repo.members[0], false)
        .await
        .unwrap();
    assert!(!first.carry_candidate());
    gh.green_tip.store(true, Ordering::SeqCst);
    assert!(
        review(&gh, &s, &bus, REPO, 1, &first.tip)
            .await
            .unwrap()
            .is_none()
    );
    let second = drop(&gh, &s, &bus, REPO, 1, &repo.members[1], false)
        .await
        .unwrap();
    assert!(second.carry_candidate());
    gh.writes.lock().unwrap().draft.as_mut().unwrap()["draft"] = json!(false);
    let carried = review(&gh, &s, &bus, REPO, 1, &second.tip)
        .await
        .unwrap()
        .unwrap();
    assert!(carried.carried);
    assert_eq!(carried.verdict(&repo.members[2]), Some(Verdict::Clean));
    assert_eq!(carried.verdict(&repo.members[1]), None);
    assert_eq!(gh.writes.lock().unwrap().posts, 2);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn batch_replays_a_commented_drop_after_member_moves_and_old_head_is_pruned() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let repo = Repo::new(&["one", "two", "three"]);
    register(&bus, &repo).await;
    let mut s = crate::testutil::settings();
    s.repos.push(REPO.into());
    s.clone_url = repo.url().into();
    let gh = Github::new(&repo, &s);
    let batch = open(&gh, &s, &bus, REPO, repo.members.clone(), false)
        .await
        .unwrap();
    bus.send(&receipt(&s, &batch, &[1])).await.unwrap();

    let drop_member = || drop(&gh, &s, &bus, REPO, 1, &repo.members[0], false);
    gh.fail_at("comment-posted");
    assert!(
        drop_member()
            .await
            .unwrap_err()
            .to_string()
            .contains("could not post batch sendback")
    );
    gh.moved.store(true, Ordering::SeqCst);
    git(
        repo.dir.path(),
        &["update-ref", "refs/heads/pr-1", &repo.main],
    );
    gh.fail_at("before-title");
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
    assert_eq!(gh.writes.lock().unwrap().posts, 1);
    let notes = bus
        .read_notes(&[Seat::new("w1").unwrap()], 1, 10, Duration::ZERO)
        .await
        .unwrap();
    assert!(
        notes.is_empty(),
        "no note should be published at a superseded head"
    );
}

/// r6 5868 item 4: the account checked is the one whose writes the batch makes (the
/// executor's own login, not a repository read credential), and a repository resolved to
/// another API is refused before any request.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn batch_checks_the_account_that_writes() {
    let Some(hub) = hub() else { return };
    let bus = bus(&hub).await;
    let mut s = crate::testutil::settings();
    s.repos.push(REPO.into());
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("read.token");
    std::fs::write(&token, "reader-token\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    s.repo_credentials.insert(
        REPO.into(),
        crate::forge::RoleCredential {
            role: None,
            token_file: Some(token),
            landing_token_file: None,
        },
    );
    let writer = s.note_authors[0].clone();
    let gh = crate::exec::fake::FakeGh::default().on("user", &json!({"login": writer}).to_string());
    let service = Service {
        gh: &gh,
        settings: &s,
        bus: &bus,
        repo: REPO,
    };
    // With a repository write credential (#831), the API writes are made as that credential
    // while the Git push authenticates as the executor: refused before any request.
    assert!(service.github_writer().await.is_err());
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    s.repo_credentials.remove(REPO);
    let gh = crate::exec::fake::FakeGh::default().on("user", &json!({"login": writer}).to_string());
    let service = Service {
        gh: &gh,
        settings: &s,
        bus: &bus,
        repo: REPO,
    };
    service.github_writer().await.unwrap();
    let tokens = gh.recorded_tokens();
    assert!(!tokens.is_empty());
    assert!(
        tokens.iter().all(|(_, token)| token.is_none()),
        "{tokens:?}"
    );

    let mut elsewhere = s.resolved_repo(REPO);
    elsewhere.api_base = "https://forge.example.test/api/v3".into();
    s.resolved_repos.insert(REPO.into(), elsewhere);
    let gh = crate::exec::fake::FakeGh::default();
    let service = Service {
        gh: &gh,
        settings: &s,
        bus: &bus,
        repo: REPO,
    };
    assert!(service.github_writer().await.is_err());
    assert!(gh.calls().is_empty());

    // r6 5984 finding 2: the Git push must reach this repository with the API writer's
    // credential; an SSH or other-repository destination is refused before any request.
    s.resolved_repos.remove(REPO);
    for url in [
        format!("git@github.com:{}.git", s.full(REPO)),
        "https://github.com/someone/else.git".to_string(),
        format!("https://git.example.test/{}.git", s.full(REPO)),
    ] {
        s.clone_url = url.clone();
        let gh =
            crate::exec::fake::FakeGh::default().on("user", &json!({"login": writer}).to_string());
        let service = Service {
            gh: &gh,
            settings: &s,
            bus: &bus,
            repo: REPO,
        };
        assert!(service.github_writer().await.is_err(), "{url}");
        assert!(gh.calls().is_empty(), "{url}");
    }
    s.clone_url = format!("https://github.com/{}.git", s.full(REPO));
    let gh = crate::exec::fake::FakeGh::default().on("user", &json!({"login": writer}).to_string());
    let service = Service {
        gh: &gh,
        settings: &s,
        bus: &bus,
        repo: REPO,
    };
    service.github_writer().await.unwrap();
}
