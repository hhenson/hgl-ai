//! Full service rounds over the scripted Forgejo, two Git repositories
//! and real JetStream. A fresh Service on each pass exercises restart.
use super::*;
use crate::{
    Settings,
    land::service::{Service, recovery_pending},
    live_tests::{Hub, forge_gate::GitHttp, hub_with_auth, review_host},
};
use chrono::{DateTime, Utc};
use hgl_ai_install::{
    nats::Auth,
    users::{Registry, Role},
};
use hgl_ai_proto::{Kind as NoteKind, Note, Seat, build::verdict_key};
use std::collections::BTreeMap;

mod owner;
mod reconciliation;
mod review_neon;

const SOL: (&str, &str) = ("r1", "gpt-6.2-sol");
const ASTRA: (&str, &str) = ("r2", "gpt-6.3-astra");

struct Rig {
    fx: Fx,
    s: Settings,
    b: Bus,
    seat: Bus,
    controller: Box<Bus>,
    lander: Bus,
    admin: hgl_ai_bus::Credential,
    coord: String,
    alternate_coord: String,
    console: String,
    builder: String,
    _hub: Hub,
    _http: GitHttp,
    head: String,
    rev: u64,
}

impl Rig {
    async fn new() -> Self {
        Self::with_accounts(false).await
    }

    async fn with_accounts(accounts: bool) -> Self {
        Self::for_repo("alpha", accounts).await
    }

    async fn for_repo(repo: &'static str, accounts: bool) -> Self {
        let r = Box::pin(Self::without_verdict(repo, accounts)).await;
        r.verdict(&r.fx.repos.base, "pass").await;
        r
    }

