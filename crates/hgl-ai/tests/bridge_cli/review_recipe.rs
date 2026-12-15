use super::*;
use hgl_ai_bridge::note_send::{Draft, Endpoint, Handler, ImportedRecipe, ReviewRecipe, Sent};
use hgl_ai_bus::{Bus, parse_credential};
use hgl_ai_config::forge::{Forge, ForgeProfile, ForgeProvider, ForgeRepoOverride};
use hgl_ai_gh::Settings;
use hgl_ai_install::{nats, users};
use hgl_ai_tree::TaskFile;
use serde_json::json;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const REVIEW: &str =
    "repo='demo'\n[[step]]\nname='review-step'\non=['main']\nrun='echo verified-review-step'\n";
const PLUGIN: &str = "hgl_jetbrains_plugin";
const PLUGIN_RECIPE_HEAD: &str = "abcdef0123456789abcdef0123456789abcdef01";

async fn forge(head: &str, other: &str) -> (String, Arc<AtomicU8>) {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", socket.local_addr().unwrap());
    let pulls = json!([
        {"number": 41, "head": {"ref": "codex/q1-recipe", "sha": head, "repo": {"full_name": "fixture/demo"}}, "body": "Part of #1"},
        {"number": 42, "head": {"ref": "codex/q2-other", "sha": other, "repo": {"full_name": "fixture/demo"}}, "body": "Part of #2"}
    ]);
    let mut moved_pulls = pulls.clone();
    moved_pulls[0]["head"]["sha"] = json!(other);
    // 0: stable, 1: move during the next recipe read, 2: moved.
    let head_state = Arc::new(AtomicU8::new(0));
    let state = head_state.clone();
    let recipe = json!({
        "type": "file", "encoding": "base64", "sha": "a".repeat(40),
        "content": "cmVwbz0nZGVtbycKW1tzdGVwXV0KbmFtZT0ncmV2aWV3LXN0ZXAnCm9uPVsnbWFpbiddCnJ1bj0nZWNobyB2ZXJpZmllZC1yZXZpZXctc3RlcCcK"
    });
    let recipe_path = format!("/api/v1/repos/fixture/demo/contents/recipes/demo.toml?ref={head}");
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = socket.accept().await {
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buffer[..n]),
                }
            }
            let request = String::from_utf8_lossy(&request);
            let body = match request.split_whitespace().nth(1).unwrap_or_default() {
                path if path.starts_with("/api/v1/repos/fixture/demo/pulls?state=open") => Some(
                    if state.load(Ordering::Relaxed) == 2 {
                        &moved_pulls
                    } else {
                        &pulls
                    }
                    .to_string(),
                ),
                path if path.ends_with("/issues/1") => {
                    Some(json!({"number": 1, "state": "open", "title": "Recipe"}).to_string())
                }
                path if path.ends_with("/issues/2") => {
                    Some(json!({"number": 2, "state": "open", "title": "Other"}).to_string())
                }
                path if path == recipe_path => {
                    let _ = state.compare_exchange(1, 2, Ordering::Relaxed, Ordering::Relaxed);
                    Some(recipe.to_string())
                }
                _ => None,
            };
            let status = if body.is_some() {
                "200 OK"
            } else {
                "404 Not Found"
            };
            let body = body.unwrap_or_else(|| "{}".into());
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nX-Total-Count: 2\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    (address, head_state)
}

