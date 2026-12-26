//! #1222. Real CLI, protected scratch Forgejo, a bare staging mirror and JetStream.
//! Supply the helper's stdin directly. The installed sudo crossing is a deploy check.

use super::*;
use hgl_ai_install::forge::provision::{landing_fields, protection_body, scope_list};
use hgl_ai_proto::{Kind, Note, Seat, build::verdict_key};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

const REPO: &str = "hgl-ai";
const API: &str = "/repos/acme/hgl-ai";
const RECIPE: &str = include_str!("../../../../recipes/hgl-ai.toml");

// FORGE-5. Even when no path filter matches, both gate builds still judge the change.
#[test]
fn builder_coverage() {
    use hgl_ai_build::{Recipe, StepTrigger};
    use hgl_ai_proto::build::Platform;
    let recipe = Recipe::parse(RECIPE).unwrap();
    for platform in [Platform::Linux, Platform::Macos] {
        let plan = recipe.plan(platform, None).unwrap();
        for name in [
            "deployment-literals",
            "structure",
            "test-time",
            "timer-loops",
            "fmt",
            "clippy",
            "test-workspace",
            "test",
            "web",
        ] {
            let step = plan
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("{platform} lacks {name}"));
            // The integration programs run at night and before a release only (hgl-ai#5981).
            let triggers = if name == "test-workspace" {
                &[StepTrigger::Nightly, StepTrigger::Release][..]
            } else {
                &[StepTrigger::PullRequest]
            };
            let on = step.on.as_ref();
            assert!(
                triggers.iter().all(|t| on.is_none_or(|on| on.contains(t))),
                "{name} on {platform:?}"
            );
            if matches!(name, "deployment-literals" | "structure") {
                assert!(step.paths.is_none(), "{name} must cover every path");
            }
            if platform == Platform::Linux && name == "test" {
                assert!(
                    step.run_for(platform)
                        .unwrap()
                        .contains("export HGL_AI_OOM_TESTS=1")
                );
            }
        }
    }
}

struct Drill {
    fleet: Fleet,
    client: Client,
    bus: Bus,
    bridge: Bus,
    mirror: PathBuf,
    helper_config: PathBuf,
    lander_token: PathBuf,
    base: String,
    pr: u64,
    head: String,
}

struct Landing {
    pr: u64,
    head: String,
    merge: String,
}

fn git(dir: &Path, args: &[&str]) -> String {
    ok(&Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap())
    .trim()
    .into()
}

fn account(root: &Path, name: &str, role: hgl_ai_config::ForgeRole) -> PathBuf {
    let work = root.join("forge");
    let bin = forgejo_bin().unwrap();
    let cli = |args: &[&str]| forgejo(&bin, &work.join("app.ini"), &work, args);
    cli(&[
        "admin",
        "user",
        "create",
        "--username",
        name,
        "--email",
        &format!("{name}@users.invalid"),
        "--random-password",
        "--must-change-password=false",
    ]);
    let token = cli(&[
        "admin",
        "user",
        "generate-access-token",
        "--username",
        name,
        "--token-name",
        "scratch",
        "--scopes",
        &scope_list(role),
        "--raw",
    ]);
    let home = root.join(format!("{name}-home"));
    std::fs::create_dir(&home).unwrap();
    let file = home.join(format!("{name}.token"));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&file)
        .unwrap()
        .write_all(token.as_bytes())
        .unwrap();
    file
}