    async fn without_verdict(repo: &'static str, accounts: bool) -> Self {
        let mut users = Registry::default();
        let admin = users.issue("admin", Role::Admin, false).unwrap();
        let worker = users.issue("review", Role::Seat, false).unwrap();
        let controller = users
            .issue_for_seat(
                "dispatch",
                Role::Controller,
                false,
                Some(&settings().controller),
            )
            .unwrap();
        let landing = users.issue("lander", Role::Lander, false).unwrap();
        let coord = users.issue("coord", Role::Coord, false).unwrap();
        let alternate_coord = users.issue("other-router", Role::Coord, false).unwrap();
        let console = users.issue("console", Role::Console, false).unwrap();
        let builder = users.issue("builder", Role::Builder, false).unwrap();
        let auth = if accounts {
            Auth::Accounts(&users)
        } else {
            Auth::Users(&users)
        };
        let hub = hub_with_auth(&auth).unwrap();
        let connect = async |c: &str| {
            Bus::connect_with(&hub.url, hgl_ai_bus::parse_credential(c).unwrap())
                .await
                .unwrap()
        };
        let b = connect(&admin).await;
        b.provision().await.unwrap();
        review_host(
            &b,
            &[SOL, ASTRA].map(|(seat, model)| (seat, "reviewer", "gpt", model)),
        )
        .await;
        let mut host = b.hosts().await.unwrap().pop().unwrap();
        host.seats[1].effort = Some("high".into());
        b.host_put(&host).await.unwrap();
        let seat = connect(&worker).await;
        let lander = connect(&landing).await;
        let controller = Box::new(connect(&controller).await);
        let mut s = settings();
        let fx = Fx::for_repo(&s.owner, repo);
        crate::live_tests::review_registry(&hub, &users, &mut s, &["r1", "r3", "r22"]);
        let head = fx.repos.head(7);
        s.repos = vec![repo.into()];
        s.pins.clear();
        s.resolved_repos
            .insert(repo.into(), fx.forge().resolved().clone());
        s.repo_credentials.insert(
            repo.into(),
            RoleCredential {
                role: Some("lander".into()),
                token_file: Some(fx.tok.clone()),
                landing_token_file: Some(fx.tok.clone()),
            },
        );
        let bare = &fx.repos.forge;
        git(bare, &["config", "http.receivepack", "true"]);
        git(bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
        let http = GitHttp::serve(
            bare,
            &format!("org/{repo}.git"),
            forge::git_read_header(&s, repo).unwrap(),
        )
        .await;
        s.resolved_repos.get_mut(repo).unwrap().clone_url = http.url.clone();
        s.landing_mirrors
            .insert(repo.into(), fx.repos.mirror.display().to_string());
        let g = s.gates.entry(repo.into()).or_default();
        g.reviewer_keys
            .insert(ASTRA.0.into(), b.nkey_public().unwrap());
        g.reviewer_keys
            .insert(SOL.0.into(), seat.nkey_public().unwrap());
        g.lander_serves = true;
        g.verdicts = vec!["linux".into()];
        let recipe = format!("repo = '{repo}'\n[[step]]\nname = 'test'\nrun = 'true'\n");
        let (_, rev) = hgl_ai_build::store::recipe_put(&b, &recipe, None)
            .await
            .unwrap();
        crate::authors::record(&b, repo, 7, [7], [hgl_ai_proto::Family::Gpt])
            .await
            .unwrap();
        Self {
            fx,
            s,
            b,
            seat,
            controller,
            lander,
            admin: hgl_ai_bus::parse_credential(&admin).unwrap().unwrap(),
            coord,
            alternate_coord,
            console,
            builder,
            _hub: hub,
            _http: http,
            head,
            rev,
        }
    }

    async fn verdict(&self, main: &str, result: &str) {
        self.verdict_for(7, &self.head, main, result).await;
    }

    async fn verdict_for(&self, pr: u64, head: &str, main: &str, result: &str) {
        let key = verdict_key(self.fx.repo, pr, "linux", head, main, self.rev);
        self.b
            .verdict_put(&key, &format!("{head} {main} {result}"))
            .await
            .unwrap();
    }

    async fn receipt(&self, head: &str) {
        self.review(head, SOL).await;
        self.review(head, ASTRA).await;
    }

    async fn review(&self, head: &str, reviewer: (&str, &str)) {
        self.review_for(7, head, reviewer).await;
    }

    async fn review_for(&self, pr: u64, head: &str, reviewer: (&str, &str)) {
        self.review_at(pr, head, &self.fx.repos.base, reviewer)
            .await;
    }

    async fn review_at(&self, pr: u64, head: &str, main: &str, (seat, model): (&str, &str)) {
        let mut receipt = crate::state::parse_receipt(&fixture("receipt.json")).unwrap();
        receipt.repo = self.fx.repo.into();
        receipt.pr = pr;
        receipt.reviewer = Seat::new(seat).unwrap();
        receipt.family = hgl_ai_proto::Family::Gpt;
        receipt.model = model.into();
        receipt.head = head.into();
        receipt.main = main.into();
        let mut note = Note::new(
            receipt.reviewer.clone(),
            self.s.controller.clone(),
            NoteKind::Receipt,
            serde_json::to_string(&receipt).unwrap(),
        );
        note.repo = Some(self.fx.repo.into());
        note.issue = pr;
        note.head = Some(head.into());
        note.receipt_identity = Some((hgl_ai_proto::Role::Reviewer, "gpt".into(), model.into()));
        if seat == ASTRA.0 {
            note.receipt_effort = Some("high".into());
        }
        let publisher = if seat == ASTRA.0 { &self.b } else { &self.seat };
        publisher.send(&note).await.unwrap();
    }

    async fn ask(&self) {
        self.ask_for(7).await;
    }

    async fn ask_for(&self, pr: u64) {
        self.seat.send(&self.ask_note(pr)).await.unwrap();
    }

    fn ask_note(&self, pr: u64) -> Note {
        let mut note = Note::new(
            self.s.controller.clone(),
            Seat::new("operator").unwrap(),
            NoteKind::Note,
            format!(
                "Land: {}#{pr} head {}, --closes 999 --hygiene-read --dry-run",
                self.fx.repo, self.head
            ),
        );
        note.repo = Some(self.fx.repo.into());
        note.issue = pr;
        note.head = Some(self.head.clone());
        note
    }

    async fn withdraw(&self) {
        let mut n = Note::new(
            self.s.controller.clone(),
            Seat::new("operator").unwrap(),
            NoteKind::Note,
            format!("Land update: {}#7 withdrawn.", self.fx.repo),
        );
        n.repo = Some(self.fx.repo.into());
        n.issue = 7;
        n.head = Some(self.head.clone());
        self.b.send(&n).await.unwrap();
    }

    async fn hold_dispatch_for(&self, seat: &Seat) {
        let holds = json!({"holds":[{"id":1,"seats":[seat],"reason":"pause","by":"owner","at":"20261215T000000Z"}]});
        self.b
            .state_put(hgl_ai_proto::dispatch_hold::KEY, &holds.to_string())
            .await
            .unwrap();
    }

    async fn heartbeat(&self) -> Value {
        serde_json::from_str(
            &self
                .b
                .state_get(hgl_ai_proto::LANDER_HEARTBEAT)
                .await
                .unwrap()
                .unwrap()
                .value,
        )
        .unwrap()
    }

    async fn round(&self) {
        self.at(0).await;
    }

    fn hold_pull_read(
        &self,
        offset: usize,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let count = self
            .fx
            .fake
            .calls()
            .iter()
            .filter(|c| c.method == Method::Get && c.path.ends_with("/pulls/7"))
            .count();
        let (arrived, held) = tokio::sync::oneshot::channel();
        let (resume, wait) = tokio::sync::oneshot::channel();
        self.fx.fake.on(
            Method::Get,
            "pulls/7",
            count + offset,
            Hook::Hold(arrived, wait),
        );
        (held, resume)
    }

    async fn at(&self, seconds: i64) {
        self.with_clock(|| DateTime::<Utc>::UNIX_EPOCH + chrono::Duration::seconds(seconds))
            .await;
    }

    async fn with_clock(&self, now: impl Fn() -> DateTime<Utc> + Sync) {
        let mut service = Service::new(
            &self.s,
            &self.lander,
            BTreeMap::from([(self.fx.repo.into(), crate::exec::GhCli::no_github())]),
        )
        .unwrap();
        forge::test_transport::CURRENT
            .scope(self.fx.fake.clone(), Box::pin(service.round(now)))
            .await
            .unwrap();
    }

    async fn notices(&self) -> Vec<String> {
        self.b
            .read_page(std::slice::from_ref(&self.s.controller), 1, 100)
            .await
            .unwrap()
            .0
            .into_iter()
            .filter(|n| n.note.kind == NoteKind::Note)
            .map(|n| n.note.body)
            .collect()
    }

    async fn records(&self) -> Vec<Value> {
        self.b
            .landing_records()
            .await
            .unwrap()
            .into_iter()
            .map(|(_, _, v)| serde_json::from_slice(&v).unwrap())
            .collect()
    }

    async fn assert_once(&self) {
        self.assert_once_for(&[7]).await;
    }

    async fn assert_once_for(&self, issues: &[u64]) {
        let main = assert_landed_once(&self.fx, 7, &self.fx.repos.base);
        assert_eq!(self.fx.repos.landings(), 1);
        assert_eq!(
            logged_for(&self.b, self.fx.repo, 7).await,
            std::slice::from_ref(&main)
        );
        assert!(
            self.b
                .state_get(crate::state::KEY_MAIN)
                .await
                .unwrap()
                .unwrap()
                .value
                .contains(&main)
        );
        assert!(self.b.build_keys("run.").await.unwrap().is_empty());
        let notes = self
            .b
            .read_page(&[Seat::broadcast()], 1, 100)
            .await
            .unwrap()
            .0;
        assert_eq!(
            notes
                .iter()
                .filter(|m| m.note.kind == NoteKind::Landed)
                .map(|m| m.note.issue)
                .collect::<Vec<_>>(),
            issues
        );
        assert_eq!(self.records().await[0]["state"], "landed");
    }
}

#[tokio::test]
async fn complex_gpt_ask_accepts_verified_sol_alone_at_this_head() {
    let mut r = Rig::new().await;
    r.s.gates.get_mut("alpha").unwrap().small_lines = 0;
    r.review(&r.fx.repos.base, ASTRA).await;
    r.ask().await;
    r.round().await;
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    assert!(r.notices().await[0].contains("verified independent review"));
    r.review(&r.head, SOL).await;
    r.round().await;
    r.assert_once().await;
}

#[tokio::test]
async fn empty_round_publishes_one_heartbeat_readable_by_both_doctor_roles() {
    use hgl_ai_proto::LANDER_HEARTBEAT;
    use sha2::{Digest, Sha256};

    let r = Rig::with_accounts(true).await;
    let coord = Bus::connect_with(r.b.url(), hgl_ai_bus::parse_credential(&r.coord).unwrap())
        .await
        .unwrap();
    assert_eq!(coord.credential_role(), Some("coord"));
    assert_eq!(r.lander.credential_role(), Some("lander"));
    let store = r.lander.state_identity().await.unwrap();
    let read = async |bus: &Bus| bus.state_get(LANDER_HEARTBEAT).await.unwrap();
    assert_eq!(read(&r.lander).await, None);
    r.round().await;
    let first = read(&r.lander).await.unwrap();
    assert_eq!(coord.state_identity().await.unwrap(), store);
    assert_eq!(read(&coord).await.unwrap(), first);
    let beat: Value = serde_json::from_str(&first.value).unwrap();
    assert_eq!(beat["errors"], json!([]));
    assert_eq!(beat["process"], std::process::id());
    assert_eq!(
        beat["targets"][r.fx.repo],
        r.s.resolved_repo(r.fx.repo).landing_route()
    );
    assert_eq!(
        beat["mirrors"][r.fx.repo],
        hex::encode(Sha256::digest(r.s.landing_mirror(r.fx.repo).unwrap()))
    );
    assert_eq!(
        beat["invocation"],
        json!(std::env::var("INVOCATION_ID").ok())
    );
    assert_eq!(
        beat["gate_digest"],
        hex::encode(Sha256::digest(serde_json::to_vec(&r.s.gates).unwrap()))
    );
    r.round().await;
    assert!(read(&coord).await.unwrap().revision > first.revision);
    assert!(!recovery_pending(&r.lander, &r.s, r.fx.repo).await.unwrap());
}

#[tokio::test]
async fn removing_the_wrapper_before_its_pin_source_blocks_restart_and_handback() {
    let mut r = Rig::new().await;
    r.s.wrapper = "wrapper".into();
    r.s.repos.push(r.s.wrapper.clone());
    r.s.pins.push(hgl_ai_config::Pin {
        path: "alpha".into(),
        repo: Some("alpha".into()),
        from: None,
        submodule: None,
    });
    let mut wrapper = r.s.resolved_repo("alpha");
    wrapper.repo = r.s.wrapper.clone();
    r.s.resolved_repos.insert("wrapper".into(), wrapper);
    r.s.gates
        .insert("wrapper".into(), r.s.gates["alpha"].clone());
    r.s.landing_mirrors
        .insert("wrapper".into(), "fixture".into());
    r.round().await;
    let beat = r.heartbeat().await;
    assert_eq!(
        beat["targets"]["wrapper"],
        r.s.resolved_repo("wrapper").landing_route()
    );
    assert_eq!(
        beat["mirrors"]["wrapper"],
        r.s.landing_mirror_digest("wrapper").unwrap()
    );
    r.s.gates.get_mut("wrapper").unwrap().lander_serves = false;
    assert!(Service::new(&r.s, &r.lander, BTreeMap::new()).is_err());
    let release = async |settings: &Settings| {
        hgl_ai_install::doctor::lander::released(settings, "wrapper", &r.lander).await
    };
    let refused = release(&r.s).await;
    assert_eq!(refused.level, hgl_ai_install::doctor::Level::Fail);
    assert!(refused.detail.contains("pin source"));
    r.s.gates.get_mut("alpha").unwrap().lander_serves = false;
    assert_eq!(release(&r.s).await.level, hgl_ai_install::doctor::Level::Ok);
}

#[tokio::test]
async fn service_lands_with_existing_verdicts_and_starts_no_build() {
    let r = Rig::new().await;
    r.fx.fake
        .set(|s| s.pulls.get_mut(&7).unwrap().stale_conflict = true);
    r.receipt(&r.head).await;
    r.ask().await;
    r.round().await;
    let heartbeat = r.heartbeat().await;
    assert_eq!(heartbeat["errors"], json!([]));
    assert_eq!(
        heartbeat["running_commit"],
        json!(hgl_ai_bus::upgrade::BUILD_COMMIT)
    );
    assert_eq!(heartbeat["gate_digest"].as_str().unwrap().len(), 64);
    let forge = &r.fx.repos.forge;
    assert_eq!(
        git(forge, &["rev-parse", "main^{tree}"]),
        git(forge, &["rev-parse", &format!("{}^{{tree}}", r.head)])
    );
    r.round().await;
    r.assert_once().await;
}

#[tokio::test]
async fn seat_claiming_controller_can_trigger_only_an_independently_landable_head() {
    let r = Rig::new().await;
    assert!(
        r.seat
            .state_put(hgl_ai_proto::LANDER_HEARTBEAT, "false")
            .await
            .is_err()
    );
    assert!(
        r.seat
            .state_put("controller.runbook.lander.ask.1.1", "false")
            .await
            .is_err()
    );
    let before = r.fx.repos.mirror_main();
    let main =
        r.b.state_get(crate::state::KEY_MAIN)
            .await
            .unwrap()
            .map(|e| e.revision);
    r.ask().await;
    let (stream, seq) = r.b.notes_tail().await.unwrap();
    r.round().await;
    r.round().await;
    let key = format!("{}{stream}.{seq}", hgl_ai_proto::LANDER_ASK_PREFIX);
    let entry = r.lander.state_get(&key).await.unwrap().unwrap();
    let record: Value = serde_json::from_str(&entry.value).unwrap();
    assert_eq!(record["stream"], stream);
    assert_eq!(record["seq"], seq);
    assert_eq!(record["repo"], r.fx.repo);
    assert_eq!(record["pr"], 7);
    assert_eq!(record["head"], r.head);
    assert_eq!(record["state"], "refused");
    assert!(record["reason"].as_str().unwrap().contains("receipt"));
    assert_eq!(record["refused_since"], record["first_check"]);
    assert_eq!(r.notices().await.len(), 1);
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    assert_eq!(r.fx.repos.mirror_main(), before);
    assert_eq!(r.fx.repos.staged(7), None);
    assert_eq!(r.fx.fake.merged(7), None);
    assert_eq!(r.fx.repos.landings(), 0);
    assert_eq!(
        r.b.state_get(crate::state::KEY_MAIN)
            .await
            .unwrap()
            .map(|e| e.revision),
        main
    );
    assert!(logged_for(&r.b, r.fx.repo, 7).await.is_empty());
    assert!(recovery_pending(&r.lander, &r.s, r.fx.repo).await.unwrap());
    r.receipt(&r.head).await;
    r.round().await;
    r.assert_once().await;
}

#[tokio::test]
async fn thread_resolution_changes_only_the_native_land_findings_check() {
    use crate::land::check::{self, Status};
    use hgl_ai_proto::review_thread::{Outcome, Resolve};

    let r = Rig::without_verdict("alpha", true).await;
    let thread = r.fx.fake.thread(7, &r.s.owner);
    let draft = Resolve {
        repo: "alpha".into(),
        pr: 7,
        thread,
        head: r.head.clone(),
        reply: "Fixed in this revision.".into(),
    };
    forge::test_transport::CURRENT
        .scope(r.fx.fake.clone(), async {
            let report = async || {
                let gh = crate::exec::GhCli::no_github();
                let reader = forge::for_repo(&gh, &r.s, "alpha")
                    .unwrap()
                    .with_existing_findings(&r.seat);
                Box::pin(check::check(
                    &reader,
                    &r.s,
                    &r.seat,
                    "alpha",
                    7,
                    Some(&r.head),
                ))
                .await
                .unwrap()
            };
            let before = report().await;
            assert_eq!(before.lines[3].status, Status::Fails, "{}", before.text());
            assert!(
                before.lines[3].record.contains("unresolved review threads"),
                "{}",
                before.text()
            );
            let resolve = async |seat: &Seat, draft| {
                Box::pin(crate::thread_resolve::dispatch(
                    &r.s,
                    &r.controller,
                    seat,
                    draft,
                ))
                .await
                .unwrap()
            };
            let controller = &r.s.controller;
            assert_eq!(
                resolve(&Seat::new("w1").unwrap(), draft.clone()).await,
                Outcome::Forbidden
            );
            let stale = Resolve {
                head: r.fx.repos.base.clone(),
                ..draft.clone()
            };
            assert_eq!(
                resolve(controller, stale).await,
                Outcome::StaleHead {
                    head: r.head.clone()
                }
            );
            assert_eq!(r.fx.fake.state().reviews.len(), 1);
            assert_eq!(resolve(controller, draft.clone()).await, Outcome::Resolved);
            assert_eq!(resolve(controller, draft).await, Outcome::AlreadyResolved);
            r.fx.fake.set(|s| {
                assert_eq!(s.reviews.len(), 2);
                assert_eq!(s.reviews[1].1["commit_id"], r.head);
                assert!(
                    s.reviews[1].2["body"]
                        .as_str()
                        .unwrap()
                        .contains("Fixed in this revision.")
                );
            });
            let after = report().await;
            assert_eq!(after.lines[3].status, Status::Holds, "{}", after.text());
            r.fx.fake.set(|s| {
                s.reviews.pop().unwrap();
            });
            let removed = report().await;
            assert_eq!(removed.lines[3], before.lines[3], "{}", removed.text());
            for i in [1, 4] {
                assert_ne!(before.lines[i].status, Status::Holds, "{}", before.text());
                assert_eq!(before.lines[i], after.lines[i]);
                assert_eq!(before.lines[i], removed.lines[i]);
            }
            assert_eq!(r.fx.repos.main(), r.fx.repos.base);
        })
        .await;
}

#[tokio::test]
async fn service_refuses_incomplete_or_failed_evidence_once() {
    for case in [
        "old receipt",
        "failed build",
        "finding",
        "hold",
        "sign-off",
        "closing",
        "conflict",
    ] {
        let mut r = Rig::new().await;
        r.receipt(if case == "old receipt" {
            &r.fx.repos.base
        } else {
            &r.head
        })
        .await;
        match case {
            "failed build" => r.verdict(&r.fx.repos.base, "fail").await,
            "finding" => {
                r.fx.fake.thread(7, "r5");
            }
            "hold" => r.fx.fake.set(|s| s.set_labels(7, &["hold"])),
            "sign-off" => r.s.gates.get_mut("alpha").unwrap().owner_bar = true,
            "closing" => r
                .fx
                .fake
                .set(|s| s.pulls.get_mut(&7).unwrap().body = Some("Does not close #999.".into())),
            "conflict" => {
                let git_repos = &r.fx.repos;
                git(
                    &git_repos.work,
                    &["checkout", "-q", "--detach", &git_repos.base],
                );
                std::fs::write(git_repos.work.join("b.txt"), "conflicting\n").unwrap();
                git(&git_repos.work, &["add", "."]);
                git(&git_repos.work, &["commit", "-q", "-m", "conflict"]);
                git(
                    &git_repos.work,
                    &[
                        "push",
                        "-q",
                        git_repos.forge.to_str().unwrap(),
                        "HEAD:refs/heads/main",
                    ],
                );
            }
            _ => {}
        }
        let before = r.fx.repos.main();
        r.ask().await;
        r.round().await;
        r.at(1801).await;
        let records = r.records().await;
        assert_eq!(r.fx.repos.main(), before, "{case}");
        assert_eq!(records[0]["state"], "refused", "{case}: {records:?}");
        assert_eq!(
            records[0]["refused_since"], "1970-01-01T00:00:00Z",
            "{case}: {records:?}"
        );
        assert_eq!(r.notices().await.len(), 1, "{case}: {records:?}");
    }
}

#[tokio::test]
async fn stale_ask_is_cached_across_restart_and_withdrawn_or_disabled_asks_are_skipped() {
    let mut r = Rig::new().await;
    r.ask().await;
    r.s.gates.get_mut("alpha").unwrap().lander_serves = false;
    r.round().await;
    assert!(r.fx.fake.calls().is_empty());
    r.s.gates.get_mut("alpha").unwrap().lander_serves = true;
    r.fx.repos.push_to_pull(7);
    r.round().await;
    let reads = r.fx.fake.calls().len();
    assert_eq!(r.records().await[0]["state"], "closed");
    r.round().await;
    assert_eq!(reads, r.fx.fake.calls().len());
    r.head = r.fx.repos.head(7);
    r.ask().await;
    r.withdraw().await;
    r.round().await;
    assert_eq!(reads, r.fx.fake.calls().len());
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
}

#[tokio::test]
async fn service_resumes_after_main_moves_and_alerts_once_after_ten_minutes() {
    let r = Rig::new().await;
    r.ask().await;
    r.receipt(&r.head).await;
    for i in 1..=3 {
        r.fx.fake.on(
            Method::Post,
            "pulls/7/merge",
            i,
            Hook::Fail(Reply::new(500, "{}")),
        );
    }
    r.round().await;
    let moved = r.fx.repos.main();
    assert_ne!(moved, r.fx.repos.base);
    assert_eq!(r.records().await[0]["state"], "partial");
    r.at(599).await;
    assert!(r.notices().await.is_empty());
    r.at(600).await;
    r.at(601).await;
    r.assert_once().await;
    assert_eq!(r.fx.repos.main(), moved);
    assert_eq!(r.notices().await.len(), 1);
}

#[tokio::test]
async fn slow_first_ask_does_not_age_a_later_partial() {
    use std::sync::atomic::{AtomicI64, Ordering};
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    // An older ask at the wrong head spends 610 seconds in confirmation.
    r.ask_for(8).await;
    r.ask().await;
    let seconds = Arc::new(AtomicI64::new(0));
    let elapsed = seconds.clone();
    r.fx.fake.on(
        Method::Get,
        "pulls/8",
        1,
        Hook::Before(Box::new(move || {
            elapsed.store(610, Ordering::SeqCst);
        })),
    );
    for i in 1..=3 {
        r.fx.fake.on(
            Method::Post,
            "pulls/7/merge",
            i,
            Hook::Fail(Reply::new(500, "{}")),
        );
    }
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(crate::land::check::dispatch_fixture::BEFORE_HOLDS.scope(
        barrier.clone(),
        r.with_clock(|| {
            DateTime::<Utc>::UNIX_EPOCH + chrono::Duration::seconds(seconds.load(Ordering::SeqCst))
        }),
    ));
    tokio::select! {
        _ = &mut pass => panic!("did not reach the later ask"),
        _ = barrier.wait() => {}
    }
    assert_eq!(seconds.fetch_add(20, Ordering::SeqCst), 610);
    tokio::join!(barrier.wait(), pass);
    let records = r.records().await;
    let later = records.iter().find(|r| r["pr"] == 7).unwrap();
    assert_eq!(later["state"], "partial");
    assert_eq!(later["partial_since"], "1970-01-01T00:10:30Z");
    assert_eq!(later["partial_since"], later["last_check"]);
    r.at(630).await;
    r.at(1229).await;
    assert!(r.notices().await.is_empty());
    r.at(1230).await;
    r.at(1231).await;
    assert_eq!(r.notices().await.len(), 1);
    assert_eq!(r.fx.repos.landings(), 1);
}

#[tokio::test]
async fn service_waits_for_the_new_tree_after_main_advances() {
    let r = Rig::new().await;
    r.ask().await;
    r.receipt(&r.head).await;
    let main = r.fx.repos.advance_main();
    r.review_at(7, &r.head, &main, SOL).await;
    r.round().await;
    assert_eq!(r.records().await[0]["state"], "waiting");
    assert!(recovery_pending(&r.lander, &r.s, r.fx.repo).await.unwrap());
    assert_eq!(r.fx.repos.main(), main);
    assert!(r.notices().await.is_empty());
    assert!(r.b.build_keys("run.").await.unwrap().is_empty());
    r.verdict(&main, "pass").await;
    r.round().await;
    assert_landed_once(&r.fx, 7, &main);
}

#[tokio::test]
async fn service_cannot_stage_without_second_host_and_reuses_the_provider_alert() {
    let mut r = Rig::new().await;
    r.s.landing_mirrors.insert(
        "alpha".into(),
        r.fx._dir.path().join("missing").display().to_string(),
    );
    r.receipt(&r.head).await;
    r.ask().await;
    r.round().await;
    r.round().await;
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    let notices = r.notices().await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("second host"));
}