#[test]
fn seat_imports_only_its_current_forge_recipe_and_runs_the_review_step() {
    let d = Scratch::new("review-recipe");
    let mut registry = users::Registry::default();
    let cred = |registry: &mut users::Registry, name, role| {
        let text = registry.issue(name, role, false).unwrap();
        let path = d.0.join(format!("{name}.cred"));
        std::fs::write(&path, &text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        (parse_credential(&text).unwrap(), path)
    };
    let (admin, _) = cred(&mut registry, "admin", users::Role::Admin);
    let (assigner, _) = cred(&mut registry, "assigner", users::Role::Controller);
    let (seat_credential, seat_cred) = cred(&mut registry, "seat", users::Role::Seat);
    let (writer, _) = cred(&mut registry, "review-writer", users::Role::ReviewRecipe);
    let (_, builder_cred) = cred(&mut registry, "builder", users::Role::Builder);
    let store = d.0.join("jetstream");
    std::fs::create_dir(&store).unwrap();
    let hub = hgl_ai_test_hub::HubOptions::conf(nats::render_conf(
        "127.0.0.1",
        0,
        &store,
        &nats::Auth::Accounts(&registry),
    ))
    .dir(&d.0)
    .require(true)
    .try_start()
    .unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let (admin, assigner, active) = rt.block_on(async {
        let admin = Bus::connect_with(hub.url(), admin).await.unwrap();
        let assigner = Bus::connect_with(hub.url(), assigner).await.unwrap();
        admin.provision().await.unwrap();
        let active = admin
            .build_put(
                "recipe.demo",
                b"repo='demo'\n[[step]]\nname='gate'\nrun='true'\n",
            )
            .await
            .unwrap();
        (admin, assigner, active)
    });
    let g = git(&d.0);
    let (bare, seed) = remote(&g, &d.0, "demo");
    g.run(&seed, ["switch", "-c", "codex/q1-recipe"]).unwrap();
    std::fs::create_dir(seed.join("recipes")).unwrap();
    let stale = hgl_ai_tree::testing::commit(&g, &seed, "recipes/demo.toml", REVIEW, "recipe");
    let head = hgl_ai_tree::testing::commit(&g, &seed, "change", "1", "own head");
    g.run(&seed, ["switch", "-c", "codex/q2-other", &stale])
        .unwrap();
    let other = hgl_ai_tree::testing::commit(&g, &seed, "change", "2", "other head");
    g.run(
        &seed,
        ["push", "origin", "codex/q1-recipe", "codex/q2-other"],
    )
    .unwrap();

    let (address, forge_head) = rt.block_on(forge(&head, &other));
    let (mut cfg, path) = config(&d.0, hub.url(), &seat_cred);
    cfg.github.repos = vec!["demo".into()];
    cfg.github.owner = "fixture".into();
    let token = d.0.join("forge.token");
    std::fs::write(&token, "fixture-token\n").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    cfg.github
        .profile_tokens
        .insert("fixture".into(), token.display().to_string());
    cfg.forge = Some(Forge {
        default_profile: Some("fixture".into()),
        profiles: [(
            "fixture".into(),
            ForgeProfile {
                provider: ForgeProvider::Forgejo,
                owner: "fixture".into(),
                web_base: address.clone(),
                api_base: format!("{address}/api/v1"),
                clone_url: cfg.github.clone_url.clone(),
            },
        )]
        .into(),
        ..Forge::default()
    });
    cfg.save(&path).unwrap();
    let notes = rt
        .block_on(Bus::connect_with(hub.url(), seat_credential))
        .unwrap();
    let writer = rt.block_on(Bus::connect_with(hub.url(), writer)).unwrap();
    let task_dir = d.0.join("task");
    std::fs::create_dir(&task_dir).unwrap();
    let checkout = task_dir.join("src");
    g.run(
        &seed,
        ["clone", bare.to_str().unwrap(), checkout.to_str().unwrap()],
    )
    .unwrap();
    g.run(&checkout, ["switch", "codex/q1-recipe"]).unwrap();

    let mut note = Note::new(
        Seat::new("claude").unwrap(),
        Seat::new("w1").unwrap(),
        Kind::Assign,
        "Recipe",
    );
    note.repo = Some("demo".into());
    note.issue = 1;
    let assignment = rt.block_on(assigner.send(&note)).unwrap().seq;
    let mut forged = note.clone();
    forged.body = "Forged assignment".into();
    let forged = rt.block_on(notes.send(&forged)).unwrap().seq;
    let task: TaskFile = serde_json::from_value(json!({
        "seat": "w1", "repo": "demo", "issue": 1, "branch": "codex/q1-recipe",
        "base": "origin/main", "start": head, "created_at": "20261209T000000Z",
        "seq": assignment,
    }))
    .unwrap();
    hgl_ai_tree::write_task(&task_dir, &task).unwrap();
    let task = Arc::new(Mutex::new(task));
    let handler = Turn {
        notes,
        writer,
        settings: Settings::from_config(&cfg).unwrap(),
        trusted: vec![assigner.nkey_public().unwrap()],
        task: task.clone(),
    };
    let endpoint = rt.block_on(Endpoint::bind()).unwrap();
    let (address, token) = (endpoint.address(), endpoint.token().to_string());
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let serving = rt.spawn(async move { endpoint.serve(stopped, &handler).await });
    let command = |args: &[&str], token: &str| {
        hgl(&path, args)
            .current_dir(&checkout)
            .env("HGL_AI_TASK_DIR", &task_dir)
            .env("HGL_AI_TURN", "fixture")
            .env("HGL_AI_SEAT", "other-seat")
            .env("HGL_AI_NOTE_ENDPOINT", &address)
            .env("HGL_AI_NOTE_TOKEN", token)
            .output()
            .unwrap()
    };
    let review = |file: &str| command(&["build", "recipe", "import", "--review", file], &token);
    let refusal = |o: Output, why: &str| {
        assert!(
            !o.status.success() && err(&o).contains(why),
            "{}\n{}",
            out(&o),
            err(&o)
        );
    };

    refusal(
        command(
            &["build", "recipe", "import", "--review", "recipes/demo.toml"],
            "wrong",
        ),
        "refused the turn token",
    );
    for rejected in [&other, &stale] {
        g.run(&checkout, ["switch", "--detach", rejected]).unwrap();
        refusal(
            review("recipes/demo.toml"),
            "current Forge pull request head",
        );
    }
    g.run(&checkout, ["switch", "codex/q1-recipe"]).unwrap();
    std::fs::write(
        checkout.join("modified.toml"),
        format!("{REVIEW}# modified\n"),
    )
    .unwrap();
    refusal(review("modified.toml"), "must match the recipe");
    refusal(
        command(&["build", "recipe", "import", "recipes/demo.toml"], &token),
        "may not publish",
    );

    note.recipient = Seat::new("w2").unwrap();
    let foreign_assignment = rt.block_on(assigner.send(&note)).unwrap().seq;
    for rejected in [foreign_assignment, forged] {
        task.lock().unwrap().seq = Some(rejected);
        refusal(
            review("recipes/demo.toml"),
            "not signed by a trusted assigner for this seat",
        );
    }
    task.lock().unwrap().seq = Some(assignment);
    forge_head.store(1, Ordering::Relaxed);
    refusal(
        review("recipes/demo.toml"),
        "current Forge pull request head",
    );
    assert_eq!(forge_head.swap(0, Ordering::Relaxed), 2);
    assert!(
        rt.block_on(admin.build_get("review-recipe.demo"))
            .unwrap()
            .is_none()
    );

    let imported = review("recipes/demo.toml");
    assert!(imported.status.success(), "{}", err(&imported));
    let output = out(&imported);
    let revision = output
        .trim()
        .strip_prefix("review-recipe.demo revision ")
        .unwrap();
    // A registered builder on a separate account has a different work root.
    // With the trial off the turn still runs the pinned recipe locally.
    let mut builder = cfg.clone();
    builder.paths.work_root = d.0.join("builder-work").display().to_string();
    builder.paths.data_dir = d.0.join("builder-data").display().to_string();
    builder.builder.credential = Some(builder_cred.display().to_string());
    builder.builder.rust = false;
    builder.builder.toolchains = vec!["git".into()];
    let builder_config = d.0.join("builder.toml");
    builder.save(&builder_config).unwrap();
    cfg.builder.user = Some("fixture-builder".into());
    cfg.save(&path).unwrap();
    assert!(!cfg.builder.worktree);
    let snapshots = cfg.work_root().unwrap().join("snapshots");
    assert!(!snapshots.exists());
    let log = d.0.join("builder.log");
    let _builder = Daemon(
        hgl(&builder_config, &["builder", "run"])
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    until(
        "the host builder to register",
        60,
        &|| std::fs::read_to_string(&log).unwrap_or_default(),
        || {
            rt.block_on(admin.builders())
                .unwrap()
                .iter()
                .any(|b| b.label == cfg.host && b.ready())
        },
    );
    let result = command(
        &[
            "--json",
            "build",
            "run",
            "demo",
            "--recipe-rev",
            revision,
            "--steps",
            "review-step",
        ],
        &token,
    );
    assert!(
        result.status.success(),
        "{}\n{}",
        out(&result),
        err(&result)
    );
    let summary: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(summary["status"], "pass", "{summary}");
    assert_eq!(summary["head"], head, "{summary}");
    assert!(summary["builder_job"].is_null(), "{summary}");
    assert!(summary["worktree"].is_null(), "{summary}");
    assert!(!snapshots.exists());
    assert!(!builder.work_root().unwrap().join("snapshots").exists());
    assert_eq!(summary["steps"][0]["name"], "review-step", "{summary}");
    assert_eq!(summary["steps"][0]["status"], "pass", "{summary}");
    rt.block_on(async {
        let review = admin
            .build_get("review-recipe.demo")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            review.value,
            format!("# imported-by: w1\n# head: {head}\n{REVIEW}").as_bytes()
        );
        assert_eq!(summary["recipe_rev"], review.revision);
        assert_eq!(
            admin
                .build_get("recipe.demo")
                .await
                .unwrap()
                .unwrap()
                .revision,
            active
        );
    });
    stop.send(true).unwrap();
    rt.block_on(serving).unwrap();
}

/// Two source profiles each serve PR 41 and its recipe at the exact commit.
async fn pull_forge(head: &str) -> String {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", socket.local_addr().unwrap());
    let pull = json!({
        "number": 41, "state": "open", "merged": false, "draft": false, "mergeable": true,
        "merge_commit_sha": null, "title": "Recipe", "body": "Part of #1",
        "head": {"ref": "codex/q1-recipe", "sha": head, "repo": {"full_name": "fixture/demo"}},
        "base": {"ref": "main"}
    });
    let recipe = json!({
        "type": "file", "encoding": "base64", "sha": "a".repeat(40),
        "content": "cmVwbz0nZGVtbycKW1tzdGVwXV0KbmFtZT0ncmV2aWV3LXN0ZXAnCm9uPVsnbWFpbiddCnJ1bj0nZWNobyB2ZXJpZmllZC1yZXZpZXctc3RlcCcK"
    });
    let recipe_path = format!("/api/v1/repos/fixture/demo/contents/recipes/demo.toml?ref={head}");
    let mut plugin_pull = pull.clone();
    plugin_pull["head"]["repo"]["full_name"] = json!("recipe-owner/hgl-ai");
    plugin_pull["head"]["sha"] = json!(PLUGIN_RECIPE_HEAD);
    let mut plugin_recipe = recipe.clone();
    plugin_recipe["content"] = json!(
        "cmVwbz0naGdsX2pldGJyYWluc19wbHVnaW4nCltbc3RlcF1dCm5hbWU9J3Jldmlldy1zdGVwJwpvbj1bJ21haW4nXQpydW49J2VjaG8gdmVyaWZpZWQtcmV2aWV3LXN0ZXAnCg=="
    );
    let plugin_recipe_path = format!(
        "/source/api/v1/repos/recipe-owner/hgl-ai/contents/recipes/{PLUGIN}.toml?ref={PLUGIN_RECIPE_HEAD}"
    );
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = socket.accept().await {
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buffer[..n]),
                }
            }
            let request = String::from_utf8_lossy(&request);
            let body = match request.split_whitespace().nth(1).unwrap_or_default() {
                "/api/v1/repos/fixture/demo/pulls/41" => Some(pull.to_string()),
                path if path == recipe_path => Some(recipe.to_string()),
                "/source/api/v1/repos/recipe-owner/hgl-ai/pulls/41" => {
                    Some(plugin_pull.to_string())
                }
                path if path == plugin_recipe_path => Some(plugin_recipe.to_string()),
                _ => None,
            };
            let status = if body.is_some() {
                "200 OK"
            } else {
                "404 Not Found"
            };
            let body = body.unwrap_or_else(|| "{}".into());
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });
    address
}

