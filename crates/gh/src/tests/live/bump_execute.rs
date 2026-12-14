//! Script GitHub writes that succeed remotely but lose their replies. Each new
//! invocation uses another JetStream client and recovers from durable state.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;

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
    later_main: Option<&'static str>,
    preparing: Option<Arc<(Notify, Notify)>>,
    fail_workflow: bool,
    wrong_formula: bool,
    missing_vars: bool,
    tag_taken: bool,
    hide_tag: bool,
    config_unavailable: bool,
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
        guard: crate::guard::Guard<'_>,
    ) -> Result<()> {
        assert_eq!(self.1, "hhenson");
        let full = format!("{}/{}", resolved.owner, resolved.repo);
        assert_eq!(
            (full.as_str(), tag, commit),
            ("hhenson/tool", "v1.2.4", MERGE)
        );
        // The revision check has already passed. Try a real import in
        // the preparation window between the fetch and the Git push.
        let bus = guard.bus().unwrap();
        let key = release::config_key("tool");
        let before = bus.build_get(&key).await?.unwrap().revision;
        let preparing = self.0.lock().unwrap().preparing.take();
        if let Some(preparing) = preparing {
            preparing.0.notify_one();
            preparing.1.notified().await;
        }
        let changed = CONFIG.replace("10m", "12m");
        let result = super::import_config(bus, "Tool", &changed).await;
        assert!(matches!(result, Err(Error::Locked(_))), "{result:?}");
        assert_eq!(bus.build_get(&key).await?.unwrap().revision, before);
        guard.check("pushing owner-authorised tag").await?;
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
                    json!({"object":{"sha":if !tap && (r.merges>0 || r.main_moved){r.later_main.unwrap_or(MERGE)}else{BASE}}})
                }
                x if x.starts_with("git/ref/heads/release-bump/") && r.refs > 0 => {
                    json!({"object":{"sha":HEAD}})
                }
                "git/ref/tags/v1.2.4" if r.pushes > 0 && !r.hide_tag => {
                    json!({"object":{"sha":MERGE,"type":"commit"}})
                }
                x if x.starts_with("git/ref/") => {
                    return Ok(Output {
                        stderr: "gh: Not Found (HTTP 404)".into(),
                        ..Default::default()
                    });
                }
                x if x.starts_with("contents/VERSION?") => blob("1.2.3\n"),
                x if x.starts_with("contents/release.toml?") => {
                    if r.config_unavailable {
                        return Err(lost());
                    }
                    blob(CONFIG)
                }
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
                    json!({"sha":x.trim_start_matches("git/commits/"),"tree":{"sha":TREE},"parents":[{"sha":BASE},{"sha":HEAD}]})
                }
                x if x.starts_with("issues?") && r.orphan_closed => json!([{"number":19}]),
                x if x.starts_with("tags?") && r.tag_taken => json!([{"name":"v1.2.4"}]),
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
                    json!({"total_count":2,"workflow_runs":[{"id":3,"event":"push","head_branch":"main","head_sha":MERGE,"workflow_id":4,"status":"completed","conclusion":"success"},{"event":"push","head_branch":"v1.2.4","head_sha":MERGE,"workflow_id":4,"id":5,"status":"completed","conclusion":if r.fail_workflow{"failure"}else{"success"}}]})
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
fn options(config: &release::Config, rev: u64) -> bump::Execution<'_> {
    bump::Execution {
        repo: "tool",
        name: None,
        config,
        revision: rev,
        today: chrono::NaiveDate::from_ymd_opt(2026, 11, 30).unwrap(),
        part: None,
        merge: Some("tap"),
        merge_tap: false,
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
) -> Result<bump::Outcome> {
    let repo = opts.repo;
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
    Box::pin(bump::execute(gh, fleet, fleet, s, bus, opts, hooks)).await
}

#[tokio::test]
async fn owner_release_recovers_lost_replies_without_duplicate_refs_pr_tag_tap_or_status() {
    // The asynchronous landing gate normally lives in its own process.
    Box::pin(recover()).await;
}