#[tokio::test]
async fn service_and_gh_land_contend_for_the_same_lease_on_one_tip() {
    use tokio::sync::oneshot;
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let (arrived, held) = oneshot::channel();
    let (resume, wait) = oneshot::channel();
    r.fx.fake
        .on(Method::Post, "pulls/7/merge", 1, Hook::Hold(arrived, wait));
    let mut first = Box::pin(r.round());
    tokio::select! {
        _ = &mut first => panic!("service did not reach the merge acknowledgement"),
        result = held => result.unwrap(),
    }
    let mut off = hgl_ai_config::Config::new("fixture");
    off.github.repos = vec![r.fx.repo.into()];
    off.github.gate.clear();
    let off = Settings::from_config(&off).unwrap();
    let released = || hgl_ai_install::doctor::lander::released(&off, r.fx.repo, &r.lander);
    assert_eq!(released().await.level, hgl_ai_install::doctor::Level::Fail);
    r.round().await;
    let attempt = Box::pin(crate::land::land(
        &crate::exec::GhCli::no_github(),
        &r.s,
        &r.b,
        "alpha",
        7,
        &r.head,
        &crate::land::LandOpts {
            lock_wait: std::time::Duration::ZERO,
            ..Default::default()
        },
    ))
    .await;
    assert!(matches!(attempt, Err(Error::Locked(_))), "{attempt:?}");
    resume.send(()).unwrap();
    first.await;
    r.round().await;
    r.assert_once().await;
    assert_eq!(released().await.level, hgl_ai_install::doctor::Level::Ok);
    assert!(!recovery_pending(&r.lander, &r.s, r.fx.repo).await.unwrap());
}

