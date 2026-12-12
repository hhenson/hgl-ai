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
            assert!(
                step.on
                    .as_ref()
                    .is_none_or(|on| on.contains(&StepTrigger::PullRequest))
            );
            if matches!(name, "deployment-literals" | "structure") {
                assert!(step.paths.is_none(), "{name} must cover every path");
            }
        }
    }
}

struct Drill {
    fleet: Fleet,
    client: Client,
    bus: Bus,
    mirror: PathBuf,
    helper_config: PathBuf,
    base: String,
    pr: u64,
    head: String,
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
    let file = root.join(format!("{name}.token"));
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
        });
        let mut cfg = hgl_ai_config::Config::load(&fleet.config).unwrap();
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
        let head = pull["head"]["sha"].as_str().unwrap().to_owned();
        let bus = Bus::connect_url(&fleet.hub_url, Some(fleet.hub_token.clone()))
            .await
            .unwrap();
        bus.state_put(
            &format!("authors.{REPO}.{pr}"),
            &format!("task {pr}\nfamily gpt\n"),
        )
        .await
        .unwrap();
        Self {
            fleet,
            helper_config,
            client,
            bus,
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
        let reply = self
            .client
            .send(Req::with(
                "POST",
                format!("{API}/pulls/{}/merge", self.pr),
                token,
                &json!({"Do":"merge","head_commit_id":self.head}).to_string(),
            ))
            .await
            .unwrap();
        if reply.status == 405 {
            assert_eq!(
                reply.json().unwrap()["message"],
                "User not allowed to merge PR"
            );
        }
        reply.status
    }

    async fn pull(&self) -> Value {
        self.get(&format!("pulls/{}", self.pr)).await
    }

    async fn acknowledged_once(&self, merged: &str) {
        let pull = self.pull().await;
        assert_eq!(pull["merged"], true);
        assert_eq!(pull["merge_commit_sha"], merged);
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
        assert_eq!(log.lines().count(), 1);
        assert!(log.contains(&format!(" {REPO} #{} {merged}", self.pr)));
        let comments = self.get(&format!("issues/{}/comments", self.pr)).await;
        assert_eq!(comments.as_array().unwrap().len(), 1);
        assert_eq!(comments[0]["user"]["login"], "service-bot");
        assert!(comments[0]["body"].as_str().unwrap().contains("Landed"));
        let notes = self
            .bus
            .read_notes(&[Seat::broadcast()], 1, 100, Duration::ZERO)
            .await
            .unwrap();
        let landed: Vec<_> = notes
            .iter()
            .filter(|n| n.note.kind == Kind::Landed)
            .collect();
        assert_eq!(landed.len(), 1);
        assert_eq!(landed[0].note.base.as_deref(), Some(merged));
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

    fn helper(&self) -> Output {
        let mut child = self
            .fleet
            .command(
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
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let gate = json!({
            "repo":REPO, "pr":self.pr, "head":self.head, "triaged":false,
            "hygiene_read":false, "no_update":false, "dry_run":false,
            "seats":["w1"], "no_comment":false
        });
        let request = json!({
            "operation":{"Land":{
                "gate":gate, "timeout":Duration::from_secs(180),
                "interval":Duration::from_secs(60), "no_pins":false
            }},
            "json":false
        });
        serde_json::to_writer(child.stdin.take().unwrap(), &request).unwrap();
        child.wait_with_output().unwrap()
    }

    async fn receipt(&self) {
        let body = json!({
            "repo":REPO, "pr":self.pr, "head":self.head, "main":self.base,
            "reviewer":"r1", "family":"claude", "model":"claude-opus-5-5",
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
        self.bus.send(&note).await.unwrap();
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
async fn protected_landing_needs_independent_review_even_with_passing_builds() {
    let Some(fleet) = Fleet::start().await else {
        return;
    };
    let d = Drill::start(fleet).await;
    d.passing_builds().await;
    refused(d.land(), "no clean review receipt");
    refused(d.helper(), "no clean review receipt");
    assert_eq!(d.main().await, d.base);
    assert!(d.bus.state_get("landed.log").await.unwrap().is_none());
    d.receipt().await;
    ok(&d
        .fleet
        .run(&["gh", "land", REPO, &d.pr.to_string(), &d.head, "--dry-run"]));
    ok(&d.helper());
    let merged = d.main().await;
    assert_eq!(git(&d.mirror, &["rev-parse", "main"]), merged);
    assert_eq!(
        git(&d.mirror, &["show", "-s", "--format=%P", "main"]),
        format!("{} {}", d.base, d.head)
    );
    d.acknowledged_once(&merged).await;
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

    // Allow staging but stop the mirror's main update, after the forge push.
    let stop = d.mirror.join("refs/heads/main.lock");
    std::fs::write(&stop, "").unwrap();
    refused(d.helper(), "main moved");
    let merged = d.main().await;
    assert_ne!(merged, d.base);
    assert_eq!(git(&d.mirror, &["rev-parse", "main"]), d.base);
    assert_eq!(
        git(&d.mirror, &["rev-parse", &format!("refs/landing/{}", d.pr)]),
        merged
    );
    let alerts = d
        .bus
        .read_notes(&[Seat::new("controller").unwrap()], 1, 100, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(
        alerts
            .iter()
            .filter(|n| n.note.body.contains("second host failed"))
            .count(),
        1
    );
    assert!(d.bus.state_get("landed.log").await.unwrap().is_none());
    std::fs::remove_file(stop).unwrap();
    ok(&d.helper());
    ok(&d.helper());
    ok(&d.land());
    assert_eq!(d.main().await, merged);
    assert_eq!(git(&d.mirror, &["rev-parse", "main"]), merged);
    d.acknowledged_once(&merged).await;
}

#[tokio::test]
async fn moved_head_and_operator_rollback() {
    let Some(fleet) = Fleet::start().await else {
        return;
    };
    let mut d = Drill::start(fleet).await;
    d.passing_builds().await;
    d.receipt().await;
    let admin = &d.fleet.forge_token;
    let change = json!({
        "branch":"codex/docs", "message":"another change",
        "files":[{"operation":"create","path":"docs/more.md","content":"R3VpZGUK"}]
    });
    send(
        &d.client,
        Req::with(
            "POST",
            format!("{API}/contents"),
            admin,
            &change.to_string(),
        ),
    )
    .await;
    let started = Instant::now();
    let next = loop {
        let pr = d.pull().await;
        if pr["head"]["sha"] != d.head && pr["mergeable"] == true {
            break pr["head"]["sha"].as_str().unwrap().to_owned();
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "waiting for the new head"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    refused(d.helper(), "target changed after dispatch");
    refused(d.land(), "head moved");
    d.head = next;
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
    let lander = std::fs::read_to_string(d.fleet.dir.path().join("lander.token")).unwrap();
    assert_eq!(d.merge(&lander).await, 405);
    assert_eq!(d.merge(admin).await, 200);
    let merged = d.main().await;
    assert_ne!(merged, d.base);
    ok(&d.land());
    ok(&d.land());
    d.acknowledged_once(&merged).await;
}