// Every terminal loss must clear the journal before the next invocation.
async fn lost_release_builds(
    bus: &hgl_ai_bus::Bus,
    worker: &hgl_ai_bus::Bus,
    linux: &hgl_ai_proto::build::BuilderRecord,
    bump: &impl AsyncFn() -> Result<bump::Outcome>,
) {
    use hgl_ai_build::{request, store};
    use hgl_ai_proto::build::{BuildJob, BuildMove, BuildStatus, ReceiptGeneration, move_key};

    enum Loss {
        Term,
        Orphan,
        Diagnostic,
        Moved,
        Expired,
        Displaced,
    }
    let mut inbox = worker.inbox(&linux.inbox).await.unwrap();
    for loss in [
        Loss::Term,
        Loss::Orphan,
        Loss::Diagnostic,
        Loss::Moved,
        Loss::Expired,
        Loss::Displaced,
    ] {
        assert!(matches!(bump().await, Err(Error::LandingStopped(_))));
        let delivery = inbox.fetch(1, Duration::MAX).await.unwrap().pop().unwrap();
        let job: BuildJob = serde_json::from_str(&delivery.note.body).unwrap();
        let seq = delivery.seq;
        let mut s = request::queued(&job, linux);
        s.ended_at = Some(s.started_at.clone());
        match loss {
            Loss::Term => {
                // An ordinary note can reserve the same stream-wide message ID.
                // The builder must retry instead of acknowledging a lost publish.
                let key = ReceiptGeneration::Delivery(seq).message_id(&job.reply_to);
                s.status = BuildStatus::Fail;
                let mut ordinary = hgl_ai_proto::Note::new(
                    linux.inbox.clone(),
                    job.reply_to.clone(),
                    hgl_ai_proto::Kind::Receipt,
                    store::receipt_body(&s),
                );
                ordinary.repo = Some(job.repo.clone());
                ordinary.head = Some(job.head.clone());
                bus.send_with_id(&ordinary, &key).await.unwrap();
                assert!(matches!(
                    store::publish_job_receipt(worker, &linux.inbox, &job.reply_to, &s, &job, seq).await,
                    Err(store::StoreError::Bus(hgl_ai_bus::BusError::Nats(why))) if why.contains("duplicate")
                ));
                delivery.term().await.unwrap();
            }
            Loss::Orphan => {
                s.status = BuildStatus::Stopped;
                s.reason = Some("owner restarted".into());
                store::run_put(bus, &s).await.unwrap();
            }
            Loss::Diagnostic => {
                let row = json!({"id":job.id, "delivery":seq});
                bus.build_put("completion.loss.linux", row.to_string().as_bytes())
                    .await
                    .unwrap();
            }
            Loss::Moved | Loss::Expired | Loss::Displaced => {
                if matches!(loss, Loss::Displaced) {
                    s.status = BuildStatus::Fail;
                    store::publish_job_receipt(worker, &linux.inbox, &job.reply_to, &s, &job, seq)
                        .await
                        .unwrap();
                }
                let movement = BuildMove {
                    original: None,
                    through: seq,
                    from: Some(linux.label.clone()),
                    to: (!matches!(loss, Loss::Expired)).then(|| "other".into()),
                    job,
                };
                bus.state_put(
                    &move_key(&movement.job.id),
                    &serde_json::to_string(&movement).unwrap(),
                )
                .await
                .unwrap();
            }
        }
        let error = bump().await.unwrap_err();
        assert!(matches!(error, Error::Invalid(_)), "{error}");
        if matches!(loss, Loss::Displaced) {
            assert!(error.to_string().contains("displaced"), "{error}");
        }
        let row = bus.build_get("bump.tool").await.unwrap().unwrap();
        let journal: Value = serde_json::from_slice(&row.value).unwrap();
        assert!(journal["builds"].is_null());
        assert_eq!(journal["tag_intent"], false);
        if !matches!(loss, Loss::Term) {
            delivery.ack().await.unwrap();
        }
    }
}

// The isolated hub carries real build requests and protected receipts.
// Script only the two builders' work.
async fn release_builds(
    bus: &hgl_ai_bus::Bus,
    worker: &hgl_ai_bus::Bus,
    bump: impl AsyncFn() -> Result<bump::Outcome>,
) {
    use hgl_ai_build::{request, store};
    use hgl_ai_proto::build::{
        BuildJob, BuildStatus, BuilderRecord, ReceiptGeneration, StepStatus, StepSummary,
    };
    let (_, rev) = store::recipe_put(
        bus,
        "repo = 'tool'\n[[step]]\nname = 'suite'\nrun = 'true'\n",
        None,
    )
    .await
    .unwrap();
    let mut builders = Vec::new();
    for platform in ["linux", "macos"] {
        let builder: BuilderRecord = serde_json::from_value(json!({
            "label":platform, "inbox":format!("builder-{platform}"), "platform":platform,
            "executor":"local","reachable":true,"state":"active","slots":1,"busy":0,
            "updated_at":"20261213T080000Z"
        }))
        .unwrap();
        bus.builder_put(&builder).await.unwrap();
        builders.push(builder);
    }
    Box::pin(lost_release_builds(bus, worker, &builders[0], &bump)).await;
    let (_, tail) = bus.notes_tail().await.unwrap();
    let pending = async || {
        let error = bump().await.unwrap_err();
        assert!(matches!(error, Error::LandingStopped(_)), "{error}");
        assert!(error.to_string().contains("waiting for"), "{error}");
        let entry = bus.build_get("bump.tool").await.unwrap().unwrap();
        let r: Value = serde_json::from_slice(&entry.value).unwrap();
        assert_eq!(r["tag_intent"], false);
    };
    pending().await;
    let mut deliveries = Vec::new();
    for builder in &builders {
        let (notes, _) = bus
            .read_page(std::slice::from_ref(&builder.inbox), tail + 1, 10)
            .await
            .unwrap();
        assert_eq!(notes.len(), 1);
        let note = &notes[0];
        let job: BuildJob = serde_json::from_str(&note.note.body).unwrap();
        job.check(&note.note).unwrap();
        assert!(job.is_release() && job.steps.is_none() && job.verdict.is_none());
        assert_eq!(job.head, MERGE);
        assert_eq!(job.recipe_rev, Some(rev));
        let mut s = request::queued(&job, builder);
        s.status = BuildStatus::Pass;
        s.checkout_sha = s.head.clone();
        s.tree = Some(TREE.into());
        s.recipe_rev = job.recipe_rev;
        s.ended_at = Some(s.started_at.clone());
        let mut step = StepSummary::new("suite", StepStatus::Pass);
        step.index = Some(1);
        step.exit = Some(0);
        s.steps.push(step);
        s.total_steps = Some(1);
        store::run_put(bus, &s).await.unwrap();
        store::send_receipt(bus, &builder.inbox, &job.reply_to, &s, 0)
            .await
            .unwrap();
        deliveries.push((job, s, note.seq));
    }
    assert_ne!(deliveries[0].0.id, deliveries[1].0.id);
    for (builder, (job, s, seq)) in builders.iter().zip(deliveries) {
        // A mutable run and an ordinary receipt, even alongside one protected
        // pass, must leave the tag untouched.
        pending().await;
        store::publish_job_receipt(worker, &builder.inbox, &job.reply_to, &s, &job, seq)
            .await
            .unwrap();
        let key = ReceiptGeneration::Delivery(seq).message_id(&job.reply_to);
        assert!(
            bus.retained_note_on(&job.reply_to.builder_subject(), seq, &key)
                .await
                .unwrap()
                .is_some()
        );
        let (notes, _) = bus
            .read_page(std::slice::from_ref(&builder.inbox), tail + 1, 10)
            .await
            .unwrap();
        assert_eq!(notes.len(), 1, "resume repeated a build request");
    }
}