#[tokio::test]
async fn withdrawal_while_staging_stops_dispatch() {
    withdrawal_stops_dispatch(false).await;
}

#[tokio::test]
async fn withdrawal_during_final_pull_read_stops_dispatch() {
    withdrawal_stops_dispatch(true).await;
}

async fn withdrawal_stops_dispatch(at_final_read: bool) {
    use tokio::sync::oneshot;
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let (arrived, held) = oneshot::channel();
    let (resume, wait) = oneshot::channel();
    r.fx.fake.on(Method::Get, "", 2, Hook::Hold(arrived, wait));
    let mut first = Box::pin(r.round());
    tokio::select! {
        _ = &mut first => panic!("service did not stage"),
        result = held => result.unwrap(),
    }
    let resume = if at_final_read {
        // The provider confirms the target, then the gate reads it for holds.
        let (held, release) = r.hold_pull_read(2);
        resume.send(()).unwrap();
        tokio::select! {
            _ = &mut first => panic!("did not reach final pull read"),
            result = held => result.unwrap(),
        }
        release
    } else {
        resume
    };
    r.withdraw().await;
    assert!(
        crate::land::queue::history(&r.b, &r.s)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    resume.send(()).unwrap();
    first.await;
    r.round().await;
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    assert_eq!(r.fx.fake.merged(7), None);
    assert!(r.notices().await.is_empty());
}

#[tokio::test]
async fn dispatch_boundary_expiry_without_a_publish_stops_the_push() {
    use crate::land::check::dispatch_fixture::BEFORE_HOLDS;
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let (stream, seq) = r.b.notes_tail().await.unwrap();
    let hgl_ai_bus::Credential::Nkey { seed, .. } = &r.admin else {
        unreachable!()
    };
    let client = async_nats::ConnectOptions::with_nkey(seed.clone())
        .connect(r.b.url())
        .await
        .unwrap();
    let notes = async_nats::jetstream::new(client)
        .get_stream(hgl_ai_proto::STREAM_NOTES)
        .await
        .unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(BEFORE_HOLDS.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut pass => panic!("no final hold read"),
        _ = barrier.wait() => {}
    }
    notes.purge().await.unwrap();
    assert_eq!(r.b.notes_window().await.unwrap(), (stream, seq + 1, seq));
    tokio::join!(barrier.wait(), pass);
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    assert_eq!(r.fx.fake.merged(7), None);
    assert_eq!(r.records().await[0]["state"], "waiting");
    r.round().await;
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
}

#[tokio::test]
async fn dispatch_boundary_withdrawal_during_mode_and_scope_reads() {
    dispatch_boundary_stop(true).await;
}

#[tokio::test]
async fn dispatch_boundary_controller_hold_during_lease_and_rate_checks() {
    dispatch_boundary_stop(false).await;
}

async fn dispatch_boundary_stop(withdraw: bool) {
    use crate::land::check::dispatch_fixture::{BEFORE_GUARD, BEFORE_HOLDS};
    use std::sync::Arc;
    use tokio::sync::Barrier;

    let r = Rig::new().await;
    r.receipt(&r.head).await;
    let ask = r.ask_note(7);
    let original = r.seat.send(&ask).await.unwrap();
    let point = if withdraw {
        &BEFORE_HOLDS
    } else {
        &BEFORE_GUARD
    };
    let barrier = Arc::new(Barrier::new(2));
    let mut first = Box::pin(point.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut first => panic!("did not reach final dispatch checks"),
        _ = barrier.wait() => {}
    }
    if withdraw {
        r.withdraw().await;
    } else {
        r.hold_dispatch_for(&r.s.controller).await;
    }
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    tokio::join!(barrier.wait(), first);
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    assert_eq!(r.fx.fake.merged(7), None);
    assert!(logged(&r.b, 7).await.is_empty());
    assert!(r.notices().await.is_empty());
    let record = &r.records().await[0];
    assert_eq!(record["state"], "waiting");
    assert_eq!(record["active"], true);
    let reason = if withdraw {
        "Notes changed"
    } else {
        "dispatch hold #1"
    };
    assert!(
        record["reason"].as_str().unwrap().contains(reason),
        "{record}"
    );
    assert!(
        crate::progress::read(&r.b, "alpha", 7)
            .await
            .unwrap()
            .is_none()
    );

    if withdraw {
        r.round().await;
        assert_eq!(r.records().await[0]["state"], "closed");
        assert_eq!(r.fx.repos.main(), r.fx.repos.base);
        // Two asks in one UTC second can have identical envelopes. Reuse
        // the first verbatim and identify the new event after withdrawal.
        let renewed = r
            .seat
            .send_with_id(&ask, "replacement-ask-after-withdrawal")
            .await
            .unwrap();
        assert!(!renewed.duplicate, "{renewed:?}");
        assert!(renewed.seq > original.seq);
    } else {
        r.hold_dispatch_for(&Seat::new("w1").unwrap()).await;
    }
    r.round().await;
    assert_landed_once(&r.fx, 7, &r.fx.repos.base);
    assert_eq!(r.fx.repos.landings(), 1);
    assert_eq!(logged(&r.b, 7).await.len(), 1);
    assert!(r.b.build_keys("run.").await.unwrap().is_empty());
}

#[tokio::test]
async fn controller_dispatch_hold_during_final_ask_replay_stops_the_push() {
    use crate::land::queue::BEFORE_ASK_READ;
    use tokio::sync::oneshot;
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let (arrived, staged) = oneshot::channel();
    let (resume, wait) = oneshot::channel();
    r.fx.fake.on(Method::Get, "", 2, Hook::Hold(arrived, wait));
    let mut first = Box::pin(r.round());
    tokio::select! {
        _ = &mut first => panic!("service did not stage"),
        result = staged => result.unwrap(),
    }
    // Only arm the replay hook after the earlier gate checks have run.
    let (arrived, replay) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let hook: futures::future::BoxFuture<'static, ()> = Box::pin(async move {
        arrived.send(()).unwrap();
        wait.await.unwrap();
    });
    let mut first = Box::pin(BEFORE_ASK_READ.scope(std::cell::Cell::new(Some(hook)), first));
    resume.send(()).unwrap();
    tokio::select! {
        _ = &mut first => panic!("no final ask replay"),
        result = replay => result.unwrap(),
    }
    r.hold_dispatch_for(&r.s.controller).await;
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    release.send(()).unwrap();
    first.await;
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    assert_eq!(r.fx.fake.merged(7), None);
    assert!(
        r.records().await[0]["reason"]
            .as_str()
            .unwrap()
            .contains("dispatch hold #1")
    );
    assert!(r.notices().await.is_empty());

    // An unrelated seat's hold leaves the same ask eligible.
    r.hold_dispatch_for(&Seat::new("w1").unwrap()).await;
    r.round().await;
    r.assert_once().await;
}