impl Drill {
    async fn start(fleet: Fleet) -> Self {
        fleet.github_down(true);
        let bus = fleet.bus().await;
        let bridge = Bus::connect_with(
            &fleet.hub_url,
            hgl_ai_bus::parse_credential(&fleet.review_token).unwrap(),
        )
        .await
        .unwrap();
        let root = fleet.dir.path();
        let file = account(root, "lander", hgl_ai_config::ForgeRole::Lander);
        let service = account(root, "service-bot", hgl_ai_config::ForgeRole::Service);
        let mirror = root.join("hgl-ai.git");
        fleet.edit(|cfg| {
            let forge = cfg.forge.as_mut().unwrap();
            forge.default_profile = Some("local".into());
            forge.repos.clear();
            cfg.github.repos = vec![REPO.into()];
            cfg.github.pins.clear();
            cfg.github.token_file = None;
            cfg.github
                .profile_tokens
                .insert("local".into(), service.display().to_string());
            cfg.github.note_authors = vec!["service-bot".into()];
            let example: toml::Value =
                toml::from_str(include_str!("../../../../examples/forge-landing.toml")).unwrap();
            cfg.github.gate.insert(
                REPO.into(),
                example["github"]["gate"][REPO].clone().try_into().unwrap(),
            );
            cfg.hub.token_file = root.join("routing.cred").display().to_string();
            cfg.fleet.review_registry = Some(root.join("server/review-authority/hub-users.toml"));
            cfg.fleet.review_coordinator_user = Some("routing".into());
            cfg.fleet.bridge_hosts.insert(
                "review".into(),
                [Seat::new("r1").unwrap(), Seat::new("controller").unwrap()].into(),
            );
        });
        let mut cfg = hgl_ai_config::Config::load(&fleet.config).unwrap();
        assert!(cfg.server.is_none());
        cfg.hub.token_file = root.join("landing.cred").display().to_string();
        cfg.paths.data_dir = root.join("landing-data").display().to_string();
        cfg.forge_install = Some(
            toml::from_str(&format!(
                r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
profile = "local"
binary = "{}"
[credential]
user = "lander"
role = "lander"
file = "{}"
[backup]
mirror_url = "{}"
off_host_dir = "{}"
"#,
                forgejo_bin().unwrap().display(),
                file.display(),
                root.join("{repo}.git").display(),
                root.display()
            ))
            .unwrap(),
        );
        let helper_config = root.join("landing.toml");
        cfg.save(&helper_config).unwrap();
        let client = Client::for_install(&cfg.resolve_forge_install().unwrap().unwrap()).unwrap();
        let admin = &fleet.forge_token;
        let post = |path: &str, body: Value| Req::with("POST", path, admin, &body.to_string());
        send(
            &client,
            post(
                "/user/repos",
                json!({"name":REPO,"auto_init":true,"default_branch":"main","private":true}),
            ),
        )
        .await;
        send(
            &client,
            Req::with("PATCH", API, admin, r#"{"allow_manual_merge":true}"#),
        )
        .await;
        for user in ["lander", "service-bot"] {
            send(
                &client,
                Req::with(
                    "PUT",
                    format!("{API}/collaborators/{user}"),
                    admin,
                    r#"{"permission":"write"}"#,
                ),
            )
            .await;
        }
        send(
            &client,
            post(
                &format!("{API}/branch_protections"),
                protection_body("main", "lander"),
            ),
        )
        .await;
        git(
            root,
            &[
                "clone",
                "--bare",
                "forge/repos/acme/hgl-ai.git",
                "hgl-ai.git",
            ],
        );
        let base = git(&mirror, &["rev-parse", "main"]);
        let guide = json!({
            "branch":"main", "new_branch":"codex/docs", "message":"add guide",
            "files":[{"operation":"create","path":"docs/guide.md","content":"R3VpZGUK"}]
        });
        send(&client, post(&format!("{API}/contents"), guide)).await;
        let pull = send(
            &client,
            post(
                &format!("{API}/pulls"),
                json!({"base":"main","head":"codex/docs","title":"Guide"}),
            ),
        )
        .await;
        let pr = pull["number"].as_u64().unwrap();
        let label = send(
            &client,
            post(
                &format!("{API}/labels"),
                json!({"name":"tier-1","color":"0000ff"}),
            ),
        )
        .await;
        send(
            &client,
            post(
                &format!("{API}/issues/{pr}/labels"),
                json!({"labels":[label["id"]]}),
            ),
        )
        .await;
        let class = send(
            &client,
            post(
                &format!("{API}/labels"),
                json!({"name":"complexity:standard","color":"0000ff"}),
            ),
        )
        .await;
        let task = send(
            &client,
            post(
                &format!("{API}/issues"),
                json!({"title":"Update guide","labels":[class["id"]]}),
            ),
        )
        .await["number"]
            .as_u64()
            .unwrap();
        let head = pull["head"]["sha"].as_str().unwrap().to_owned();
        bus.state_put(
            &format!("authors.{REPO}.{pr}"),
            &format!("task {task}\nfamily gpt\n"),
        )
        .await
        .unwrap();
        Self {
            fleet,
            lander_token: file,
            helper_config,
            client,
            bus,
            bridge,
            mirror,
            base,
            pr,
            head,
        }
    }

    async fn get(&self, path: &str) -> Value {
        send(
            &self.client,
            Req::get(format!("{API}/{path}"), &self.fleet.forge_token),
        )
        .await
    }

    async fn main(&self) -> String {
        self.get("branches/main").await["commit"]["id"]
            .as_str()
            .unwrap()
            .into()
    }

    async fn merge(&self, token: &str) -> u16 {
        // Forgejo also returns 405 while checking the new PR. Only the
        // explicit permission refusal proves the merge allowlist worked.
        let started = Instant::now();
        loop {
            let request = Req::with(
                "POST",
                format!("{API}/pulls/{}/merge", self.pr),
                token,
                &json!({"Do":"merge","head_commit_id":self.head}).to_string(),
            );
            let reply = self.client.send(request).await.unwrap();
            if reply.status != 405 {
                return reply.status;
            }
            let body = reply.json().unwrap();
            if body["message"] != "Please try again later" {
                assert_eq!(body["message"], "User not allowed to merge PR");
                return reply.status;
            }
            assert_eq!(self.main().await, self.base);
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "waiting for Forgejo to check the PR"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    // Both accounts can push a branch. The same fast-forward must fail on main.
    async fn push_refused(&self, token: &str, control: &str) {
        let web = self.client.base().strip_suffix("/api/v1").unwrap();
        let url = format!("{web}/acme/{REPO}.git");
        let dir = tempfile::tempdir_in(self.fleet.dir.path()).unwrap();
        let remote = |args: &[&str]| {
            Command::new("git")
                .current_dir(dir.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", format!("http.{web}/.extraHeader"))
                .env(
                    "GIT_CONFIG_VALUE_0",
                    format!("Authorization: token {token}"),
                )
                .args(args)
                .output()
                .unwrap()
        };
        ok(&remote(&["init", "--bare"]));
        ok(&remote(&["fetch", &url, &self.head]));
        assert_eq!(git(dir.path(), &["rev-parse", "FETCH_HEAD^"]), self.base);
        let push = |branch: &str| {
            remote(&[
                "push",
                "--porcelain",
                &url,
                &format!("{}:refs/heads/{branch}", self.head),
            ])
        };
        ok(&push(control));
        let denied = push("main");
        refused(denied, "protected");
        assert_eq!(self.main().await, self.base);
    }

    async fn pull(&self) -> Value {
        self.get(&format!("pulls/{}", self.pr)).await
    }

    async fn landing(&self) -> Landing {
        Landing {
            pr: self.pr,
            head: self.head.clone(),
            merge: self.main().await,
        }
    }

    // One broadcast per PR and a separate author note for each helper request.
    async fn acknowledged_once(&self, helper: &Landing, operator: Option<&Landing>) {
        let merged = &operator.unwrap_or(helper).merge;
        let snapshot = self.bus.state_get("main").await.unwrap().unwrap().value;
        assert!(
            snapshot
                .lines()
                .any(|l| l == format!("{REPO} main {merged}"))
        );
        let log = self
            .bus
            .state_get("landed.log")
            .await
            .unwrap()
            .unwrap()
            .value;
        let records = std::iter::once(helper).chain(operator).collect::<Vec<_>>();
        assert_eq!(log.lines().count(), records.len());
        for r in &records {
            let pull = self.get(&format!("pulls/{}", r.pr)).await;
            assert_eq!(pull["merged"], true);
            assert_eq!(pull["merge_commit_sha"], r.merge);
            assert!(
                log.lines()
                    .any(|l| l.split_whitespace().skip(1).take(3).eq([
                        REPO,
                        &format!("#{}", r.pr),
                        &r.merge
                    ]))
            );
            let comments = self.get(&format!("issues/{}/comments", r.pr)).await;
            assert_eq!(comments.as_array().unwrap().len(), 1);
            assert_eq!(comments[0]["user"]["login"], "service-bot");
            assert!(comments[0]["body"].as_str().unwrap().contains("Landed"));
        }
        let author = Seat::new("w1").unwrap();
        let notes = self
            .bus
            .read_notes(&[Seat::broadcast(), author.clone()], 1, 100, Duration::ZERO)
            .await
            .unwrap();
        let landed: Vec<_> = notes
            .iter()
            .filter(|n| n.note.kind == Kind::Landed)
            .collect();
        assert_eq!(landed.len(), records.len() + 1);
        let check = |r: &Landing, recipient: Seat| {
            let mut found = landed
                .iter()
                .map(|n| &n.note)
                .filter(|n| n.recipient == recipient && n.pr == Some(r.pr));
            let note = found.next().expect("missing landed note");
            assert_eq!(note.repo.as_deref(), Some(REPO));
            assert_eq!(note.head.as_ref(), Some(&r.head));
            assert_eq!(note.base.as_ref(), Some(&r.merge));
            assert!(found.next().is_none(), "duplicate landed note");
        };
        check(helper, author);
        for record in records {
            check(record, Seat::broadcast());
        }
        assert!(self.fleet.launches().is_empty());
    }

    fn land(&self) -> Output {
        self.fleet.run(&[
            "gh",
            "land",
            REPO,
            &self.pr.to_string(),
            &self.head,
            "--timeout",
            "2m",
        ])
    }

    fn helper_command(&self) -> Command {
        self.fleet.command(
            &self.helper_config,
            &[
                "gh",
                "approve-and-merge",
                REPO,
                &self.pr.to_string(),
                &self.head,
                &self.base,
            ],
        )
    }

    fn request(&self) -> Value {
        let gate = json!({
            "repo":REPO, "pr":self.pr, "head":self.head, "triaged":false,
            "hygiene_read":false, "no_update":false, "dry_run":false,
            "seats":["w1"], "no_comment":false
        });
        json!({
            "operation":{"Land":{
                "gate":gate, "timeout":Duration::from_secs(180),
                "interval":Duration::from_secs(60), "no_pins":false
            }},
            "json":false
        })
    }

    fn helper(&self) -> Output {
        let mut child = self
            .helper_command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        serde_json::to_writer(child.stdin.take().unwrap(), &self.request()).unwrap();
        child.wait_with_output().unwrap()
    }

    async fn receipt(&self) {
        let mut request = Note::new(
            Seat::new("controller").unwrap(),
            Seat::new("r1").unwrap(),
            Kind::Review,
            "Review this pull request",
        );
        request.repo = Some(REPO.into());
        request.issue = self.pr;
        request.head = Some(self.head.clone());
        request.review = Some(hgl_ai_proto::ReviewStamp {
            stream: None,
            earlier_scope: None,
            review_base: None,
            round: 1,
            earlier: None,
            findings: Vec::new(),
            set: None,
        });
        let seq = self.bridge.send(&request).await.unwrap().seq;
        self.review("gpt", "gpt-6.2-sol", Some(seq)).await;
    }

    async fn review(&self, family: &str, model: &str, request: Option<u64>) {
        self.bus.host_put(&serde_json::from_value(json!({
            "host":"review","updated_at":hgl_ai_proto::utc_now_stamp(),"memcap_gb":64,"work_root_free_gb":100,
            "seats":[{"seat":"r1","role":"reviewer","family":family,"runtime":"codex","model":model}]
        })).unwrap()).await.unwrap();
        let body = json!({
            "repo":REPO, "pr":self.pr, "head":self.head, "main":self.base,
            "reviewer":"r1", "family":family, "model":model,
            "verdict":"clean", "evidence":"Reviewed the change", "limitations":"scratch"
        })
        .to_string();
        let mut note = Note::new(
            Seat::new("r1").unwrap(),
            Seat::new("controller").unwrap(),
            Kind::Receipt,
            body,
        );
        note.repo = Some(REPO.into());
        note.issue = self.pr;
        note.head = Some(self.head.clone());
        note.receipt_identity = Some((hgl_ai_proto::Role::Reviewer, family.into(), model.into()));
        let generation = self.bus.notes_tail().await.unwrap().0;
        note.receipt_checkout = request.map(|request| {
            Box::new(hgl_ai_proto::ReviewCheckout {
                owner_approval: None,
                stream: Some(generation),
                request,
                base: "origin/main".into(),
                main: self.base.clone(),
            })
        });
        self.bridge.send(&note).await.unwrap();
    }

    async fn verdict(&self, rev: u64, platform: &str, word: &str) {
        let key = verdict_key(REPO, self.pr, platform, &self.head, &self.base, rev);
        self.bus
            .verdict_put(&key, &format!("{} {} {word}", self.head, self.base))
            .await
            .unwrap();
    }

    async fn passing_builds(&self) {
        let rev = self
            .bus
            .build_put("recipe.hgl-ai", RECIPE.as_bytes())
            .await
            .unwrap();
        for platform in ["linux", "macos"] {
            self.verdict(rev, platform, "pass").await;
        }
    }
}

#[track_caller]
fn refused(o: Output, why: &str) {
    assert!(
        !o.status.success() && text(&o).contains(why),
        "expected {why}, got {}",
        text(&o)
    );
}

#[tokio::test]
async fn owner_approval_publication_is_readable_from_the_service_profile() {
    use hgl_ai_gh::forge::{Forge, LandingTarget, ReviewState};

    let Some(fleet) = Fleet::start().await else {
        return;
    };
    let d = Drill::start(fleet).await;
    let cfg = hgl_ai_config::Config::load(&d.fleet.config).unwrap();
    let service = std::fs::read_to_string(&cfg.github.profile_tokens["local"]).unwrap();
    let admin = &d.fleet.forge_token;
    let post = |path: &str, token: &str, body: Value| {
        Req::with("POST", format!("{API}/{path}"), token, &body.to_string())
    };
    send(
        &d.client,
        post(
            "contents",
            admin,
            json!({
                "branch":"main","new_branch":"codex/history","message":"add history",
                "files":[{"operation":"create","path":"docs/history.md","content":"TmV4dAo="}]
            }),
        ),
    )
    .await;
    // The owner may approve a PR opened by another account.
    let pull = send(
        &d.client,
        post(
            "pulls",
            &service,
            json!({
                "base":"main","head":"codex/history","title":"History"
            }),
        ),
    )
    .await;
    let pr = pull["number"].as_u64().unwrap();
    let head = pull["head"]["sha"].as_str().unwrap();
    let approval = send(
        &d.client,
        post(
            &format!("pulls/{pr}/reviews"),
            admin,
            json!({
                "event":"APPROVED","commit_id":head
            }),
        ),
    )
    .await;
    let settings = hgl_ai_gh::Settings::from_config(&cfg).unwrap();
    let gh = hgl_ai_gh::exec::GhCli::no_github();
    let forge = hgl_ai_gh::forge::for_repo(&gh, &settings, REPO).unwrap();
    let target = LandingTarget::new(&settings, REPO, pr, head).unwrap();
    let reviews = forge.owner_reviews(&target, true).await.unwrap();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].state, ReviewState::Approved);
    assert_eq!(reviews[0].id, approval["id"]);
    assert!(reviews[0].updated_at.is_some());
    let timeline = d.get(&format!("issues/{pr}/timeline")).await;
    let event = timeline
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "review" && e["review_id"] == approval["id"])
        .unwrap();
    assert_eq!(
        reviews[0].published_at.as_deref().unwrap(),
        event["created_at"]
    );

    let endpoint = format!("pulls/{pr}/reviews");
    let next = send(
        &d.client,
        post(
            &endpoint,
            admin,
            json!({"event":"APPROVED","commit_id":head}),
        ),
    )
    .await;
    let id = next["id"].as_u64().unwrap();
    let reviews = forge.owner_reviews(&target, true).await.unwrap();
    assert_eq!(reviews[0].id, id);
    assert_eq!(reviews[1].id, approval["id"]);
    assert_eq!(reviews[1].state, ReviewState::Dismissed);
    let timeline = d.get(&format!("issues/{pr}/timeline")).await;
    assert!(
        !timeline
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "dismiss_review")
    );
    assert_eq!(reviews[1].dismissal.unwrap().first_at, None);