async fn recover() {
    use hgl_ai_install::{
        nats::Auth,
        users::{Registry, Role},
    };
    let mut users = Registry::default();
    let admin = users.issue("admin", Role::Admin, false).unwrap();
    let builder = users.issue("builder", Role::Builder, false).unwrap();
    let Some(h) = super::super::hub_with_auth(&Auth::Users(&users)) else {
        return;
    };
    let connect = async |cred: &str| {
        hgl_ai_bus::Bus::connect_with(&h.url, hgl_ai_bus::parse_credential(cred).unwrap())
            .await
            .unwrap()
    };
    let b = connect(&admin).await;
    b.provision().await.unwrap();
    let worker = connect(&builder).await;
    let rev = super::import_config(&b, "tool", CONFIG)
        .await
        .unwrap()
        .unwrap();
    let config = release::Config::parse("tool", CONFIG).unwrap();
    let (s, _tokens) = release_settings();
    let gh = Github(Arc::default(), "hhenson");
    let fleet = Github(gh.0.clone(), "octo");
    for wrong in ["hhenson", "foreign"] {
        let wrong = Github(gh.0.clone(), wrong);
        let error = run_bump(&gh, &wrong, &s, &b, options(&config, rev), async |_, _| {
            panic!("unauthenticated landing")
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("non-owner fleet login"));
        assert!(b.build_get("bump.tool").await.unwrap().is_none());
    }
    for msg in ["creating bump branch", "opening bump PR"] {
        let client = connect(&admin).await;
        let error = run_bump(
            &gh,
            &fleet,
            &s,
            &client,
            options(&config, rev),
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
    let error = run_bump(&gh, &fleet, &s, &b, options(&config, rev), async |_, _| {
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
    let error = run_bump(&gh, &fleet, &s, &b, options(&config, rev), async |_, _| {
        panic!("stale landing")
    })
    .await
    .unwrap_err();
    assert!(error.to_string().contains("main advanced"), "{error}");
    gh.0.lock().unwrap().main_moved = false;

    let acquired = tokio::sync::Notify::new();
    let resume = tokio::sync::Notify::new();
    let other = connect(&admin).await;
    let winner = run_bump(
        &gh,
        &fleet,
        &s,
        &b,
        options(&config, rev),
        async |n, head| {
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
        },
    );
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
        options(&config, rev),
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
        let client = connect(&admin).await;
        let outcome = run_bump(
            &gh,
            &fleet,
            &released_back,
            &client,
            options(&config, rev),
            never_land,
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            bump::Outcome::Landed {
                commit: MERGE.into(),
                tag: "v1.2.4".into()
            }
        );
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
    Box::pin(release_builds(&b, &worker, async || {
        run_bump(&gh, &fleet, &s, &b, options(&config, rev), never_land).await
    }))
    .await;
    assert_eq!(gh.0.lock().unwrap().pushes, 0);
    // Pause a real import after its successful confirmation. Give the
    // successor the lease and run it through the last revision check.
    let confirmed = Notify::new();
    let resume = Notify::new();
    let locks = CheckpointLocks {
        bus: &b,
        step: Step::Import(&confirmed, &resume),
    };
    let replacement = CONFIG.replace("10m", "12m");
    let mut import = Box::pin(release::import_config(
        &b,
        &s,
        &locks,
        "Tool",
        &replacement,
        false,
    ));
    tokio::select! {
        result = &mut import => panic!("import did not pause: {result:?}"),
        () = confirmed.notified() => {}
    }
    let preparing = Arc::new((Notify::new(), Notify::new()));
    gh.0.lock().unwrap().preparing = Some(preparing.clone());
    let mut successor = Box::pin(run_bump(
        &gh,
        &fleet,
        &s,
        &b,
        options(&config, rev),
        never_land,
    ));
    tokio::select! {
        result = &mut successor => panic!("bump did not reach tag preparation: {result:?}"),
        () = preparing.0.notified() => {}
    }
    resume.notify_one();
    let result = import.await;
    assert!(
        matches!(
            result,
            Err(Error::Bus(hgl_ai_bus::BusError::LeaseLost { .. }))
        ),
        "{result:?}"
    );
    assert_eq!(
        b.build_get("release.tool").await.unwrap().unwrap().revision,
        rev
    );
    preparing.1.notify_one();
    let error = successor.await.unwrap_err().to_string();
    assert!(
        error.contains("tag push failed") && !error.contains("ghp_"),
        "{error}"
    );
    // A push with a lost reply may have failed before creating the ref. A
    // replacement import must still prevent the first push on that path.
    let changed = CONFIG
        .replace("kind=\"tag\"", "kind=\"none\"")
        .replace("name=\"tap\"", "name=\"other\"");
    super::import_config(&b, "tool", &changed).await.unwrap();
    let (active, revision) = release::load(&b, "tool").await.unwrap();
    let retry = || bump::Execution {
        merge: None,
        merge_tap: true,
        ..options(&active, revision)
    };
    gh.0.lock().unwrap().hide_tag = true;
    let error = run_bump(&gh, &fleet, &s, &b, retry(), never_land)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("active release configuration changed"),
        "{error}"
    );
    gh.0.lock().unwrap().hide_tag = false;
    // The original tag does exist. Recover the original trigger and --merge-tap.
    gh.0.lock().unwrap().fail_workflow = true;
    let error = run_bump(&gh, &fleet, &s, &b, retry(), never_land)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("run 5"), "{error}");
    // Once tagged, even removing the release cannot change its recorded merge.
    let removed = CONFIG.replace("[[release]]", "[[release]]\nname=\"other\"");
    super::import_config(&b, "tool", &removed).await.unwrap();
    let (active, revision) = release::load(&b, "tool").await.unwrap();
    let retry = || bump::Execution {
        merge: None,
        ..options(&active, revision)
    };
    {
        let mut r = gh.0.lock().unwrap();
        r.fail_workflow = false;
        r.wrong_formula = true;
    }
    let client = connect(&admin).await;
    let error = run_bump(&gh, &fleet, &s, &client, retry(), never_land)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("tap formula differs"), "{error}");
    assert!(!error.contains("ghp_"));
    gh.0.lock().unwrap().wrong_formula = false;
    let bump::Outcome::Released(report) = run_bump(&gh, &fleet, &s, &b, retry(), never_land)
        .await
        .unwrap()
    else {
        panic!("direct release")
    };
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
    let pending = b
        .build_update("bump.tool", &before.value, history.last().unwrap().revision)
        .await
        .unwrap();
    let restarted = connect(&admin).await;
    // A verified report survives another import and loss of the pinned file.
    super::import_config(&restarted, "tool", &changed)
        .await
        .unwrap();
    let (active, revision) = release::load(&restarted, "tool").await.unwrap();
    gh.0.lock().unwrap().config_unavailable = true;
    let retry = || bump::Execution {
        merge: None,
        ..options(&active, revision)
    };
    for opts in [
        bump::Execution {
            merge: Some("other"),
            ..retry()
        },
        bump::Execution {
            merge_tap: true,
            ..retry()
        },
    ] {
        let error = run_bump(&gh, &fleet, &s, &restarted, opts, never_land)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("status replay"), "{error}");
        assert_eq!(b.build_revision("bump.tool").await.unwrap(), pending);
    }
    assert_eq!(
        run_bump(&gh, &fleet, &s, &restarted, retry(), never_land)
            .await
            .unwrap(),
        bump::Outcome::Released(report)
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

/// Take over only the landing lease, leaving the bump lease and the tag intact.
#[tokio::test]
async fn assets_only_release_loses_landing_lease_during_verification() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Takeover<'a> {
        github: Github,
        bus: &'a hgl_ai_bus::Bus,
        during: &'static str,
        assets_read: AtomicBool,
        lost: AtomicBool,
    }
    impl Gh for Takeover<'_> {
        async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> Result<Output> {
            assert!(
                !self.lost.load(Ordering::SeqCst),
                "read after losing the landing lease"
            );
            let path = args.last().unwrap();
            if path.contains("releases/9/assets?") {
                self.assets_read.store(true, Ordering::SeqCst);
            }
            let take = path.contains(self.during)
                && (!self.during.starts_with("git/") || self.assets_read.load(Ordering::SeqCst));
            let answer = self.github.exec(args, stdin).await?;
            if take {
                let key = "lock.land.tool";
                let holder = self.bus.lock_get(key).await?.unwrap().holder;
                self.bus
                    .lock_take_over(key, "other", &holder)
                    .await?
                    .release()
                    .await?;
                self.lost.store(true, Ordering::SeqCst);
            }
            Ok(answer)
        }
    }
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos.push("tool".into());
    let config = CONFIG.replace("[[release.target]]\nname=\"tap\"\nkind=\"homebrew-tap\"\nrepo=\"packages\"\nformula=\"tool\"\nflow=\"workflow-pr\"\n", "");
    super::import_config(&b, "tool", &config).await.unwrap();
    let (config, revision) = release::load(&b, "tool").await.unwrap();
    let checkpoint = json!({
        "name":"tool", "base":BASE, "current":"1.2.3", "next":"1.2.4", "tag":"v1.2.4",
        "revision":revision, "created":"2026-11-30T12:00:00Z", "merge_targets":[],
        "head":HEAD, "pr":7, "landed":MERGE, "tag_intent":true, "tagged":true, "done":false
    });
    let rev = b
        .build_update("bump.tool", checkpoint.to_string().as_bytes(), 0)
        .await
        .unwrap();
    let remote = Arc::new(Mutex::new(Remote {
        author: Some("octo"),
        merges: 1,
        pushes: 1,
        ..Default::default()
    }));
    let client = |login, during| Takeover {
        github: Github(remote.clone(), login),
        bus: &b,
        during,
        assets_read: AtomicBool::new(false),
        lost: AtomicBool::new(false),
    };
    let fleet = client("octo", "never");
    for during in ["/runs?event=", "releases/9/assets?", "git/ref/tags/"] {
        let gh = client("hhenson", during);
        let opts = bump::Execution {
            merge: None,
            ..options(&config, revision)
        };
        let result = run_bump(&gh, &fleet, &s, &b, opts, async |_, _| {
            panic!("repeated landing")
        })
        .await;
        assert!(
            matches!(result, Err(Error::LeaseLost(_))),
            "{during}: {result:?}"
        );
        assert!(gh.lost.load(Ordering::SeqCst));
        assert_eq!(
            b.build_get("bump.tool").await.unwrap().unwrap().revision,
            rev
        );
        assert!(
            b.owner_event_last(&hgl_ai_owner::event::status_subject())
                .await
                .unwrap()
                .is_none()
        );
    }

    // Displace the holder on either side of its last successful lease
    // check. On success inspect the durable verdict *before* release.
    for step in [Step::Before, Step::After(&remote), Step::Success] {
        let locks = CheckpointLocks { bus: &b, step };
        let gh = client("hhenson", "never");
        let opts = bump::Execution {
            merge: None,
            ..options(&config, revision)
        };
        let hooks = bump::Hooks::new(
            &locks,
            &crate::progress::HubProgress,
            async |_, _, _| panic!("unexpected review"),
            async |_, _| panic!("repeated landing"),
        );
        let result = Box::pin(bump::execute(&gh, &fleet, &fleet, &s, &b, opts, hooks)).await;
        if !matches!(step, Step::Success) {
            if matches!(step, Step::After(_)) {
                assert_eq!(remote.lock().unwrap().later_main.take(), Some(TREE));
                assert!(
                    matches!(
                        result,
                        Err(Error::Bus(hgl_ai_bus::BusError::LeaseLost { .. }))
                    ),
                    "{result:?}"
                );
            } else {
                assert!(matches!(result, Err(Error::LeaseLost(_))), "{result:?}");
            }
            assert_eq!(
                b.build_get("bump.tool").await.unwrap().unwrap().revision,
                rev
            );
            assert!(
                b.owner_event_last(&hgl_ai_owner::event::status_subject())
                    .await
                    .unwrap()
                    .is_none()
            );
        } else {
            assert!(
                matches!(result, Ok(bump::Outcome::Released(_))),
                "{result:?}"
            );
        }
    }
}