#[tokio::test]
async fn lander_receives_ask_receipt_verdict_and_main_wakeups() {
    use futures::StreamExt;
    let r = Rig::with_accounts(true).await;
    let mut changes = r
        .lander
        .landing_changes(&r.s.review_inboxes())
        .await
        .unwrap();
    r.ask().await;
    changes.next().await.unwrap().unwrap();
    r.review(&r.head, SOL).await;
    changes.next().await.unwrap().unwrap();
    r.verdict(&r.fx.repos.base, "pass").await;
    changes.next().await.unwrap().unwrap();
    r.b.state_put(crate::state::KEY_MAIN, "changed")
        .await
        .unwrap();
    changes.next().await.unwrap().unwrap();
}

#[tokio::test]
async fn unreadable_tier_on_target_or_peer_defers_a_ready_ask() {
    for pr in [8, 7] {
        let mut r = Rig::new().await;
        r.s.gates.get_mut("alpha").unwrap().batch_landing = true;
        let peer = r.fx.repos.head(8);
        crate::authors::record(&r.b, "alpha", 8, [8], [hgl_ai_proto::Family::Gpt])
            .await
            .unwrap();
        r.verdict_for(8, &peer, &r.fx.repos.base, "pass").await;
        for reviewer in [SOL, ASTRA] {
            r.review_for(8, &peer, reviewer).await;
        }
        r.receipt(&r.head).await;
        r.ask().await;
        r.fx.fake.set(|repo| {
            repo.pulls.get_mut(&pr).unwrap().branch = Some(format!("release-bump/{pr}"));
            repo.set_labels(pr, &["tier-3"]);
        });
        let path = format!("pulls/{pr}/files");
        r.fx.fake
            .on(Method::Get, &path, 1, Hook::Fail(Reply::new(502, "{}")));
        r.round().await;
        assert!(r.fx.fake.calls().iter().any(|c| c.path.ends_with(&path)));
        assert_eq!(r.fx.repos.main(), r.fx.repos.base);
        assert_eq!(r.heartbeat().await["errors"], json!(["forge"]));
        assert_eq!(r.records().await[0]["state"], "waiting");
        assert!(r.notices().await.is_empty());
        r.fx.fake
            .set(|repo| repo.pulls.get_mut(&pr).unwrap().branch = None);
        r.round().await;
        assert_eq!(r.heartbeat().await["errors"], json!([]));
        let record = &r.records().await[0];
        assert!(
            record["reason"]
                .as_str()
                .unwrap()
                .contains("also ready: #8"),
            "{record}"
        );
        assert_eq!(r.fx.repos.main(), r.fx.repos.base);
        r.s.gates.get_mut("alpha").unwrap().batch_landing = false;
        r.round().await;
        r.assert_once().await;
    }
}

#[tokio::test]
async fn unreadable_forge_defers_until_a_healthy_round() {
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    r.fx.fake
        .on(Method::Get, "pulls/7", 1, Hook::Fail(Reply::new(500, "{}")));
    r.round().await;
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    assert_eq!(r.heartbeat().await["errors"], json!(["forge"]));
    assert!(r.notices().await.is_empty());
    r.round().await;
    r.assert_once().await;
}

#[tokio::test]
async fn service_finishes_the_journal_after_landed_notes_close_the_ask() {
    let r = Rig::with_accounts(true).await;
    r.receipt(&r.head).await;
    r.ask().await;
    r.b.state_put("test.fault.notes-done", "stop")
        .await
        .unwrap();
    r.round().await;
    assert_eq!(r.records().await[0]["state"], "partial");
    assert!(
        r.lander
            .lock_get(&hgl_ai_proto::land_lock_key(r.fx.repo))
            .await
            .unwrap()
            .is_none()
    );
    assert!(recovery_pending(&r.lander, &r.s, r.fx.repo).await.unwrap());
    assert!(
        crate::land::queue::history(&r.b, &r.s)
            .await
            .unwrap()
            .is_empty()
    );
    r.b.state_del("test.fault.notes-done").await.unwrap();
    r.round().await;
    r.assert_once().await;
    assert!(!recovery_pending(&r.lander, &r.s, r.fx.repo).await.unwrap());
}

#[tokio::test]
async fn service_rejects_a_head_pushed_after_the_report_passed() {
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let (arrived, held) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    r.fx.fake.on(Method::Get, "", 2, Hook::Hold(arrived, wait));
    let mut first = Box::pin(r.round());
    tokio::select! {
        _ = &mut first => panic!("service did not stage"),
        result = held => result.unwrap(),
    }
    r.fx.repos.push_to_pull(7);
    resume.send(()).unwrap();
    first.await;
    r.round().await;
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    assert_eq!(r.records().await[0]["state"], "closed");
}

#[tokio::test]
async fn daemon_wakes_on_an_ask_after_the_initial_round() {
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    let mut heartbeat =
        r.b.state_watch(&[hgl_ai_proto::LANDER_HEARTBEAT])
            .await
            .unwrap();
    let mut service = Service::new(
        &r.s,
        &r.lander,
        BTreeMap::from([("alpha".into(), crate::exec::GhCli::no_github())]),
    )
    .unwrap();
    let serve = forge::test_transport::CURRENT.scope(r.fx.fake.clone(), Box::pin(service.run()));
    tokio::select! {
        result = serve => panic!("daemon exited: {result:?}"),
        _ = async {
            heartbeat.next().await.unwrap().unwrap();
            assert!(r.fx.fake.calls().is_empty());
            let mut saved = r.b.state_watch(&[&format!("{}>", hgl_ai_proto::LANDER_ASK_PREFIX)]).await.unwrap();
            r.ask().await;
            saved.next().await.unwrap().unwrap(); // Before entry.
            saved.next().await.unwrap().unwrap(); // After the merge.
        } => {}
    }
    r.assert_once().await;
}

#[tokio::test]
async fn unreadable_hub_hold_does_not_authorize_a_landing() {
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    r.b.state_put(hgl_ai_proto::dispatch_hold::KEY, "{")
        .await
        .unwrap();
    r.round().await;
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    assert_eq!(r.heartbeat().await["errors"], json!(["hub"]));
    assert!(r.notices().await.is_empty());
}

#[tokio::test]
async fn a_controller_hold_freeze_or_moved_base_during_staging_stops_the_push() {
    use tokio::sync::oneshot;
    for stop in ["hold", "freeze", "moved base"] {
        let r = Rig::new().await;
        r.receipt(&r.head).await;
        r.ask().await;
        let (arrived, held) = oneshot::channel();
        let (resume, wait) = oneshot::channel();
        r.fx.fake.on(Method::Get, "", 2, Hook::Hold(arrived, wait));
        let mut first = Box::pin(r.round());
        tokio::select! {
            _ = &mut first => panic!("service did not stage"),
            result = held => result.unwrap(),
        }
        let mut expected = r.fx.repos.base.clone();
        if stop == "moved base" {
            expected = r.fx.repos.advance_main();
        } else if stop == "freeze" {
            r.fx.fake.set(|repo| repo.set_labels(7, &["freeze"]));
        } else {
            r.hold_dispatch_for(&r.s.controller).await;
        }
        resume.send(()).unwrap();
        first.await;
        assert_eq!(r.fx.repos.main(), expected);
        assert_eq!(r.fx.fake.merged(7), None);
    }
}

#[tokio::test]
async fn github_service_refuses_before_any_approval() {
    let mut r = Rig::new().await;
    r.s.resolved_repos.clear();
    assert!(r.s.github_serves("alpha"));
    assert!(Service::new(&r.s, &r.lander, BTreeMap::new()).is_err());
    assert!(r.fx.fake.calls().is_empty());
}