    send(
        &d.client,
        post(
            &format!("{endpoint}/{id}/dismissals"),
            admin,
            json!({"message":"reconsider","priors":true}),
        ),
    )
    .await;
    let dismissed = forge.owner_reviews(&target, true).await.unwrap();
    assert_eq!(dismissed[0].state, ReviewState::Dismissed);
    let transition = dismissed[0].dismissal.unwrap();
    assert_eq!(transition.decision, ReviewState::Approved);
    let at = transition.first_at.unwrap();

    send(
        &d.client,
        post(&format!("{endpoint}/{id}/undismissals"), admin, json!({})),
    )
    .await;
    let restored = forge.owner_reviews(&target, true).await.unwrap();
    assert_eq!(restored[0].state, ReviewState::Approved);
    assert_eq!(restored[0].dismissal, Some(transition));
    assert_eq!(restored[0].decision_at(at), ReviewState::Dismissed);

    // Target the already superseded review. Forgejo's priors option also
    // dismisses newer active reviews, without naming them on the timeline.
    let latest = send(
        &d.client,
        post(
            &endpoint,
            admin,
            json!({"event":"APPROVED","commit_id":head}),
        ),
    )
    .await;
    let latest_id = latest["id"].as_u64().unwrap();
    let older = approval["id"].as_u64().unwrap();
    send(
        &d.client,
        post(
            &format!("{endpoint}/{older}/dismissals"),
            admin,
            json!({"message":"dismiss together","priors":true}),
        ),
    )
    .await;
    let bulk = forge.owner_reviews(&target, true).await.unwrap();
    assert_eq!(bulk[0].id, latest_id);
    assert_eq!(bulk[0].state, ReviewState::Dismissed);
    send(
        &d.client,
        post(
            &format!("{endpoint}/{latest_id}/undismissals"),
            admin,
            json!({}),
        ),
    )
    .await;
    let restored = forge.owner_reviews(&target, true).await.unwrap();
    assert_eq!(restored[0].state, ReviewState::Approved);
    let timeline = d.get(&format!("issues/{pr}/timeline")).await;
    let targets: Vec<_> = timeline
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "dismiss_review")
        .map(|e| e["review_id"].as_u64().unwrap())
        .collect();
    assert_eq!(targets, [id, older]);
    let cutoff = bulk[0].dismissal.unwrap().first_at.unwrap();
    assert_eq!(restored[0].decision_at(cutoff), ReviewState::Dismissed);

    // A deleted intervening rejection looks like an ordinary repeat.
    // Verify the provider actually loses both the row and the event.
    let reject = send(
        &d.client,
        post(
            &endpoint,
            admin,
            json!({"event":"REQUEST_CHANGES","commit_id":head,"body":"please revise"}),
        ),
    )
    .await;
    let rejected = reject["id"].as_u64().unwrap();
    let during = forge.owner_reviews(&target, true).await.unwrap();
    assert_eq!(during[0].state, ReviewState::ChangesRequested);
    assert!(during[0].published_at.is_some());
    assert_eq!(during[1].state, ReviewState::Dismissed);
    send(
        &d.client,
        Req::with("DELETE", format!("{API}/{endpoint}/{rejected}"), admin, ""),
    )
    .await;
    send(
        &d.client,
        post(
            &endpoint,
            admin,
            json!({"event":"APPROVED","commit_id":head}),
        ),
    )
    .await;
    let after = forge.owner_reviews(&target, true).await.unwrap();
    assert_eq!(after[0].state, ReviewState::Approved);
    assert_eq!(after[1].id, latest_id);
    assert_eq!(after[1].state, ReviewState::Dismissed);
    assert!(after.iter().all(|r| r.id != rejected));
    let events = d.get(&format!("issues/{pr}/timeline")).await;
    assert!(
        events
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["review_id"] != rejected)
    );
}