#[derive(Clone, Copy)]
enum Step<'a> {
    Import(&'a Notify, &'a Notify),
    Before,
    After(&'a Mutex<Remote>),
    Success,
}

#[derive(Clone, Copy)]
struct CheckpointLocks<'a> {
    bus: &'a hgl_ai_bus::Bus,
    step: Step<'a>,
}

struct CheckpointLock<'a>(crate::lock::LandLock, Option<CheckpointLocks<'a>>);

impl<'b> release::LockAcquire for CheckpointLocks<'b> {
    type Lock = CheckpointLock<'b>;

    async fn acquire_landing(
        &self,
        bus: &hgl_ai_bus::Bus,
        s: &crate::Settings,
        repo: &str,
        what: &str,
        wait: Duration,
    ) -> Result<Self::Lock> {
        Ok(CheckpointLock(
            crate::lock::HubLocks
                .acquire_landing(bus, s, repo, what, wait)
                .await?,
            Some(*self),
        ))
    }
    async fn acquire_named(
        &self,
        bus: &hgl_ai_bus::Bus,
        s: &crate::Settings,
        name: &str,
        what: &str,
        wait: Duration,
    ) -> Result<Self::Lock> {
        Ok(CheckpointLock(
            crate::lock::HubLocks
                .acquire_named(bus, s, name, what, wait)
                .await?,
            None,
        ))
    }
}