#[tokio::test]
async fn recovery_needs_no_open_pull_list_and_keeps_the_journal_through_a_hold() {
    use tokio::sync::oneshot;
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    r.fx.fake.on(
        Method::Post,
        "pulls/7/merge",
        1,
        Hook::Fail(Reply::new(500, "{}")),
    );
    r.round().await;
    assert_eq!(r.records().await[0]["state"], "partial");
    let listings = || {
        r.fx.fake
            .calls()
            .iter()
            .filter(|c| c.path.ends_with("/pulls"))
            .count()
    };
    let initial = listings();
    r.fx.fake.on(
        Method::Get,
        "pulls",
        initial + 1,
        Hook::Fail(Reply::new(500, "{}")),
    );
    let (arrived, held) = oneshot::channel();
    let (resume, wait) = oneshot::channel();
    r.fx.fake
        .on(Method::Post, "pulls/7/merge", 2, Hook::Hold(arrived, wait));
    let mut recovery = Box::pin(r.round());
    tokio::select! {
        _ = &mut recovery => panic!("recovery did not reach the staged landing"),
        result = held => result.unwrap(),
    }
    r.b.state_put("hold", "2100-01-01T00:00:00Z").await.unwrap();
    resume.send(()).unwrap();
    recovery.await;
    assert!(r.fx.fake.merged(7).is_some());
    assert_eq!(r.records().await[0]["active"], true);
    r.withdraw().await;
    r.b.state_del("hold").await.unwrap();
    r.round().await;
    r.assert_once().await;
    assert_eq!(initial, listings());
}

#[tokio::test]
async fn delayed_acknowledgement_after_queue_confirmation_finishes_once() {
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    r.fx.fake.on(
        Method::Post,
        "pulls/7/merge",
        1,
        Hook::Fail(Reply::new(500, "{}")),
    );
    r.round().await;
    assert_eq!(r.records().await[0]["state"], "partial");
    let moved = r.fx.repos.main();
    assert_ne!(moved, r.fx.repos.base);
    // The queue still sees an open PR. Delay the recovery read until
    // the provider has acknowledged the previous push.
    let (held, resume) = r.hold_pull_read(2);
    let mut pass = Box::pin(r.round());
    tokio::select! {
        _ = &mut pass => panic!("no recovery read"),
        result = held => result.unwrap(),
    }
    assert!(
        r.fx.forge()
            .resume_landing(&r.fx.target(7), Guard::new(None, None))
            .await
            .unwrap()
    );
    r.withdraw().await;
    resume.send(()).unwrap();
    pass.await;
    r.round().await;
    assert_eq!(r.fx.repos.main(), moved);
    assert!(r.notices().await.is_empty());
    r.assert_once().await;
}

#[tokio::test]
async fn partial_resume_head_move_survives_a_lost_ask_checkpoint() {
    // The original ask owns the result even after withdrawal.
    for withdrawn in [false, true] {
        resume_before_checkpoint(withdrawn, false).await;
    }
}

#[tokio::test]
async fn lost_journal_and_ask_checkpoint_recover_an_open_ask() {
    resume_before_checkpoint(false, true).await;
}

#[tokio::test]
async fn lost_journal_and_ask_checkpoint_recover_a_withdrawn_ask() {
    resume_before_checkpoint(true, true).await;
}

async fn lose_ask_checkpoint(withdrawn: bool, fail_journal: bool) -> (Rig, String, String) {
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let (stream, seq) = r.b.notes_tail().await.unwrap();
    let key = format!("{}{stream}.{seq}", hgl_ai_proto::LANDER_ASK_PREFIX);
    r.fx.fake.on(
        Method::Post,
        "pulls/7/merge",
        1,
        Hook::Fail(Reply::new(500, "{}")),
    );
    r.round().await;
    let main = r.fx.repos.main();
    let partial = r.b.state_get(&key).await.unwrap().unwrap();
    assert_eq!(r.records().await[0]["state"], "partial");
    assert_eq!(r.fx.repos.staged(7).as_ref(), Some(&main));
    if withdrawn {
        r.withdraw().await;
    }
    if fail_journal {
        r.b.state_put("test.fault.intent", "1").await.unwrap();
    }
    let repos = r.fx.repos.clone();
    r.fx.fake.on(
        Method::Post,
        "pulls/7/merge",
        2,
        Hook::Before(Box::new(move || {
            repos.push_to_pull(7);
        })),
    );
    let pause = r.lander.pause_write_fixture(&key, 0);
    let mut pass = Box::pin(r.round());
    tokio::select! {
        _ = &mut pass => panic!("no ask checkpoint"),
        _ = pause.wait() => {}
    }
    assert!(r.fx.fake.merged(7).is_some());
    assert_eq!(r.fx.repos.staged(7).as_ref(), fail_journal.then_some(&main));
    let p = crate::progress::read(&r.b, "alpha", 7)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(p.service_ask.as_ref(), Some(&key));
    assert_eq!(
        p.head_moved.map(|m| m.ask),
        (!fail_journal).then(|| key.clone())
    );
    // Lose the CAS to an unchanged partial record.
    r.b.state_put(&key, &partial.value).await.unwrap();
    pause.wait().await;
    pass.await;
    assert!(r.notices().await.is_empty());
    if fail_journal {
        r.b.state_del("test.fault.intent").await.unwrap();
    } else if !withdrawn {
        r.withdraw().await;
    }
    (r, key, main)
}

async fn resume_before_checkpoint(withdrawn: bool, fail_journal: bool) {
    let (r, key, main) = Box::pin(lose_ask_checkpoint(withdrawn, fail_journal)).await;
    r.round().await;
    r.round().await;
    assert_eq!(r.records().await[0]["state"], "head_moved");
    let p = crate::progress::read(&r.b, "alpha", 7)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(p.head_moved.unwrap().ask, key);
    let notices = r.notices().await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("reopen"));
    assert!(notices[0].contains(crate::short(&r.fx.repos.head(7))));
    assert_eq!(r.fx.repos.landings(), 1);
    assert_eq!(r.fx.repos.main(), main);
    assert_eq!(r.fx.repos.mirror_main(), main);
    assert_eq!(r.fx.repos.staged(7), None);
    assert_eq!(
        r.fx.fake
            .calls()
            .iter()
            .filter(|c| c.method == Method::Post && c.path.ends_with("/pulls/7/merge"))
            .count(),
        2
    );
}

#[tokio::test]
async fn retained_head_move_waits_for_both_mains_without_repairing_either() {
    let (r, _, main) = lose_ask_checkpoint(true, true).await;
    let repos = &r.fx.repos;
    for host in [&repos.forge, &repos.mirror] {
        // Simulate a host showing its pre-merge main until reconciliation.
        git(host, &["update-ref", "refs/heads/main", &repos.base, &main]);
        r.round().await;
        assert_eq!(r.records().await[0]["state"], "partial");
        assert!(r.notices().await.is_empty());
        assert_eq!(repos.staged(7).as_ref(), Some(&main));
        git(host, &["update-ref", "refs/heads/main", &main, &repos.base]);
    }
    r.round().await;
    assert_eq!(r.records().await[0]["state"], "head_moved");
    assert_eq!(r.notices().await.len(), 1);
    assert_eq!(repos.staged(7), None);
}

async fn changed_open_pull_without_checkpoints() -> (Rig, String, String, String) {
    use crate::land::check::dispatch_fixture::BEFORE_PRIMARY_CONFIRMATION;
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let (stream, seq) = r.b.notes_tail().await.unwrap();
    let key = format!("{}{stream}.{seq}", hgl_ai_proto::LANDER_ASK_PREFIX);
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(BEFORE_PRIMARY_CONFIRMATION.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut pass => panic!("primary push did not finish"),
        _ = barrier.wait() => {}
    }
    assert_ne!(r.fx.repos.main(), r.fx.repos.base);
    // Move the head after the primary push. Both pushes finish, but Forgejo
    // leaves the PR open and neither result checkpoint survives.
    let repos = &r.fx.repos;
    let new = repos.push_to_pull(7);
    r.b.state_put("test.fault.intent", "1").await.unwrap();
    let active = r.b.state_get(&key).await.unwrap().unwrap();
    let pause = r.lander.pause_write_fixture(&key, 0);
    tokio::select! {
        _ = &mut pass => panic!("no ask checkpoint"),
        _ = async { barrier.wait().await; pause.wait().await; } => {}
    }
    r.b.state_put(&key, &active.value).await.unwrap();
    pause.wait().await;
    pass.await;
    r.b.state_del("test.fault.intent").await.unwrap();
    let main = repos.main();
    assert_eq!(repos.landings(), 1);
    assert_eq!(repos.mirror_main(), main);
    assert_eq!(repos.staged(7).as_ref(), Some(&main));
    assert_eq!(r.fx.fake.merged(7), None);
    (r, key, main, new)
}