#[tokio::test]
async fn protected_standard_gpt_landing_needs_a_first_review_even_with_passing_builds() {
    let Some(fleet) = Fleet::start().await else {
        return;
    };
    let d = Drill::start(fleet).await;
    d.passing_builds().await;
    refused(d.land(), "need a verified independent review at this head");
    d.review("claude", "claude-opus-5-5", None).await;
    refused(
        d.helper(),
        "need a verified independent review at this head",
    );
    assert_eq!(d.main().await, d.base);
    assert!(d.bus.state_get("landed.log").await.unwrap().is_none());
    d.receipt().await;
    ok(&d
        .fleet
        .run(&["gh", "land", REPO, &d.pr.to_string(), &d.head, "--dry-run"]));
    ok(&d.helper());
    let first = d.landing().await;
    ok(&d.helper());
    assert_eq!(git(&d.mirror, &["rev-parse", "main"]), first.merge);
    assert_eq!(
        git(&d.mirror, &["show", "-s", "--format=%P", "main"]),
        format!("{} {}", d.base, d.head)
    );
    d.acknowledged_once(&first, None).await;
}

// The fixture user runs the fixed-profile helper. A separate server UID
// publishes the view. A third UID sends the request through a pipe.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn separate_caller_cannot_read_the_lander_token() {
    use std::os::unix::fs::PermissionsExt;
    if std::env::var_os("HGL_AI_FIXTURE_REGISTRY_WRITER").is_some() {
        let users: hgl_ai_install::users::Registry =
            serde_json::from_reader(std::io::stdin()).unwrap();
        let env = hgl_ai_install::Env::with_profile(
            "server/server.toml".into(),
            hgl_ai_config::install::InstallProfile::legacy().clone(),
        )
        .unwrap();
        users
            .save(&hgl_ai_install::RealSystem::new(env), Path::new("server"))
            .unwrap();
        return;
    }
    let namespace = || {
        let mut cmd = Command::new("podman");
        cmd.env_clear().env("PATH", "/usr/bin:/bin").arg("unshare");
        cmd
    };
    let caller = || {
        let mut cmd = namespace();
        cmd.args(["unshare", "--setuid", "1"]);
        cmd
    };
    let unavailable = |why: &str| {
        assert!(
            std::env::var_os("HGL_AI_REQUIRE_TWO_UID").is_none(),
            "FAILED two-UID landing rehearsal: {why}"
        );
        eprintln!("SKIPPED two-UID landing rehearsal: {why}");
    };
    match caller().args(["id", "-u"]).output() {
        Ok(o) if o.status.success() => assert_eq!(ok(&o).trim(), "1"),
        result => {
            let why = result.map(|o| text(&o)).unwrap_or_else(|e| e.to_string());
            unavailable(why.trim());
            return;
        }
    }
    let Some(fleet) = Fleet::start().await else {
        unavailable("missing Forgejo or JetStream");
        return;
    };
    let d = Drill::start(fleet).await;
    d.passing_builds().await;
    d.receipt().await;
    let home = d.lander_token.parent().unwrap();
    // Allow traversal from the inherited working directory. A denied open
    // must be due to the private file, not an unsearchable parent.
    std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o711)).unwrap();
    std::fs::set_permissions(d.fleet.dir.path(), std::fs::Permissions::from_mode(0o711)).unwrap();
    let root = d.fleet.dir.path();
    let server = root.join("server");
    let users: hgl_ai_install::users::Registry =
        toml::from_str(&std::fs::read_to_string(server.join("hub-users.toml")).unwrap()).unwrap();
    let writer = root.join("writer");
    std::fs::copy(std::env::current_exe().unwrap(), &writer).unwrap();
    std::fs::set_permissions(&writer, std::fs::Permissions::from_mode(0o755)).unwrap();
    for dir in [&server, &server.join("review-authority")] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    ok(&namespace()
        .current_dir(root)
        .args(["chown", "2", "server", "server/review-authority"])
        .output()
        .unwrap());
    let publish = |registry: &hgl_ai_install::users::Registry| {
        let mut child = namespace()
            .current_dir(root)
            .args([
                "unshare",
                "--setuid",
                "2",
                "sh",
                "-ec",
                r#"test "$(id -u)" = 2
               export HGL_AI_FIXTURE_REGISTRY_WRITER=1 HOME=.
               exec ./writer --exact landing::separate_caller_cannot_read_the_lander_token"#,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        serde_json::to_writer(child.stdin.take().unwrap(), registry).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(ok(&out).contains("1 passed"));
        assert!(std::fs::File::open(server.join("hub-users.toml")).is_err());
    };
    publish(&Default::default());
    refused(
        d.helper(),
        "need a verified independent review at this head",
    );
    assert_eq!(d.main().await, d.base);
    publish(&users);
    ok(&d
        .fleet
        .run(&["gh", "land", REPO, &d.pr.to_string(), &d.head, "--dry-run"]));
    let mut initiator = caller()
        .current_dir(home)
        .args([
            "sh",
            "-ec",
            r#"
            test "$(id -u)" = 1
            test "$(stat -c %u:%a lander.token)" = 0:600
            test -s lander.token && test ! -r lander.token || exit 1
            if ( : < lander.token ) 2>/dev/null; then exit 1; fi
            test "$(stat -c %u:%a ../server/review-authority/hub-users.toml)" = 2:644
            test ! -r ../server/hub-users.toml
            test ! -r ../landing.cred
            grep -q '^name = "review"$' ../server/review-authority/hub-users.toml
            test ! -w ../server/review-authority/hub-users.toml
            printf '%s' "$1"
        "#,
            "caller",
            &d.request().to_string(),
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let result = d
        .helper_command()
        .stdin(initiator.stdout.take().unwrap())
        .output()
        .unwrap();
    // Restore ownership for TempDir cleanup only after the helper has exited.
    ok(&namespace()
        .current_dir(root)
        .args(["chown", "-R", "0", "server"])
        .output()
        .unwrap());
    assert!(initiator.wait().unwrap().success());
    ok(&result);
    d.acknowledged_once(&d.landing().await, None).await;
    eprintln!("PASSED two-UID landing rehearsal");
}

#[tokio::test]
async fn protected_landing_and_restart_without_github() {
    let Some(fleet) = Fleet::start().await else {
        return;
    };
    let d = Drill::start(fleet).await;
    d.receipt().await;
    let rev = d
        .bus
        .build_put("recipe.hgl-ai", RECIPE.as_bytes())
        .await
        .unwrap();
    d.verdict(rev, "macos", "pass").await;
    refused(d.helper(), "no-local-build-verdict");
    d.verdict(rev, "linux", "fail").await;
    refused(d.helper(), "local build failed");
    d.verdict(rev, "linux", "pass").await;
    assert_eq!(d.main().await, d.base);

    let away = d.mirror.with_extension("away");
    std::fs::rename(&d.mirror, &away).unwrap();
    refused(d.helper(), "second host");
    assert_eq!(d.main().await, d.base);
    std::fs::rename(&away, &d.mirror).unwrap();

    let staged = interrupt_after_forge_push(&d).await;
    ok(&d.helper());
    ok(&d.helper());
    ok(&d.land());
    assert_eq!(d.main().await, staged.merge);
    assert_eq!(git(&d.mirror, &["rev-parse", "main"]), staged.merge);
    d.acknowledged_once(&staged, None).await;
}

async fn interrupt_after_forge_push(d: &Drill) -> Landing {
    // Allow staging but stop the mirror's main update, after the forge push.
    let stop = d.mirror.join("refs/heads/main.lock");
    std::fs::write(&stop, "").unwrap();
    refused(d.helper(), "main moved");
    let staged = d.landing().await;
    assert_ne!(staged.merge, d.base);
    assert_eq!(git(&d.mirror, &["rev-parse", "main"]), d.base);
    assert_eq!(
        git(&d.mirror, &["rev-parse", &format!("refs/landing/{}", d.pr)]),
        staged.merge
    );
    let controller = Seat::new("controller").unwrap();
    let notes = d
        .bus
        .read_notes(
            &[
                controller.clone(),
                Seat::broadcast(),
                Seat::new("w1").unwrap(),
            ],
            1,
            100,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(
        notes
            .iter()
            .filter(|n| n.note.recipient == controller && n.note.body.contains("second host failed"))
            .count(),
        1
    );
    assert!(!notes.iter().any(|n| n.note.kind == Kind::Landed));
    assert_eq!(d.get(&format!("issues/{}/comments", d.pr)).await, json!([]));
    assert!(d.bus.state_get("landed.log").await.unwrap().is_none());
    std::fs::remove_file(stop).unwrap();
    staged
}

#[tokio::test]
async fn moved_head_after_receipt_is_refused() {
    let Some(fleet) = Fleet::start().await else {
        return;
    };
    let d = Drill::start(fleet).await;
    d.passing_builds().await;
    d.receipt().await;
    let change = json!({
        "branch":"codex/docs", "message":"another change",
        "files":[{"operation":"create","path":"docs/more.md","content":"R3VpZGUK"}]
    });
    send(
        &d.client,
        Req::with(
            "POST",
            format!("{API}/contents"),
            &d.fleet.forge_token,
            &change.to_string(),
        ),
    )
    .await;
    let started = Instant::now();
    loop {
        let pr = d.pull().await;
        if pr["head"]["sha"]
            .as_str()
            .is_some_and(|head| head != d.head)
        {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "waiting for the new head"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    refused(d.helper(), "target changed after dispatch");
    refused(d.land(), "head moved");
    assert_eq!(d.main().await, d.base);
    assert!(d.bus.state_get("landed.log").await.unwrap().is_none());
    assert!(d.fleet.launches().is_empty());
}

#[tokio::test]
async fn operator_rollback_preserves_the_lander_record() {
    let Some(fleet) = Fleet::start().await else {
        return;
    };
    let mut d = Drill::start(fleet).await;
    d.passing_builds().await;
    d.receipt().await;
    let first = interrupt_after_forge_push(&d).await;
    // Reconcile the staged merge while the lander still controls main.
    ok(&d.helper());
    assert_eq!(d.main().await, first.merge);
    assert_eq!(git(&d.mirror, &["rev-parse", "main"]), first.merge);
    d.acknowledged_once(&first, None).await;
    d.base = first.merge.clone();
    let admin = &d.fleet.forge_token;
    let post = |path: &str, body: Value| {
        Req::with("POST", format!("{API}/{path}"), admin, &body.to_string())
    };
    let followup = json!({
        "branch":"main","new_branch":"codex/followup","message":"follow up",
        "files":[{"operation":"create","path":"docs/next.md","content":"TmV4dAo="}]
    });
    send(&d.client, post("contents", followup)).await;
    let pull = send(
        &d.client,
        post(
            "pulls",
            json!({
                "base":"main","head":"codex/followup","title":"Follow up"
            }),
        ),
    )
    .await;
    d.pr = pull["number"].as_u64().unwrap();
    d.head = pull["head"]["sha"].as_str().unwrap().into();
    assert_ne!(d.pr, first.pr);
    d.push_refused(admin, "operator-control").await;
    assert_eq!(d.merge(admin).await, 405);
    assert_eq!(d.main().await, d.base);
    // Replace both allowlists together, then try the two identities again.
    send(
        &d.client,
        Req::with(
            "PATCH",
            format!("{API}/branch_protections/main"),
            admin,
            &landing_fields("acme").to_string(),
        ),
    )
    .await;
    let lander = std::fs::read_to_string(&d.lander_token).unwrap();
    d.push_refused(&lander, "lander-control").await;
    assert_eq!(d.merge(&lander).await, 405);
    assert_eq!(d.merge(admin).await, 200);
    let second = d.landing().await;
    assert_ne!(second.merge, d.base);
    ok(&d.land());
    ok(&d.land());
    d.acknowledged_once(&first, Some(&second)).await;
}