/// hgl-ai#1550 and #1659: stage same-repo and cross-repo recipes at their exact PR commits
/// without a checkout, exercising the controller and lander credentials.
#[test]
fn stages_same_and_cross_repository_pull_request_recipes_without_a_checkout() {
    let d = Scratch::new("pr-review-recipe");
    let mut registry = users::Registry::default();
    let cred = |registry: &mut users::Registry, name, role| {
        let text = registry.issue(name, role, false).unwrap();
        let path = d.0.join(format!("{name}.cred"));
        std::fs::write(&path, &text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        (parse_credential(&text).unwrap(), path)
    };
    let (admin, _) = cred(&mut registry, "admin", users::Role::Admin);
    let (_, controller_cred) = cred(&mut registry, "controller", users::Role::Controller);
    let (_, lander_cred) = cred(&mut registry, "lander", users::Role::Lander);
    let (_, seat_cred) = cred(&mut registry, "seat", users::Role::Seat);
    let store = d.0.join("jetstream");
    std::fs::create_dir(&store).unwrap();
    let hub = hgl_ai_test_hub::HubOptions::conf(nats::render_conf(
        "127.0.0.1",
        0,
        &store,
        &nats::Auth::Accounts(&registry),
    ))
    .dir(&d.0)
    .require(true)
    .try_start()
    .unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let (admin, active) = rt.block_on(async {
        let admin = Bus::connect_with(hub.url(), admin).await.unwrap();
        admin.provision().await.unwrap();
        let active = admin
            .build_put(
                "recipe.demo",
                b"repo='demo'\n[[step]]\nname='gate'\nrun='true'\n",
            )
            .await
            .unwrap();
        (admin, active)
    });
    let g = git(&d.0);
    let (bare, seed) = remote(&g, &d.0, "demo");
    g.run(&seed, ["switch", "-c", "codex/q1-recipe"]).unwrap();
    std::fs::create_dir(seed.join("recipes")).unwrap();
    hgl_ai_tree::testing::commit(&g, &seed, "recipes/demo.toml", REVIEW, "recipe");
    let head = hgl_ai_tree::testing::commit(&g, &seed, "change", "1", "own head");
    g.run(&seed, ["push", "origin", "codex/q1-recipe"]).unwrap();
    let address = rt.block_on(pull_forge(&head));

    // One configuration per credential; the forge settings are the same.
    let configure = |name: &str, credential: &Path| {
        let dir = d.0.join(name);
        std::fs::create_dir(&dir).unwrap();
        let (mut cfg, path) = config(&dir, hub.url(), credential);
        cfg.github.repos = vec!["demo".into(), "hgl-ai".into(), PLUGIN.into()];
        let token = dir.join("forge.token");
        std::fs::write(&token, "fixture-token\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        cfg.github
            .profile_tokens
            .insert("fixture".into(), token.display().to_string());
        cfg.github
            .profile_tokens
            .insert("source".into(), token.display().to_string());
        cfg.forge = Some(Forge {
            default_profile: Some("fixture".into()),
            profiles: [
                (
                    "fixture".into(),
                    ForgeProfile {
                        provider: ForgeProvider::Forgejo,
                        owner: "fixture".into(),
                        web_base: address.clone(),
                        api_base: format!("{address}/api/v1"),
                        clone_url: cfg.github.clone_url.clone(),
                    },
                ),
                (
                    "source".into(),
                    ForgeProfile {
                        provider: ForgeProvider::Forgejo,
                        owner: "recipe-owner".into(),
                        web_base: format!("{address}/source"),
                        api_base: format!("{address}/source/api/v1"),
                        clone_url: cfg.github.clone_url.clone(),
                    },
                ),
            ]
            .into(),
            repos: [(
                "hgl-ai".into(),
                ForgeRepoOverride {
                    profile: Some("source".into()),
                    ..ForgeRepoOverride::default()
                },
            )]
            .into(),
            ..Forge::default()
        });
        cfg.save(&path).unwrap();
        path
    };
    let controller = configure("controller", &controller_cred);
    let lander = configure("lander", &lander_cred);
    let seat = configure("seat", &seat_cred);
    // The controller's turn has no tree: run from an empty directory.
    let treeless = d.0.join("treeless");
    std::fs::create_dir(&treeless).unwrap();
    let stage = |config: &Path, repo: &str, pr: &str, head: &str, extra: &[&str]| {
        let mut args = vec!["build", "recipe", "import"];
        args.extend_from_slice(extra);
        args.extend(["--repo", repo, "--pr", pr, "--head", head]);
        hgl(config, &args)
            .current_dir(&treeless)
            .env_remove("HGL_AI_RECIPE_SOURCE_CONFIG")
            .env("HGL_AI_SEAT", "controller")
            .output()
            .unwrap()
    };
    let refusal = |o: Output, why: &str| {
        assert!(
            !o.status.success() && err(&o).contains(why),
            "{}\n{}",
            out(&o),
            err(&o)
        );
    };

    // Review only: without --review the command does not parse.
    refusal(stage(&controller, "demo", "41", &head, &[]), "--review");
    // In a bridge turn the recorded seat is the turn's own: --imported-by is refused
    // before any credential or forge use, whatever the credential (r13).
    for config in [&seat, &controller] {
        let forged = hgl(
            config,
            &[
                "build",
                "recipe",
                "import",
                "--review",
                "--repo",
                "demo",
                "--pr",
                "41",
                "--head",
                &head,
                "--imported-by",
                "controller",
            ],
        )
        .current_dir(&treeless)
        .env("HGL_AI_TURN", "fixture")
        .env("HGL_AI_SEAT", "w1")
        .output()
        .unwrap();
        refusal(
            forged,
            "the bridge records the turn's seat; drop --imported-by",
        );
    }
    // A short head, a head not on the pull request and an unknown pull request.
    refusal(
        stage(&controller, "demo", "41", &head[..12], &["--review"]),
        "full 40-character commit ID",
    );
    refusal(
        stage(
            &controller,
            "demo",
            "41",
            &bare_sha(&g, &bare),
            &["--review"],
        ),
        "is not a commit of pull request #41",
    );
    refusal(
        stage(&controller, "demo", "42", &head, &["--review"]),
        "could not read pull request #42",
    );
    // A seat credential cannot stage it, nor import an active recipe.
    refusal(
        stage(&seat, "demo", "41", &head, &["--review"]),
        "a seat credential cannot stage a review recipe",
    );
    let file = d.0.join("active.toml");
    std::fs::write(&file, REVIEW).unwrap();
    refusal(
        hgl(
            &seat,
            &["build", "recipe", "import", file.to_str().unwrap()],
        )
        .current_dir(&treeless)
        .output()
        .unwrap(),
        "may not publish",
    );
    assert!(
        rt.block_on(admin.build_get("review-recipe.demo"))
            .unwrap()
            .is_none()
    );

    let staged = stage(&controller, "demo", "41", &head, &["--review"]);
    assert!(staged.status.success(), "{}", err(&staged));
    let output = out(&staged);
    let revision = output
        .trim()
        .strip_prefix("review-recipe.demo revision ")
        .and_then(|rest| rest.strip_suffix(&format!(" (#41 at {head})")))
        .unwrap_or_else(|| panic!("{output}"))
        .to_owned();
    let show = |repo: &str, revision: &str| {
        let shown = hgl(
            &seat,
            &["--json", "build", "recipe", "show", repo, "--rev", revision],
        )
        .current_dir(&treeless)
        .output()
        .unwrap();
        assert!(shown.status.success(), "{}", err(&shown));
        serde_json::from_slice::<serde_json::Value>(&shown.stdout).unwrap()
    };
    let shown = show("demo", &revision);
    assert_eq!(shown["repo"], "demo", "{shown}");
    assert_eq!(shown["imported_by"], "controller", "{shown}");
    assert_eq!(shown["head"], head, "{shown}");
    assert_eq!(shown["pr"], 41, "{shown}");
    assert_eq!(shown.get("source_repo"), Some(&serde_json::Value::Null));
    assert_eq!(
        shown["text"],
        format!("# imported-by: controller\n# head: {head}\n# pr: 41\n{REVIEW}"),
    );

    // Any checkout of the head runs the staged revision.
    let checkout = d.0.join("checkout");
    g.run(
        &seed,
        ["clone", bare.to_str().unwrap(), checkout.to_str().unwrap()],
    )
    .unwrap();
    g.run(&checkout, ["switch", "codex/q1-recipe"]).unwrap();
    // No --steps: the revision's own steps for this platform run.
    let result = hgl(
        &seat,
        &["--json", "build", "run", "demo", "--recipe-rev", &revision],
    )
    .current_dir(&checkout)
    .output()
    .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        out(&result),
        err(&result)
    );
    let summary: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(summary["status"], "pass", "{summary}");
    assert_eq!(summary["head"], head, "{summary}");
    assert_eq!(summary["recipe_rev"].to_string(), revision, "{summary}");
    assert_eq!(summary["steps"][0]["name"], "review-step", "{summary}");
    // The gate recipe is untouched.
    let gate = rt
        .block_on(admin.build_get("recipe.demo"))
        .unwrap()
        .unwrap();
    assert_eq!(gate.revision, active);

    // The lander invokes the same import as the installed helper. The plugin's profile
    // has no PR 41. The source has PR 41, but only with its own exact recipe commit.
    let from_source = ["--review", "--source-repo", "hgl-ai"];
    refusal(
        stage(&lander, PLUGIN, "41", PLUGIN_RECIPE_HEAD, &["--review"]),
        "could not read pull request #41",
    );
    refusal(
        stage(&lander, PLUGIN, "41", &head, &from_source),
        "is not a commit of pull request #41",
    );
    refusal(
        stage(
            &lander,
            "unconfigured",
            "41",
            PLUGIN_RECIPE_HEAD,
            &from_source,
        ),
        "expected a configured repository",
    );
    refusal(
        stage(
            &lander,
            PLUGIN,
            "41",
            PLUGIN_RECIPE_HEAD,
            &["--review", "--source-repo", "unconfigured"],
        ),
        "repository is not in github.repos",
    );
    refusal(
        stage(&seat, PLUGIN, "41", PLUGIN_RECIPE_HEAD, &from_source),
        "a seat credential cannot stage a review recipe",
    );
    let staged = stage(&lander, PLUGIN, "41", PLUGIN_RECIPE_HEAD, &from_source);
    assert!(staged.status.success(), "{}", err(&staged));
    let plugin = rt
        .block_on(admin.build_get(&format!("review-recipe.{PLUGIN}")))
        .unwrap()
        .unwrap();
    assert_eq!(
        out(&staged),
        format!(
            "review-recipe.{PLUGIN} revision {} (#41 at {PLUGIN_RECIPE_HEAD})\n",
            plugin.revision
        )
    );
    let recipe = REVIEW.replacen("demo", PLUGIN, 1);
    let shown = show(PLUGIN, &plugin.revision.to_string());
    assert_eq!(shown["repo"], PLUGIN, "{shown}");
    assert_eq!(shown["key"], format!("review-recipe.{PLUGIN}"), "{shown}");
    assert_eq!(shown["head"], PLUGIN_RECIPE_HEAD, "{shown}");
    assert_eq!(shown["pr"], 41, "{shown}");
    assert_eq!(shown["source_repo"], "hgl-ai", "{shown}");
    assert_eq!(
        shown["text"],
        format!(
            "# imported-by: controller source-repo: hgl-ai\n# head: {PLUGIN_RECIPE_HEAD}\n# pr: 41\n{recipe}"
        ),
    );
    for key in [format!("recipe.{PLUGIN}"), "review-recipe.hgl-ai".into()] {
        assert!(
            rt.block_on(admin.build_get(&key)).unwrap().is_none(),
            "{key}"
        );
    }

    // A seat credential in the controller's inbox takes the authenticated
    // endpoint before any local install-profile or sudo access (hgl-ai#2248).
    let mut cfg = Config::load(&seat).unwrap();
    cfg.github.landing_via_sudo = true;
    cfg.save(&seat).unwrap();
    let endpoint = rt.block_on(Endpoint::bind()).unwrap();
    let (address, token) = (endpoint.address(), endpoint.token().to_string());
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let serving = rt.spawn(async move {
        endpoint
            .serve(stopped, &ControllerTurn(plugin.revision))
            .await
    });
    let delegate = |token: &str, head: &str| {
        hgl(
            &seat,
            &[
                "build",
                "recipe",
                "import",
                "--review",
                "--repo",
                PLUGIN,
                "--source-repo",
                "hgl-ai",
                "--pr",
                "41",
                "--head",
                head,
            ],
        )
        .current_dir(&treeless)
        .env("HGL_AI_TURN", "fixture")
        .env("HGL_AI_SEAT", &cfg.github.controller)
        .env("HGL_AI_NOTE_ENDPOINT", &address)
        .env("HGL_AI_NOTE_TOKEN", token)
        .output()
        .unwrap()
    };
    refusal(
        delegate("wrong", PLUGIN_RECIPE_HEAD),
        "refused the turn token",
    );
    refusal(delegate(&token, &head), "host profile refused");
    let delegated = delegate(&token, PLUGIN_RECIPE_HEAD);
    assert!(delegated.status.success(), "{}", err(&delegated));
    assert_eq!(out(&delegated), out(&staged));
    stop.send(true).unwrap();
    rt.block_on(serving).unwrap();
}

/// Stand in for the host helper with the real lander revision from the fixture.
struct ControllerTurn(u64);

impl Handler for ControllerTurn {
    fn send(
        &self,
        _: Draft,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<Sent, String>> + Send + '_>> {
        unreachable!()
    }

    fn import_pr_review(
        &self,
        request: hgl_ai_proto::build::PrRecipe,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<u64, String>> + Send + '_>> {
        Box::pin(async move {
            assert_eq!(request.repo, PLUGIN);
            assert_eq!(request.source_repo(), "hgl-ai");
            assert_eq!(request.pr, 41);
            if request.head != PLUGIN_RECIPE_HEAD {
                return Err("host profile refused".into());
            }
            Ok(self.0)
        })
    }
}

/// The bare remote's `main`: a commit the fixture forge does not know on pull request 41.
fn bare_sha(g: &hgl_ai_tree::Git, bare: &std::path::Path) -> String {
    g.run(bare, ["rev-parse", "main"])
        .unwrap()
        .trim()
        .to_owned()
}

struct Turn {
    notes: Bus,
    writer: Bus,
    settings: Settings,
    trusted: Vec<String>,
    task: Arc<Mutex<TaskFile>>,
}

impl Handler for Turn {
    fn send(
        &self,
        _: Draft,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<Sent, String>> + Send + '_>> {
        unreachable!("this turn only imports recipes");
    }

    fn import_review(
        &self,
        draft: ReviewRecipe,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<ImportedRecipe, String>> + Send + '_>> {
        let task = self.task.lock().unwrap().clone();
        Box::pin(async move {
            hgl_ai_gh::review_recipe::import(
                &self.notes,
                &self.writer,
                &self.settings,
                &self.trusted,
                &task,
                draft,
            )
            .await
        })
    }
}