#[tokio::test]
async fn changed_open_pull_waits_for_primary_to_confirm_the_mirrored_landing() {
    let (r, key, main, new) = changed_open_pull_without_checkpoints().await;
    let repos = &r.fx.repos;
    git(
        &repos.forge,
        &["update-ref", "refs/heads/main", &repos.base, &main],
    );
    r.round().await;
    let record = &r.records().await[0];
    assert_eq!(record["state"], "partial");
    assert_eq!(record["active"], true);
    assert!(r.notices().await.is_empty());
    assert_eq!(repos.staged(7).as_ref(), Some(&main));
    assert_eq!(repos.mirror_main(), main);
    git(
        &repos.forge,
        &["update-ref", "refs/heads/main", &main, &repos.base],
    );
    r.round().await;
    r.round().await;
    let notices = r.notices().await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("left open"));
    assert!(notices[0].contains(crate::short(&new)));
    let p = crate::progress::read(&r.b, "alpha", 7)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(p.head_moved.unwrap().ask, key);
    assert_eq!(r.records().await[0]["state"], "head_moved");
    assert_eq!(repos.landings(), 1);
    assert_eq!(repos.main(), main);
    assert_eq!(repos.mirror_main(), main);
    assert_eq!(repos.staged(7), None);
    assert!(
        !r.fx
            .fake
            .calls()
            .iter()
            .any(|c| c.method == Method::Post && c.path.ends_with("/pulls/7/merge"))
    );
}

#[tokio::test]
async fn post_push_head_move_survives_restart_and_reports_reopening_once() {
    use crate::land::check::dispatch_fixture::BEFORE_PRIMARY_CONFIRMATION;
    for (shown, before_save) in [(false, false), (false, true), (true, false), (true, true)] {
        let r = Rig::new().await;
        r.receipt(&r.head).await;
        r.ask().await;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut pass = Box::pin(BEFORE_PRIMARY_CONFIRMATION.scope(barrier.clone(), r.round()));
        tokio::select! {
            _ = &mut pass => panic!("primary push did not finish"),
            _ = barrier.wait() => {}
        }
        assert_ne!(r.fx.repos.main(), r.fx.repos.base);
        if shown {
            let repos = r.fx.repos.clone();
            r.fx.fake.on(
                Method::Post,
                "pulls/7/merge",
                1,
                Hook::Before(Box::new(move || {
                    repos.push_to_pull(7);
                })),
            );
        } else {
            r.fx.repos.push_to_pull(7);
            // The notice is still owed if the journal's diagnostic write fails.
            r.b.state_put("test.fault.intent", "1").await.unwrap();
        }
        let checkpoint = if before_save {
            let (stream, seq) = r.b.notes_tail().await.unwrap();
            format!("{}{stream}.{seq}", hgl_ai_proto::LANDER_ASK_PREFIX)
        } else {
            r.s.controller.subject()
        };
        let notice = r.lander.pause_write_fixture(&checkpoint, 0);
        tokio::select! {
            _ = &mut pass => panic!("no durable head move notice: {:?}", r.records().await),
            _ = async { barrier.wait().await; notice.wait().await; } => {}
        }
        drop(pass);
        let main = r.fx.repos.main();
        let new = r.fx.repos.head(7);
        assert_eq!(
            r.fx.repos.parents(&r.fx.repos.forge, &main),
            [r.fx.repos.base.clone(), r.head.clone()]
        );
        assert_eq!(r.fx.repos.mirror_main(), main);
        assert_eq!(r.fx.fake.merged(7).is_some(), shown);
        // A failed journal write keeps the staged ref even though both
        // hosts advanced. The ask checkpoint can still deliver the notice.
        assert_eq!(r.fx.repos.staged(7).is_some(), !shown);
        assert_eq!(r.records().await[0]["owed"], !before_save);
        if shown {
            r.withdraw().await;
        } else if before_save {
            r.b.state_del("test.fault.intent").await.unwrap();
        }
        r.round().await;
        r.round().await;
        let notices = r.notices().await;
        assert_eq!(notices.len(), 1, "{notices:?}");
        let text = &notices[0];
        for part in [
            crate::short(&main),
            crate::short(&new),
            "both hosts",
            "needs its own review",
            if shown { "reopen" } else { "left open" },
        ] {
            assert!(text.contains(part), "{text}");
        }
        let record = &r.records().await[0];
        assert_eq!(record["state"], "head_moved");
        assert_eq!(record["owed"], false);
        assert_eq!(record["active"], false);
        if !shown && !before_save {
            // Only the ask checkpoint survived. Repair the push proof
            // after the outage without publishing the notice again.
            assert_eq!(record["repair_move"], true);
            r.b.state_del("test.fault.intent").await.unwrap();
            r.round().await;
            assert_eq!(r.notices().await.len(), 1);
        }
        let p = crate::progress::read(&r.b, "alpha", 7)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(p.head, r.head);
        assert_eq!(p.verified_closure().unwrap().merge, main);
        assert_eq!(r.fx.repos.landings(), 1);
        assert_eq!(r.fx.repos.main(), main);
    }
}

#[tokio::test]
async fn a_saved_refusal_is_delivered_even_after_withdrawal() {
    let r = Rig::new().await;
    r.ask().await;
    let pause = r.lander.pause_write_fixture(&r.s.controller.subject(), 0);
    let mut pass = Box::pin(r.round());
    tokio::select! {
        _ = &mut pass => panic!("no refusal publish"),
        _ = pause.wait() => {}
    }
    drop(pass);
    assert_eq!(r.records().await[0]["owed"], true);
    assert!(r.notices().await.is_empty());
    r.withdraw().await;
    assert!(recovery_pending(&r.lander, &r.s, r.fx.repo).await.unwrap());
    r.round().await;
    r.round().await;
    assert_eq!(r.records().await[0]["owed"], false);
    assert_eq!(r.notices().await.len(), 1);
    assert!(!recovery_pending(&r.lander, &r.s, r.fx.repo).await.unwrap());
}

#[tokio::test]
async fn retained_refusal_in_a_replacement_stream_closes_the_publish_gap() {
    let old = Rig::new().await;
    old.withdraw().await;
    old.ask().await;
    let (stream, seq) = old.b.notes_tail().await.unwrap();
    let key = format!("{}{stream}.{seq}", hgl_ai_proto::LANDER_ASK_PREFIX);
    let pause = old
        .lander
        .pause_write_fixture(&old.s.controller.subject(), 0);
    let mut pass = Box::pin(old.round());
    tokio::select! {
        _ = &mut pass => panic!("no refusal publish"),
        _ = pause.wait() => {}
    }
    drop(pass);
    // Restore the owed record against a new Notes stream starting at 1.
    let r = Rig::new().await;
    let saved = old.b.state_get(&key).await.unwrap().unwrap();
    r.b.state_put(&key, &saved.value).await.unwrap();
    let pause = r.lander.pause_write_fixture(&key, 0);
    let mut pass = Box::pin(r.round());
    tokio::select! {
        _ = &mut pass => panic!("no notice checkpoint"),
        _ = pause.wait() => {}
    }
    drop(pass);
    assert!(r.b.notes_tail().await.unwrap().1 < seq);
    assert_eq!(r.notices().await.len(), 1);
    assert_eq!(r.records().await[0]["owed"], true);
    // Detect an attempted send even inside JetStream's deduplication window.
    let retry = r.lander.pause_write_fixture(&r.s.controller.subject(), 0);
    tokio::select! {
        _ = r.round() => {}
        _ = retry.wait() => panic!("republished the retained refusal"),
    }
    assert_eq!(r.records().await[0]["owed"], false);
    r.round().await;
    assert!(r.records().await.is_empty());
}

#[tokio::test]
async fn refusal_clock_tracks_episodes_across_waits_restarts_and_reissue() {
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    let (stream, seq) = r.b.notes_tail().await.unwrap();
    r.b.state_put("hold", "2100-01-01T00:00:00Z").await.unwrap();
    r.at(0).await;
    assert_eq!(r.records().await[0]["state"], "waiting");
    r.b.state_del("hold").await.unwrap();
    // Each check constructs a fresh service. A different refusal reason
    // changes the notice, but the same episode still dates from minute 40.
    for (second, label) in [
        (2400, "hold"),
        (2700, "hold"),
        (4200, "freeze"),
        (4201, "freeze"),
    ] {
        r.fx.fake.set(|repo| repo.set_labels(7, &[label]));
        r.at(second).await;
        let record = &r.records().await[0];
        assert_eq!(record["state"], "refused");
        assert!(record["reason"].as_str().unwrap().contains(label));
        assert_eq!(record["first_check"], "1970-01-01T00:00:00Z");
        assert_eq!(
            record["last_check"],
            json!(DateTime::<Utc>::UNIX_EPOCH + chrono::Duration::seconds(second))
        );
        assert_eq!(record["refused_since"], "1970-01-01T00:40:00Z");
    }
    assert_eq!(r.notices().await.len(), 2);
    r.b.state_put("hold", "2100-01-01T00:00:00Z").await.unwrap();
    r.at(4260).await;
    let waiting = &r.records().await[0];
    assert_eq!(waiting["state"], "waiting");
    assert!(waiting["refused_since"].is_null());
    r.b.state_del("hold").await.unwrap();
    r.at(4320).await;
    assert_eq!(
        r.records().await[0]["refused_since"],
        "1970-01-01T01:12:00Z"
    );

    r.withdraw().await;
    let replacement = r
        .seat
        .send_with_id(&r.ask_note(7), "reissue")
        .await
        .unwrap();
    assert!(replacement.seq > seq);
    r.at(4380).await;
    let records = r.records().await;
    let new = records
        .iter()
        .find(|v| v["seq"] == replacement.seq)
        .unwrap();
    assert_eq!(new["stream"], stream);
    assert_eq!(new["state"], "refused");
    assert_eq!(new["refused_since"], "1970-01-01T01:13:00Z");
    assert_eq!(new["first_check"], new["refused_since"]);
}