impl crate::guard::LeaseCheck for CheckpointLock<'_> {
    fn confirm<'a>(
        &'a self,
        before: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let Some(test) = self.1 else {
                return self.0.confirm(before).await;
            };
            let displace = async || -> Result<()> {
                let key = "lock.land.tool";
                let holder = test.bus.lock_get(key).await?.unwrap().holder;
                test.bus
                    .lock_take_over(key, "successor", &holder)
                    .await?
                    .release()
                    .await?;
                Ok(())
            };
            if matches!(test.step, Step::Before) && before == "recording the release report" {
                displace().await?;
            }
            self.0.confirm(before).await?;
            match (test.step, before) {
                (Step::Import(confirmed, resume), "importing the release configuration") => {
                    displace().await?;
                    confirmed.notify_one();
                    resume.notified().await;
                }
                (Step::After(remote), "recording the release report") => {
                    displace().await?;
                    let next = crate::lock::LandLock::acquire(
                        test.bus,
                        "tool",
                        "next landing",
                        Duration::ZERO,
                    )
                    .await?;
                    remote.lock().unwrap().later_main = Some(TREE);
                    next.release().await;
                }
                _ => {}
            }
            Ok(())
        })
    }
}

impl release::ReleaseLock for CheckpointLock<'_> {
    fn build_fence(&self) -> Result<&hgl_ai_bus::LandingBuildFence> {
        self.0.build_fence()
    }

    async fn release(self) {
        if let Some(test) = self.1
            && matches!(test.step, Step::Success)
        {
            let entry = test.bus.build_get("bump.tool").await.unwrap().unwrap();
            let record: Value = serde_json::from_slice(&entry.value).unwrap();
            assert_eq!(record["report"]["commit"], MERGE);
            assert!(record["status_after"].is_u64());
            assert_eq!(record["done"], false);
        }
        self.0.release().await;
    }
}

