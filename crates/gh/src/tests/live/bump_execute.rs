//! Script GitHub writes that succeed remotely but lose their replies. Each new
//! invocation uses another JetStream client and recovers from durable state.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use super::{bus, hub};
use crate::{
    Error, Result, bump,
    exec::{Gh, LandingWrite, MergeRequest, Output},
    release,
    testutil::settings,
};

const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const MERGE: &str = "cccccccccccccccccccccccccccccccccccccccc";
const TREE: &str = "dddddddddddddddddddddddddddddddddddddddd";
const TAP: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
// The tap precedes its archive to exercise target ordering in preflight and publication.
const CONFIG: &str = r#"[[release]]
[release.version]
scheme="semver"
tag="v{version}"
sources=[{kind="file",path="VERSION"}]
[release.trigger]
kind="tag"
workflows=["Ship"]
timeout="10m"
[[release.target]]
name="tap"
kind="homebrew-tap"
repo="packages"
formula="tool"
flow="workflow-pr"
[[release.target]]
name="archive"
kind="github-release"
assets=["tool-{version}-{target}.zip"]
targets=["linux"]
checksums="sha256"
"#;
const ARCHIVE: &str = "tool-1.2.4-linux.zip";
// The tag workflow of the fixture; its variables and secrets the preflight checks.
const WORKFLOW: &str = concat!(
    "name: Ship\non: push\njobs:\n  ship:\n    runs-on: ubuntu-latest\n",
    "    env:\n      SHIP_TOKEN: ${{ vars.SHIP_TOKEN }}\n      SHIP_KEY: ${{ secrets.SHIP_KEY }}\n",
    "    steps: []\n",
);