#[tokio::test]
async fn legacy_refusal_clock_starts_once_at_the_first_confirmed_recheck() {
    let r = Rig::new().await;
    r.ask().await;
    let (stream, seq) = r.b.notes_tail().await.unwrap();
    let key = format!("{}{stream}.{seq}", hgl_ai_proto::LANDER_ASK_PREFIX);
    r.at(0).await;
    let mut old = r.records().await.remove(0);
    assert_eq!(old["state"], "refused");
    old.as_object_mut().unwrap().remove("refused_since");
    r.b.state_put(&key, &old.to_string()).await.unwrap();
    for second in [3600, 5401] {
        r.at(second).await;
        let saved = &r.records().await[0];
        assert_eq!(saved["first_check"], "1970-01-01T00:00:00Z");
        assert_eq!(saved["refused_since"], "1970-01-01T01:00:00Z");
    }
    assert_eq!(r.notices().await.len(), 1);
}

#[tokio::test]
async fn a_new_reason_in_the_same_item_gets_its_own_notice() {
    let r = Rig::new().await;
    r.receipt(&r.head).await;
    r.ask().await;
    for label in ["hold", "freeze", "hold"] {
        r.fx.fake.set(|repo| repo.set_labels(7, &[label]));
        r.round().await;
    }
    let notes = r.notices().await;
    assert_eq!(notes.len(), 2);
    assert!(notes[0].contains("label hold"));
    assert!(notes[1].contains("label freeze"));
}

#[tokio::test]
async fn handover_requires_withdrawal_even_without_a_journal_or_lease() {
    let r = Rig::with_accounts(true).await;
    let blocked = || recovery_pending(&r.lander, &r.s, r.fx.repo);
    r.ask().await;
    assert!(r.records().await.is_empty());
    assert!(blocked().await.unwrap());
    r.round().await;
    assert_eq!(r.records().await[0]["state"], "refused");
    assert!(blocked().await.unwrap());
    r.withdraw().await;
    assert!(!blocked().await.unwrap());

    let mut malformed = r.records().await.remove(0);
    malformed["active"] = json!(true);
    for (field, value) in [
        ("repo", json!("ALPHA")),
        ("repo", json!("alpha/bad")),
        ("seq", json!(0)),
        ("stream", json!("invalid")),
        ("stream", json!("01")),
        ("stream", json!("0")),
    ] {
        let mut bad = malformed.clone();
        bad[field] = value;
        let stream = bad["stream"].as_str().unwrap();
        let key = format!("{}{stream}.{}", hgl_ai_proto::LANDER_ASK_PREFIX, bad["seq"]);
        r.b.state_put(&key, &bad.to_string()).await.unwrap();
        assert!(blocked().await.is_err(), "{field}");
        r.b.state_del(&key).await.unwrap();
    }
    assert!(!blocked().await.unwrap());
}

#[tokio::test]
async fn bad_and_pre_reload_records_cannot_suppress_a_live_ask() {
    let r = Rig::with_accounts(true).await;
    r.receipt(&r.head).await;
    r.ask().await;
    let (stream, seq) = r.b.notes_tail().await.unwrap();
    let prefix = hgl_ai_proto::LANDER_ASK_PREFIX;
    let key = format!("{prefix}{stream}.{seq}");
    let fake = json!({"stream": stream, "seq":seq, "repo":"alpha", "pr":7, "head":r.head, "state":"closed",
        "reason":"moved","first_check":"2026-12-01T00:00:00Z","last_check":"2026-12-01T00:00:00Z",
        "active":false,"notified":[]}).to_string();
    assert!(r.seat.state_put(&key, &fake).await.is_err());
    r.b.state_put(&format!("lander.ask.{stream}.{seq}"), &fake)
        .await
        .unwrap();
    r.b.state_put(&format!("{prefix}1.1"), "{").await.unwrap();
    assert!(recovery_pending(&r.lander, &r.s, r.fx.repo).await.is_err());
    r.round().await;
    assert_eq!(r.heartbeat().await["errors"], json!(["lander records"]));
    assert_eq!(r.fx.repos.landings(), 1);
    assert!(
        r.b.state_get(&key)
            .await
            .unwrap()
            .unwrap()
            .value
            .contains("\"landed\"")
    );
}

#[tokio::test]
async fn expired_ask_history_is_retired_after_outstanding_work() {
    let r = Rig::new().await;
    r.ask().await;
    r.round().await;
    let mut old = r.records().await.remove(0);
    old["stream"] = json!("1");
    let key = format!("{}1.{}", hgl_ai_proto::LANDER_ASK_PREFIX, old["seq"]);
    r.b.state_put(&key, &old.to_string()).await.unwrap();
    r.withdraw().await;
    r.round().await;
    assert!(r.b.state_get(&key).await.unwrap().is_none());
    assert_eq!(r.records().await.len(), 1);
}

#[tokio::test]
async fn slow_repository_does_not_block_the_heartbeat_or_another_repository() {
    use tokio::sync::oneshot;
    let mut r = Rig::new().await;
    r.s.repos.push("beta".into());
    let mut beta = r.s.resolved_repo("alpha");
    beta.repo = "beta".into();
    r.s.resolved_repos.insert("beta".into(), beta);
    r.s.repo_credentials
        .insert("beta".into(), r.s.repo_credentials["alpha"].clone());
    r.s.gates.insert("beta".into(), r.s.gates["alpha"].clone());
    r.s.landing_mirrors
        .insert("beta".into(), r.s.landing_mirrors["alpha"].clone());
    r.ask().await;
    let (arrived, held) = oneshot::channel();
    let (resume, wait) = oneshot::channel();
    r.fx.fake
        .on(Method::Get, "pulls/7", 1, Hook::Hold(arrived, wait));
    r.fx.fake.on(
        Method::Get,
        &format!("repos/{}/beta/pulls/7", r.s.owner),
        1,
        Hook::Fail(Reply::new(404, "{}")),
    );
    let mut service = Service::new(
        &r.s,
        &r.lander,
        ["alpha", "beta"]
            .map(|repo| (repo.into(), crate::exec::GhCli::no_github()))
            .into(),
    )
    .unwrap();
    let serve = forge::test_transport::CURRENT.scope(r.fx.fake.clone(), Box::pin(service.run()));
    tokio::select! {
        result = serve => panic!("daemon exited: {result:?}"),
        _ = async {
            held.await.unwrap();
            let mut beat = r.b.state_watch(&[hgl_ai_proto::LANDER_HEARTBEAT]).await.unwrap();
            let mut saved = r.b.state_watch(&[&format!("{}>", hgl_ai_proto::LANDER_ASK_PREFIX)]).await.unwrap();
            let mut ask = Note::new(r.s.controller.clone(), Seat::new("operator").unwrap(), NoteKind::Note,
                format!("Land: beta#7 head {}", r.head));
            ask.repo = Some("beta".into());
            ask.issue = 7;
            ask.head = Some(r.head.clone());
            r.b.send(&ask).await.unwrap();
            beat.next().await.unwrap().unwrap();
            saved.next().await.unwrap().unwrap();
            assert_eq!(r.records().await[0]["repo"], "beta");
            assert_eq!(r.records().await[0]["state"], "closed");
            resume.send(()).unwrap();
        } => {}
    }
}

#[tokio::test]
async fn error_record_cas_conflict_does_not_skip_a_younger_ask() {
    let r = Rig::new().await;
    r.ask().await;
    let (stream, seq) = r.b.notes_tail().await.unwrap();
    let key = format!("{}{stream}.{seq}", hgl_ai_proto::LANDER_ASK_PREFIX);
    let pause = r.lander.pause_write_fixture(&key, 0);
    r.fx.fake
        .on(Method::Get, "pulls/7", 1, Hook::Fail(Reply::new(500, "{}")));
    r.ask_for(8).await;
    let mut pass = Box::pin(r.round());
    tokio::select! {
        _ = &mut pass => panic!("no error record CAS"),
        _ = pause.wait() => {}
    }
    r.b.state_put(&key, "{}").await.unwrap();
    pause.wait().await;
    pass.await;
    assert!(
        r.fx.fake
            .calls()
            .iter()
            .any(|c| c.path.ends_with("/pulls/8"))
    );
    assert_eq!(r.b.state_get(&key).await.unwrap().unwrap().value, "{}");
    assert_eq!(r.heartbeat().await["errors"], json!(["forge", "hub"]));
}