#[tokio::test]
async fn missing_workflow_variables_and_secrets_refuse_before_any_tag_push() {
    Box::pin(refused()).await;
}
async fn refused() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let rev = super::import_config(&b, "tool", CONFIG)
        .await
        .unwrap()
        .unwrap();
    let config = release::Config::parse("tool", CONFIG).unwrap();
    let (s, _tokens) = release_settings();
    let gh = Github(Arc::default(), "hhenson");
    let fleet = Github(gh.0.clone(), "octo");
    gh.0.lock().unwrap().missing_vars = true;
    let error = run_bump(&gh, &fleet, &s, &b, options(&config, rev), async |_, _| {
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

/// A real bare fork and isolated JetStream, with both APIs scripted. Lose the PR
/// reply, try a changed head, then finish the very same PR and recover its M.
#[tokio::test]
async fn fork_bump_recovers_the_version_branch_and_hands_off_only_the_verified_merge() {
    use crate::forge::{
        git::GitWorkspace,
        http::{Method, Reply, scripted::Scripted},
        test_transport::CURRENT,
    };
    use crate::testutil::{FORGEJO_API, PROFILE_TOKEN, on_forgejo};

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let rev = super::import_config(&b, "tool", CONFIG)
        .await
        .unwrap()
        .unwrap();
    let config = release::Config::parse("tool", CONFIG).unwrap();
    let fork = GitWorkspace::new().await.unwrap();
    let git = async |args: &[&str], input: Option<&[u8]>| {
        fork.run_checked(args, None, input)
            .await
            .unwrap()
            .trim()
            .to_owned()
    };
    let hash =
        async |text: &str| git(&["hash-object", "-w", "--stdin"], Some(text.as_bytes())).await;
    let old = hash("1.2.3\n").await;
    let new = hash("1.2.4\n").await;
    let cfg = hash(CONFIG).await;
    for (path, mode, id) in [
        ("VERSION", "100755", &old),
        ("release.toml", "100644", &cfg),
    ] {
        git(
            &["update-index", "--add", "--cacheinfo", mode, id, path],
            None,
        )
        .await;
    }
    let identity = hgl_ai_config::CommitIdentity {
        name: "test".into(),
        email: "test@example.test".into(),
    };
    let stamp = "2026-11-30T00:00:00Z".parse().unwrap();
    let base = fork
        .commit_tree(
            &git(&["write-tree"], None).await,
            &[],
            "base",
            &identity,
            stamp,
        )
        .await
        .unwrap();
    git(&["update-ref", "refs/heads/main", &base], None).await;
    let branch = format!("release-bump/tool/1.2.4/{base}");
    let reference = format!("refs/heads/{branch}");
    let (mut s, _tokens) = release_settings();
    on_forgejo(&mut s, "tool", fork.path());
    let working = s.resolved_repos.get_mut("tool").unwrap();
    working.clone_url = fork.path().display().to_string();
    working.owner = "team".into();
    let mut release = hgl_ai_config::ReleaseConfig::default();
    release.repos.insert("tool".into(), Default::default());
    s.release_config = Some(release);
    let owner = Github(Arc::default(), "hhenson");
    let fleet = Github(Arc::default(), "unused");
    let head = Arc::new(Mutex::new(None::<String>));
    let merged = Arc::new(Mutex::new(None::<String>));
    let blocked = Arc::new(Mutex::new(false));
    let closed = Arc::new(Mutex::new(false));
    let http = {
        let head = head.clone();
        let merged = merged.clone();
        let blocked = blocked.clone();
        let closed = closed.clone();
        let branch = branch.clone();
        let base = base.clone();
        let tip = fork.path().join(&reference);
        Arc::new(Scripted::handler(FORGEJO_API, move |req| {
            assert_eq!(
                req.authorization,
                Some(format!("token {PROFILE_TOKEN}").as_str())
            );
            let route = req.url.strip_prefix(FORGEJO_API).unwrap();
            if route == "/user" {
                return Ok(Reply::new(200, r#"{"login":"octo"}"#));
            }
            let route = route.strip_prefix("/repos/team/tool/").unwrap();
            let mut head = head.lock().unwrap();
            let merged = merged.lock().unwrap();
            let pull = json!({"number":7,"user":{"login":"octo"},"draft":false,"mergeable":true,
                "state":if merged.is_some() || *closed.lock().unwrap() {"closed"}else{"open"},"merged":merged.is_some(),"merge_commit_sha":*merged,
                "head":{"ref":branch,"sha":*head,"repo":{"full_name":"team/tool"}},
                "base":{"ref":"main","repo":{"full_name":"team/tool"}},"labels":[]});
            let body = match (req.method, route) {
                (Method::Get, "branches/main") => {
                    json!({"commit":{"id":merged.as_ref().unwrap_or(&base)}})
                }
                (Method::Get, "issues?state=open&type=all&limit=50")
                    if *blocked.lock().unwrap() =>
                {
                    json!([{"id":23,"labels":[{"name":"release-blocker"}]}])
                }
                (Method::Get, "tags?limit=50" | "issues?state=open&type=all&limit=50") => json!([]),
                (Method::Get, path) if path == format!("contents/VERSION?ref={base}") => {
                    blob("1.2.3\n")
                }
                (Method::Get, path) if path == format!("contents/release.toml?ref={base}") => {
                    blob(CONFIG)
                }
                (Method::Get, path)
                    if path == format!("contents/packaging/tool.rb.tmpl?ref={base}") =>
                {
                    blob("url \"{{url:linux}}\"\nsha256 \"{{sha256:linux}}\"\n")
                }
                (Method::Get, "pulls?state=all&limit=50") => {
                    let mut other = pull.clone();
                    other["number"] = json!(8);
                    other["head"]["sha"] = json!(HEAD);
                    other["base"]["ref"] = json!("maintenance");
                    if head.is_none() {
                        json!([other])
                    } else {
                        json!([other, pull])
                    }
                }
                (Method::Post, "pulls") => {
                    assert!(head.is_none());
                    assert_eq!(req.body.unwrap()["head"], branch);
                    *head = Some(std::fs::read_to_string(&tip).unwrap().trim().into());
                    return Err("lost create reply".into());
                }
                (Method::Get, "pulls/7") => pull,
                (Method::Post, "issues/7/labels") => {
                    assert_eq!(req.body.unwrap()["labels"], json!(["tier-1"]));
                    json!([{"name":"tier-1"}])
                }
                (Method::Get, path) if path.starts_with("git/") => {
                    let sha = path.split('?').next().unwrap().rsplit('/').next().unwrap();
                    if path.starts_with("git/trees/") {
                        json!({"sha":sha,"page":1,"total_count":2,"tree":[
                            {"path":"VERSION","sha":new,"type":"blob","mode":"100755"},
                            {"path":"release.toml","sha":cfg,"type":"blob","mode":"100644"}]})
                    } else {
                        json!({"sha":sha,"parents":[{"sha":base}]})
                    }
                }
                _ => panic!("unexpected fork call {route}"),
            };
            Ok(Reply::new(200, body.to_string()).with_header(
                "x-total-count",
                body.as_array().map_or(0, Vec::len).to_string(),
            ))
        }))
    };
    let never = async |_: u64, _: &str| -> Result<bool> { panic!("unexpected landing") };
    let run = || run_bump(&owner, &fleet, &s, &b, options(&config, rev), never);
    let error = Box::pin(CURRENT.scope(http.clone(), run()))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("opening bump PR"), "{error}");
    let commit = fork.resolve_commit(&reference).await.unwrap();
    assert_eq!(fork.parents_of(&commit).await.unwrap(), [base.as_str()]);
    assert_eq!(
        git(&["show", &format!("{commit}:VERSION")], None).await,
        "1.2.4"
    );
    *head.lock().unwrap() = Some(HEAD.into());
    let error = Box::pin(CURRENT.scope(http.clone(), run()))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("exact head"), "{error}");
    *head.lock().unwrap() = Some(commit.clone());
    fleet.0.lock().unwrap().tag_taken = true;
    let error = Box::pin(CURRENT.scope(http.clone(), run()))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("public release tag"), "{error}");
    // Fork main still equals base. An unresolved PR must keep its reservation;
    // an exact closed-unmerged reply releases it even with the public tag taken.
    let reserved = b.build_get("bump.tool").await.unwrap().unwrap();
    *closed.lock().unwrap() = true;
    *head.lock().unwrap() = Some(HEAD.into());
    let err = Box::pin(CURRENT.scope(http.clone(), run()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("exact head"), "{err}");
    assert_eq!(
        b.build_get("bump.tool").await.unwrap().unwrap().revision,
        reserved.revision
    );
    *head.lock().unwrap() = Some(commit.clone());
    let err = Box::pin(CURRENT.scope(http.clone(), run()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("reservation released"), "{err}");
    let retired = b.build_get("bump.tool").await.unwrap().unwrap();
    let cancelled: Value = serde_json::from_slice(&retired.value).unwrap();
    assert_eq!(cancelled["done"], true);
    assert_eq!(cancelled["cancelled"], true);
    assert!(cancelled["landed"].is_null());
    // Reopening an unchanged-base PR must restore the original intent.
    fleet.0.lock().unwrap().tag_taken = false;
    let err = Box::pin(CURRENT.scope(http.clone(), run()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("reopen it"), "{err}");
    assert_eq!(
        b.build_get("bump.tool").await.unwrap().unwrap().revision,
        retired.revision
    );
    *closed.lock().unwrap() = false;
    *blocked.lock().unwrap() = true;
    let error = Box::pin(CURRENT.scope(http.clone(), run()))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("release-blocker"), "{error}");
    let restored = b.build_get("bump.tool").await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&restored.value).unwrap(),
        serde_json::from_slice::<Value>(&reserved.value).unwrap()
    );
    *blocked.lock().unwrap() = false;
    let error = Box::pin(CURRENT.scope(
        http.clone(),
        run_bump(&owner, &fleet, &s, &b, options(&config, rev + 1), never),
    ))
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("original named configuration"),
        "{error}"
    );
    let tree = fork.tree_of(&commit).await.unwrap();
    let m = fork
        .commit_tree(&tree, &[&base, &commit], "merge", &identity, stamp)
        .await
        .unwrap();
    let land = async |n: u64, sha: &str| {
        assert_eq!((n, sha), (7, commit.as_str()));
        git(&["update-ref", "refs/heads/main", &m, &base], None).await;
        *merged.lock().unwrap() = Some(m.clone());
        b.state_put("landed.log", &format!("2026-11-30 tool #7 {m} release"))
            .await?;
        Err::<bool, _>(lost())
    };
    Box::pin(CURRENT.scope(
        http.clone(),
        run_bump(&owner, &fleet, &s, &b, options(&config, rev), land),
    ))
    .await
    .unwrap_err();
    let pending: crate::release_back::version::VersionRecord =
        serde_json::from_slice(&b.build_get("bump.tool").await.unwrap().unwrap().value).unwrap();
    assert!(pending.landed.is_none());
    assert_eq!(pending.rest["pr"], 7);
    let changed = CONFIG.replace("[[release]]", "[[release]]\nname=\"other\"");
    let revision = super::import_config(&b, "tool", &changed)
        .await
        .unwrap()
        .unwrap();
    let active = release::Config::parse("tool", &changed).unwrap();
    let result = Box::pin(CURRENT.scope(
        http.clone(),
        run_bump(&owner, &fleet, &s, &b, options(&active, revision), never),
    ))
    .await
    .unwrap();
    assert_eq!(
        result,
        bump::Outcome::Landed {
            commit: m.clone(),
            tag: "v1.2.4".into()
        }
    );
    assert_eq!(
        Box::pin(CURRENT.scope(http.clone(), run())).await.unwrap(),
        result
    );
    *blocked.lock().unwrap() = true;
    let release::Entry::Sources(release) = config.select("tool", None).unwrap() else {
        panic!()
    };
    let port = bump::GhVersionPort::new(
        &owner,
        &fleet,
        &s,
        (release, rev),
        crate::guard::Guard::new(None, None),
        Duration::ZERO,
        bump::publication_target(&s, "tool").unwrap(),
    )
    .unwrap()
    .with_working(&fleet);
    use crate::release_back::version::VersionPublicPort;
    let error = CURRENT
        .scope(http, port.before_release_back("tool"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("release-blocker"), "{error}");
    let journal: Value =
        serde_json::from_slice(&b.build_get("bump.tool").await.unwrap().unwrap().value).unwrap();
    assert_eq!(journal["landed"], m);
    assert_eq!(journal["tree"], tree);
    assert_eq!(journal["tag_intent"], false);
    assert_eq!(journal["done"], false);
    assert!(git(&["tag", "--list"], None).await.is_empty());
    assert_eq!(owner.0.lock().unwrap().pushes, 0);
    assert_eq!(owner.0.lock().unwrap().requests, 0);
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