#[derive(Default)]
struct Remote {
    refs: u32,
    prs: u32,
    requests: u32,
    labels: u32,
    merges: u32,
    pushes: u32,
    tap_merges: u32,
    pusher: Option<&'static str>,
    author: Option<&'static str>,
    approved: bool,
    orphan_closed: bool,
    main_moved: bool,
    fail_workflow: bool,
    wrong_formula: bool,
    missing_vars: bool,
}
struct Github(Arc<Mutex<Remote>>, &'static str);
fn branch() -> String {
    format!("release-bump/tool/1.2.4/{BASE}")
}
fn blob(s: &str) -> Value {
    json!({"type":"file","encoding":"base64","content":STANDARD.encode(s)})
}
fn digest(s: &str) -> String {
    hex::encode(Sha256::digest(s))
}
fn pull_summary(tap: bool, r: &Remote) -> Value {
    let (full, branch, head, merged, number) = if tap {
        (
            "hhenson/packages",
            "codex/tool-1.2.4".into(),
            TAP,
            r.tap_merges != 0,
            8,
        )
    } else {
        ("hhenson/tool", branch(), HEAD, r.merges != 0, 7)
    };
    json!({"number":number,"user":{"login":if tap {Some("tap[bot]")} else {r.author}},"state":if merged || (!tap && r.orphan_closed){"closed"}else{"open"},"merged_at":merged.then_some("2026-11-30T12:00:00Z"),"merge_commit_sha":if merged{Some(MERGE)}else{None},
        "draft":false,"labels":if r.labels>0 {vec![json!({"name":"tier-1"})]}else{vec![]},
        "head":{"ref":branch,"sha":head,"repo":{"full_name":full}},"base":{"ref":"main","sha":BASE,"repo":{"full_name":full}}})
}
fn lost() -> Error {
    Error::Invalid("ghp_untrusted_remote_response\nsecond line".into())
}
impl Gh for Github {
    async fn landing_write(&self, request: &MergeRequest, write: LandingWrite) -> Result<Output> {
        let mut r = self.0.lock().unwrap();
        assert_eq!((request.number, request.head.as_str()), (7, HEAD));
        let reply = match write {
            LandingWrite::Approve if r.author == Some(self.1) || r.pusher == Some(self.1) => {
                return Ok(Output {
                    stderr: "gh: cannot approve your own change (HTTP 422)".into(),
                    ..Default::default()
                });
            }
            LandingWrite::Approve => {
                assert_eq!(self.1, request.owner);
                r.approved = true;
                json!({"id": 9, "state": "APPROVED", "commit_id":HEAD, "user":{"login":self.1}})
            }
            LandingWrite::Merge => {
                assert!(r.approved);
                r.merges += 1;
                json!({"status":"merged","details":{"sha":MERGE}})
            }
            LandingWrite::Dismiss(_) => panic!("unexpected dismissal"),
        };
        Ok(Output {
            ok: true,
            stdout: reply.to_string(),
            ..Default::default()
        })
    }
    async fn push_release_tag(
        &self,
        resolved: &crate::forge::ResolvedRepo,
        tag: &str,
        commit: &str,
        _main: &str,
        _guard: crate::guard::Guard<'_>,
    ) -> Result<()> {
        assert_eq!(self.1, "hhenson");
        let full = format!("{}/{}", resolved.owner, resolved.repo);
        assert_eq!(
            (full.as_str(), tag, commit),
            ("hhenson/tool", "v1.2.4", MERGE)
        );
        let mut r = self.0.lock().unwrap();
        r.pushes += 1;
        Err(lost())
    }
    async fn update_branch_if(
        &self,
        update: &crate::exec::BranchUpdate<'_>,
        _: &[crate::guard::Guard<'_>],
    ) -> Result<crate::exec::BranchUpdated> {
        assert_eq!(
            (update.branch, update.commit, update.expected, update.token),
            ("main", Some(TAP), BASE, Some("tap-release"))
        );
        self.0.lock().unwrap().tap_merges += 1;
        Err(lost())
    }
    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> Result<Output> {
        let mut r = self.0.lock().unwrap();
        let writing = args.get(1).is_some_and(|a| a == "-X");
        let request_path = if writing {
            args[3].as_str()
        } else {
            args.last().unwrap().as_str()
        };
        let path = request_path.replace("repos/hhenson/Tool/", "repos/hhenson/tool/");
        let tap = path.starts_with("repos/hhenson/packages/");
        let route = path
            .strip_prefix("repos/hhenson/tool/")
            .or_else(|| path.strip_prefix("repos/hhenson/packages/"))
            .unwrap_or(&path);
        let value = if writing {
            let input = stdin
                .map(|s| serde_json::from_slice::<Value>(&s).unwrap())
                .unwrap_or(Value::Null);
            match route {
                "git/trees" => {
                    assert_eq!(input["tree"][0]["content"], "1.2.4\n");
                    json!({"sha":TREE})
                }
                "git/commits" => {
                    assert_eq!(input["author"]["name"], self.1);
                    assert_eq!(input["committer"], input["author"]);
                    assert_eq!(input["parents"], json!([BASE]));
                    json!({"sha":HEAD})
                }
                "git/refs" => {
                    assert_eq!(input["sha"], HEAD);
                    r.pusher = Some(self.1);
                    r.refs += 1;
                    return Err(lost());
                }
                "pulls" => {
                    r.author = Some(self.1);
                    r.prs += 1;
                    return Err(lost());
                }
                "issues/7/labels" => {
                    r.labels += 1;
                    json!([{"name":"tier-1"}])
                }
                "issues/7/comments" => {
                    assert_eq!(self.1, "hhenson");
                    r.requests += 1;
                    json!({"created_at":"2026-11-30T12:00:00Z"})
                }
                _ => panic!("unexpected write: {route}"),
            }
        } else {
            match route {
                "user" => json!({"login":self.1}),
                "installation/repositories?per_page=2" => {
                    json!({"total_count":1,"repositories":[{"full_name":"hhenson/packages"}]})
                }
                "git/ref/heads/main" if tap && r.tap_merges > 0 => json!({"object":{"sha":TAP}}),
                "git/ref/heads/main" => {
                    json!({"object":{"sha":if !tap && (r.merges>0 || r.main_moved){MERGE}else{BASE}}})
                }
                x if x.starts_with("git/ref/heads/release-bump/") && r.refs > 0 => {
                    json!({"object":{"sha":HEAD}})
                }
                "git/ref/tags/v1.2.4" if r.pushes > 0 => {
                    json!({"object":{"sha":MERGE,"type":"commit"}})
                }
                x if x.starts_with("git/ref/") => {
                    return Ok(Output {
                        stderr: "gh: Not Found (HTTP 404)".into(),
                        ..Default::default()
                    });
                }
                x if x.starts_with("contents/VERSION?") => blob("1.2.3\n"),
                x if x.starts_with("contents/release.toml?") => blob(CONFIG),
                x if x.starts_with("contents/packaging/") => {
                    blob("url \"{{url:linux}}\"\nsha256 \"{{sha256:linux}}\"\n")
                }
                x if x.starts_with("contents/Formula/tool.rb?") => {
                    if r.wrong_formula {
                        blob("ghp_untrusted_remote_response")
                    } else {
                        blob(&format!(
                            "url \"https://github.com/hhenson/tool/releases/download/v1.2.4/{ARCHIVE}\"\nsha256 \"{}\"\n",
                            digest("archive")
                        ))
                    }
                }
                x if x == format!("compare/{BASE}...{TAP}?per_page=1") => {
                    json!({"base_commit":{"sha":BASE},"merge_base_commit":{"sha":BASE},"status":"ahead"})
                }
                x if tap && x.starts_with(&format!("git/trees/{BASE}")) => {
                    json!({"truncated":false,"tree":[]})
                }
                x if tap && x.starts_with("git/trees/") => {
                    json!({"truncated":false,"tree":[{"path":"Formula/tool.rb","mode":"100644","type":"blob","sha":TAP}]})
                }
                x if x.starts_with("git/trees/") => {
                    json!({"truncated":false,"tree":[{"path":"VERSION","mode":"100644","type":"blob","sha":BASE}]})
                }
                x if x.starts_with("git/commits/") => {
                    json!({"tree":{"sha":TREE},"parents":[{"sha":BASE},{"sha":HEAD}]})
                }
                x if x.starts_with("issues?") && r.orphan_closed => json!([{"number":19}]),
                x if x.starts_with("tags?") || x.starts_with("issues?") => json!([]),
                x if x.starts_with("actions/workflows?") => {
                    json!({"workflows":[{"id":4,"name":"Ship","state":"active","path":".github/workflows/ship.yml"}]})
                }
                x if x.starts_with("actions/variables?") => {
                    if r.missing_vars {
                        json!({"total_count":0,"variables":[]})
                    } else {
                        json!({"total_count":1,"variables":[{"name":"SHIP_TOKEN"}]})
                    }
                }
                x if x.starts_with("actions/secrets?") => {
                    if r.missing_vars {
                        json!({"total_count":0,"secrets":[]})
                    } else {
                        json!({"total_count":1,"secrets":[{"name":"SHIP_KEY"}]})
                    }
                }
                x if x.starts_with("contents/.github/workflows/") => blob(WORKFLOW),
                x if x.contains("/runs?status=") => json!({"workflow_runs":[]}),
                x if x.contains("/runs?event=") => {
                    json!({"workflow_runs":[{"event":"push","head_branch":"main","head_sha":MERGE,"workflow_id":4,"status":"completed","conclusion":"success"},{"event":"push","head_branch":"v1.2.4","head_sha":MERGE,"workflow_id":4,"id":5,"status":"completed","conclusion":if r.fail_workflow{"failure"}else{"success"}}]})
                }
                x if x.starts_with("pulls?") => {
                    if tap || r.prs > 0 {
                        json!([pull_summary(tap, &r)])
                    } else {
                        json!([])
                    }
                }
                "pulls/7" | "pulls/8" => {
                    let mut pr = pull_summary(tap, &r);
                    pr["merged"] = json!(!pr["merged_at"].is_null());
                    pr["mergeable"] = json!(true);
                    pr["mergeable_state"] = json!("clean");
                    pr["changed_files"] = json!(1);
                    pr
                }
                x if x.starts_with("issues/7/comments?") => {
                    if r.requests > 0 {
                        json!([{"body":crate::bot_request::body(HEAD),"user":{"login":"hhenson"},"created_at":"2026-11-30T12:00:00Z"}])
                    } else {
                        json!([])
                    }
                }
                x if x.starts_with("pulls/7/reviews?") => json!([]),
                "releases/tags/v1.2.4" => json!({"id":9,"draft":false,"tag_name":"v1.2.4"}),
                x if x.starts_with("releases/9/assets?") => {
                    json!([{"name":ARCHIVE,"state":"uploaded","size":7,"digest":format!("sha256:{}",digest("archive"))},{"name":format!("{ARCHIVE}.sha256"),"state":"uploaded","size":88,"digest":format!("sha256:{}",digest(&format!("{}  {ARCHIVE}\n",digest("archive"))))}])
                }
                x if x.starts_with("pulls/8/files?") => {
                    json!([{"filename":"Formula/tool.rb","status":"modified"}])
                }
                x if x.contains("/check-runs?") => {
                    json!({"total_count":1,"check_runs":[{"head_sha":TAP,"app":{"slug":"github-actions"},"name":"ci","status":"completed","conclusion":"success"}]})
                }
                x if x.contains("/status?") => json!({"sha":TAP,"statuses":[],"total_count":0}),
                _ => panic!("unexpected read: {route}"),
            }
        };
        Ok(Output {
            ok: true,
            stdout: value.to_string(),
            stderr: String::new(),
        })
    }
}
fn options(entry: &release::Entry, rev: u64) -> bump::Execution<'_> {
    let release::Entry::Sources(release) = entry else {
        panic!()
    };
    bump::Execution {
        plan: bump::PlanOpts {
            repo: "tool",
            release,
            revision: rev,
            today: chrono::NaiveDate::from_ymd_opt(2026, 11, 30).unwrap(),
            part: None,
            merge: Some("tap"),
        },
        interval: Duration::ZERO,
    }
}

async fn run_bump<G: Gh>(
    gh: &G,
    fleet: &G,
    s: &crate::Settings,
    bus: &hgl_ai_bus::Bus,
    opts: bump::Execution<'_>,
    land: impl AsyncFn(u64, &str) -> Result<bool>,
) -> Result<bump::Report> {
    let repo = opts.plan.repo;
    let hooks = bump::Hooks::new(
        &crate::lock::HubLocks,
        &crate::progress::HubProgress,
        async |guard, pr, head| {
            let checked = crate::guard::Checked::new(gh, guard);
            crate::bot_request::request(&checked, s, bus, repo, pr, head)
                .await
                .map(|_| ())
        },
        land,
    );
    Box::pin(bump::execute(gh, fleet, s, bus, opts, hooks)).await
}

#[tokio::test]
async fn owner_release_recovers_lost_replies_without_duplicate_refs_pr_tag_tap_or_status() {
    // The asynchronous landing gate normally lives in its own process.
    Box::pin(recover()).await;
}
async fn recover() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let rev = release::import_config(&b, "tool", CONFIG, false)
        .await
        .unwrap()
        .unwrap();
    let config = release::Config::parse("tool", CONFIG).unwrap();
    let entry = config.select("tool", None).unwrap();
    let (s, _tokens) = release_settings();
    let gh = Github(Arc::default(), "hhenson");
    let fleet = Github(gh.0.clone(), "octo");
    for wrong in ["hhenson", "foreign"] {
        let wrong = Github(gh.0.clone(), wrong);
        let error = run_bump(&gh, &wrong, &s, &b, options(entry, rev), async |_, _| {
            panic!("unauthenticated landing")
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("non-owner fleet login"));
        assert!(b.build_get("bump.tool").await.unwrap().is_none());
    }
    for msg in ["creating bump branch", "opening bump PR"] {
        let client = bus(&h).await;
        let error = run_bump(
            &gh,
            &fleet,
            &s,
            &client,
            options(entry, rev),
            async |_, _| panic!("early landing"),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains(msg), "{error}");
        assert!(!error.contains("ghp_"));
    }
    // A lost PR-create reply left no PR number in the journal. A closed orphan
    // on an obsolete base proceeds straight to preflight on the new base.
    let orphan = b.build_get("bump.tool").await.unwrap().unwrap();
    let checkpoint: Value = serde_json::from_slice(&orphan.value).unwrap();
    assert_eq!(checkpoint["pr"], Value::Null);
    {
        let mut r = gh.0.lock().unwrap();
        r.main_moved = true;
        r.orphan_closed = true;
    }
    let error = run_bump(&gh, &fleet, &s, &b, options(entry, rev), async |_, _| {
        panic!("closed orphan landing")
    })
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("open release-blocker"),
        "{error}"
    );
    assert_eq!(
        b.build_get("bump.tool").await.unwrap().unwrap().revision,
        orphan.revision
    );
    assert_eq!(gh.0.lock().unwrap().pushes, 0);
    gh.0.lock().unwrap().orphan_closed = false;
    // A different main before the gate must stop with both writes still singular.
    gh.0.lock().unwrap().main_moved = true;
    let error = run_bump(&gh, &fleet, &s, &b, options(entry, rev), async |_, _| {
        panic!("stale landing")
    })
    .await
    .unwrap_err();
    assert!(error.to_string().contains("main advanced"), "{error}");
    gh.0.lock().unwrap().main_moved = false;

    let acquired = tokio::sync::Notify::new();
    let resume = tokio::sync::Notify::new();
    let other = bus(&h).await;
    let winner = run_bump(&gh, &fleet, &s, &b, options(entry, rev), async |n, head| {
        assert_eq!((n, head), (7, HEAD));
        acquired.notify_one();
        resume.notified().await;
        let request = MergeRequest::new("hhenson/tool", n, head)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let self_review = crate::merge::approve_and_merge(
            &fleet,
            &request,
            BASE,
            Some(&b),
            None,
            deadline,
            Duration::ZERO,
        )
        .await?;
        assert!(matches!(self_review, crate::merge::Merge::Refused { .. }));
        let merged = crate::merge::approve_and_merge(
            &gh,
            &request,
            BASE,
            Some(&b),
            None,
            deadline,
            Duration::ZERO,
        )
        .await?;
        assert!(
            matches!(merged, crate::merge::Merge::Merged { .. }),
            "{merged:?}"
        );
        b.state_put("landed.log", &format!("2026-11-30 tool #7 {MERGE} release"))
            .await?;
        Err(Error::Invalid("simulated lost landing reply".into()))
    });
    let mut winner = Box::pin(winner);
    tokio::select! {
        result=&mut winner=>panic!("first caller stopped before landing: {result:?}"),
        ()=acquired.notified()=>{}
    }
    let busy = run_bump(
        &gh,
        &fleet,
        &s,
        &other,
        options(entry, rev),
        async |_, _| panic!("second landing"),
    )
    .await;
    assert!(matches!(busy, Err(Error::Locked(_))), "{busy:?}");
    resume.notify_one();
    assert!(
        winner
            .await
            .unwrap_err()
            .to_string()
            .contains("lost landing")
    );
    // The owner may also have landed the orphan while the PR-create caller
    // was offline. Resume that merge from the same pre-acknowledgement journal.
    let latest = b.build_get("bump.tool").await.unwrap().unwrap();
    b.build_update("bump.tool", &orphan.value, latest.revision)
        .await
        .unwrap();
    let never_land = async |_: u64, _: &str| -> Result<bool> { panic!("repeated landing") };
    // F3 of review r16 (#837): on a repository released back from the fork the landed version
    // change is recorded as M and nothing is tagged; `gh release publish` tags R later.
    let released_back = {
        let mut s = s.clone();
        let mut release = hgl_ai_config::ReleaseConfig::default();
        release.repos.insert("tool".into(), Default::default());
        s.release_config = Some(release);
        s
    };
    for _ in 0..2 {
        let client = bus(&h).await;
        let error = run_bump(
            &gh,
            &fleet,
            &released_back,
            &client,
            options(entry, rev),
            never_land,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("tool is released back"), "{error}");
        assert!(error.contains("gh release publish tool"), "{error}");
        assert_eq!(
            gh.0.lock().unwrap().pushes,
            0,
            "the merge commit is never tagged"
        );
        let journal = b.build_get("bump.tool").await.unwrap().unwrap();
        let journal: Value = serde_json::from_slice(&journal.value).unwrap();
        assert_eq!(
            (&journal["landed"], &journal["tag_intent"], &journal["done"]),
            (&json!(MERGE), &json!(false), &json!(false)),
            "M is recorded for FORGE-17 and the version stays open"
        );
    }
    for (msg, failed, bad_formula) in [
        ("tag push failed", false, false),
        ("run 5", true, false),
        ("tap formula differs", false, true),
    ] {
        {
            let mut r = gh.0.lock().unwrap();
            r.fail_workflow = failed;
            r.wrong_formula = bad_formula;
        }
        let client = bus(&h).await;
        let error = run_bump(&gh, &fleet, &s, &client, options(entry, rev), never_land)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(msg), "{error}");
        assert!(!error.contains("ghp_"));
    }
    gh.0.lock().unwrap().wrong_formula = false;
    let report = run_bump(&gh, &fleet, &s, &b, options(entry, rev), never_land)
        .await
        .unwrap();
    assert_eq!(report.commit, MERGE);
    assert_eq!(
        report.assets,
        [format!("{ARCHIVE} sha256:{}", digest("archive"))]
    );
    assert_eq!(report.taps, ["https://github.com/hhenson/packages/pull/8"]);
    // Restore the checkpoint immediately before recording the successful status post.
    let history = b.build_history("bump.tool").await.unwrap();
    let before = history
        .iter()
        .rev()
        .find(|e| {
            let v: Value = serde_json::from_slice(&e.value).unwrap();
            v["done"] == false && v["report"].is_object()
        })
        .unwrap();
    b.build_update("bump.tool", &before.value, history.last().unwrap().revision)
        .await
        .unwrap();
    let restarted = bus(&h).await;
    assert_eq!(
        run_bump(&gh, &fleet, &s, &restarted, options(entry, rev), never_land)
            .await
            .unwrap(),
        report
    );
    let subject = hgl_ai_owner::event::status_subject();
    let status = b.owner_event_next(&subject, 0).await.unwrap().unwrap();
    assert!(
        b.owner_event_next(&subject, status.seq)
            .await
            .unwrap()
            .is_none()
    );
    let r = gh.0.lock().unwrap();
    assert_eq!(
        (r.refs, r.prs, r.requests, r.merges, r.pushes, r.tap_merges),
        (1, 1, 1, 1, 1, 1)
    );
}

#[tokio::test]
async fn missing_workflow_variables_and_secrets_refuse_before_any_tag_push() {
    Box::pin(refused()).await;
}
async fn refused() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let rev = release::import_config(&b, "tool", CONFIG, false)
        .await
        .unwrap()
        .unwrap();
    let config = release::Config::parse("tool", CONFIG).unwrap();
    let entry = config.select("tool", None).unwrap();
    let (s, _tokens) = release_settings();
    let gh = Github(Arc::default(), "hhenson");
    let fleet = Github(gh.0.clone(), "octo");
    gh.0.lock().unwrap().missing_vars = true;
    let error = run_bump(&gh, &fleet, &s, &b, options(entry, rev), async |_, _| {
        panic!("no landing before the preflight")
    })
    .await
    .unwrap_err()
    .to_string();
    // The refusal names each missing variable and secret and its owner step.
    assert!(error.contains("variable SHIP_TOKEN"), "{error}");
    assert!(error.contains("secret SHIP_KEY"), "{error}");
    assert!(error.contains("tap-app-checklist"), "{error}");
    let r = gh.0.lock().unwrap();
    assert_eq!(r.pushes, 0, "the preflight refused before any tag push");
    assert_eq!(
        (r.prs, r.refs),
        (0, 0),
        "nothing was written before the refusal"
    );
}

fn release_settings() -> (crate::Settings, [tempfile::NamedTempFile; 2]) {
    let read = tempfile::NamedTempFile::new().unwrap();
    let push = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(read.path(), "tap-fleet").unwrap();
    std::fs::write(push.path(), "tap-release").unwrap();
    let s = {
        let mut s = settings();
        s.tap.repo = "packages".into();
        s.tap.pr_author = Some("tap[bot]".into());
        s.tap.api_token_file = Some(read.path().display().to_string());
        s.tap.push_token_file = Some(push.path().display().to_string());
        s.repos.push("Tool".into());
        s
    };
    (s, [read, push])
}
