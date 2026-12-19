use super::*;
use crate::repo_config::{RecipeOverrides, activate_recipes};
use crate::testutil::tiered_pr;

const ALLOW_MISSING: RecipeOverrides = RecipeOverrides {
    allow_missing: true,
    allow_old_readers: false,
};

const LAND_RECIPE: &str = "repo = 'alpha'\n[[step]]\nname = 'test'\nrun = 'true'\n";
const LAND_RELEASE: &str = r#"
[[release]]
[release.version]
source = "cargo-workspace"
scheme = "year.month.count"
tag = "{version}"
package = "alpha"
[release.trigger]
kind = "tag"

[[release]]
name = "plugin"
[release.version]
source = "plugin-xml"
scheme = "semver"
tag = "plugin-{version}"
[release.trigger]
kind = "workflow-dispatch"
workflows = ["Publish"]
[[release.target]]
name = "assets"
kind = "github-release"
[[release.target]]
name = "marketplace"
kind = "jetbrains-marketplace"
"#;
const LAND_MAIN: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
const CONFIG_MAIN_REQUEST: &str =
    "--method GET --hostname github.com -- repos/hhenson/alpha/git/ref/heads/main";

fn config_file(blob: char, text: &str) -> String {
    use base64::{Engine, engine::general_purpose::STANDARD};
    serde_json::json!({
        "sha": blob.to_string().repeat(40),
        "type": "file",
        "encoding": "base64",
        "content": STANDARD.encode(text),
    })
    .to_string()
}

#[tokio::test]
async fn helper_reports_a_refused_purge_on_release_and_on_drop() {
    use crate::lock::{LeaseRelease, drain_on_exit};
    use std::sync::Arc;

    let Some(h) = hub() else { return };
    let b = Arc::new(bus(&h).await);
    let js = async_nats::jetstream::new(async_nats::connect(&h.url).await.unwrap());
    let stream = js
        .get_stream(format!("KV_{}", hgl_ai_proto::KV_LOCKS))
        .await
        .unwrap();
    let mut config = stream.cached_info().config.clone();
    // Leave acquisition and identity checks intact, but refuse KV purges.
    config.allow_rollup = false;
    js.update_stream(config).await.unwrap();

    for (repo, explicit) in [("alpha", true), ("beta", false)] {
        let (landing, release) = drain_on_exit(b.clone(), Duration::from_secs(30), async {
            let lock = LandLock::acquire(&b, repo, "helper", Duration::ZERO)
                .await
                .unwrap();
            if explicit {
                assert_eq!(lock.release().await, LeaseRelease::Unconfirmed);
            }
            "merged"
        })
        .await;
        assert_eq!(landing, "merged");
        assert_eq!(release, LeaseRelease::Unconfirmed);
        assert!(
            b.lock_get(&hgl_ai_proto::land_lock_key(repo))
                .await
                .unwrap()
                .is_some()
        );
    }
}

#[tokio::test]
async fn landed_notes_publish_one_merge_event_with_the_real_task() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let seats = vec![Seat::new("w1").unwrap(), Seat::new("w2").unwrap()];
    for _ in 0..2 {
        land::send_landed(
            &s,
            &b,
            "alpha",
            7,
            980,
            HEAD,
            "work",
            MERGE,
            "landed",
            &seats,
            "20261207T010000Z",
        )
        .await
        .unwrap();
    }
    let notes = b
        .read_notes(
            &[seats[0].clone(), seats[1].clone(), Seat::broadcast()],
            1,
            20,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(
        notes.len(),
        4,
        "two authors, task broadcast, review cleanup"
    );
    let events = b
        .history(
            hgl_ai_proto::STREAM_EVENTS,
            &hgl_ai_proto::EventKind::Merged.subject(),
            chrono::DateTime::UNIX_EPOCH,
            10,
        )
        .await
        .unwrap();
    assert_eq!(events.len(), 1, "one merge, including its retry");
    let event: hgl_ai_proto::Event = serde_json::from_slice(&events[0].payload).unwrap();
    assert_eq!(event.pr, Some(7));
    assert_eq!(event.task.as_ref().unwrap().issue, 980);
    assert_eq!(event.repo.as_deref(), Some("alpha"));
    assert_eq!(event.commit.as_deref(), Some(HEAD));
    let merge = event.merge.as_ref().unwrap();
    assert_eq!(merge.merge_commit, MERGE);
    assert_eq!(merge.resulting_main, MERGE);
    event.check().unwrap();
    assert_eq!(event.by, s.controller.as_str());
}

#[tokio::test]
async fn landing_imports_merged_configuration_once_across_restart() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    b.builder_put(&old_builder()).await.unwrap();
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins.clear();
    let parent = "a".repeat(40);
    let gh = landing_gh(|g| {
        g.on(
            &format!("git/commits/{MERGE}"),
            &serde_json::json!({"parents": [{"sha": parent}, {"sha": HEAD}]}).to_string(),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={MERGE}"),
            &config_file('b', LAND_RECIPE),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={parent}"),
            &config_file('c', "previous recipe"),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={LAND_MAIN}"),
            &config_file('b', LAND_RECIPE),
        )
        .on(
            &format!("contents/release.toml?ref={MERGE}"),
            &config_file('d', LAND_RELEASE),
        )
        .on(
            &format!("contents/release.toml?ref={LAND_MAIN}"),
            &config_file('d', LAND_RELEASE),
        )
    });
    let opts = land::LandOpts::default();

    b.state_put("test.fault.config-imported", "stop")
        .await
        .unwrap();
    let stopped = land::land(&gh, &s, &b, "alpha", 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(stopped.outcome.kind(), crate::gate::Kind::Partial);
    assert!(stopped.outcome.line.contains("repository configuration"));
    assert!(landed_notes(&b).await.is_empty());
    let recipe = b.build_get("recipe.alpha").await.unwrap().unwrap();
    assert_eq!(recipe.value, LAND_RECIPE.as_bytes());
    let release = b.build_get("release.alpha").await.unwrap().unwrap();
    assert_eq!(release.value, LAND_RELEASE.as_bytes());

    b.state_del("test.fault.config-imported").await.unwrap();
    let restarted_bus = bus(&h).await;
    let resumed = land::land(&gh, &s, &restarted_bus, "alpha", 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(resumed.outcome.kind(), crate::gate::Kind::Resumed);
    let lines = [
        format!("Imported recipe.alpha revision {}.", recipe.revision),
        format!("Imported release.alpha revision {}.", release.revision),
    ];
    let notes = restarted_bus
        .read_notes(&[Seat::broadcast()], 1, 100, Duration::ZERO)
        .await
        .unwrap();
    let landed: Vec<_> = notes
        .iter()
        .filter(|n| n.note.kind == Kind::Landed)
        .collect();
    assert_eq!(landed.len(), 2);
    for line in lines {
        assert!(resumed.after.contains(&line));
        assert!(landed.iter().all(|n| n.note.body.contains(&line)));
        assert!(
            gh.sent_bodies("issues/7/comments")
                .iter()
                .any(|body| body.contains(&line))
        );
    }
    for key in ["recipe.alpha", "release.alpha"] {
        assert_eq!(restarted_bus.build_history(key).await.unwrap().len(), 1);
    }
    assert_eq!(posts(&gh, "issues/7/comments"), 1);
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1);
    let plan = crate::release::plan(&restarted_bus, "alpha", None)
        .await
        .unwrap();
    assert_eq!(plan["revision"], release.revision);
    assert_eq!(plan["version"]["source"], "cargo-workspace");
    let plugin = crate::release::plan(&restarted_bus, "alpha", Some("plugin"))
        .await
        .unwrap();
    assert_eq!(plugin["targets"][0]["kind"], "github-release");
    assert_eq!(plugin["targets"][1]["kind"], "jetbrains-marketplace");
    assert!(
        crate::release::plan(&restarted_bus, "alpha", Some("unknown"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn landing_defers_missing_tools_and_allows_later_explicit_activation() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins.clear();
    let parent = "a".repeat(40);
    let recipe =
        "repo = 'alpha'\n[[step]]\nname = 'test'\nrun = 'true'\nneeds = ['tool:nats-server']\n";
    let gh = landing_gh(|g| {
        g.on(
            &format!("git/commits/{MERGE}"),
            &serde_json::json!({"parents": [{"sha": parent}, {"sha": HEAD}]}).to_string(),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={MERGE}"),
            &config_file('b', recipe),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={parent}"),
            &config_file('c', "previous recipe"),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={LAND_MAIN}"),
            &config_file('b', recipe),
        )
    });
    b.builder_put(&old_builder()).await.unwrap();
    let landed = land::land(&gh, &s, &b, "alpha", 7, HEAD, &Default::default())
        .await
        .unwrap();
    assert!(landed.outcome.is_landed(), "{}", landed.outcome.line);
    let line = "Recipe recipe.alpha not activated: builder linux-a lacks tool:nats-server.";
    assert!(landed.after.iter().any(|s| s == line));
    assert!(
        gh.sent_bodies("issues/7/comments")
            .iter()
            .any(|body| body.contains(line))
    );
    assert!(!landed_notes(&b).await.is_empty());
    assert!(b.build_get("recipe.alpha").await.unwrap().is_none());

    let forge = crate::forge::for_repo(&gh, &s, "alpha").unwrap();
    let activated = activate_recipes(&forge, &s, &b, "alpha", MERGE, ALLOW_MISSING)
        .await
        .unwrap();
    let active = b.build_get("recipe.alpha").await.unwrap().unwrap();
    assert_eq!(active.value, recipe.as_bytes());
    assert_eq!(active.revision, activated.imported[0].revision);

    assert_eq!(b.build_history("recipe.alpha").await.unwrap().len(), 1);
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1);
}

#[tokio::test]
async fn landing_defers_unreadable_recipe_and_sends_the_same_notes_on_retry() {
    for retry in [false, true] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        authored_and_reviewed(&b).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins.clear();
        let previous = b
            .build_put("recipe.alpha", LAND_RECIPE.as_bytes())
            .await
            .unwrap();
        let mut builder = old_builder();
        b.builder_put(&builder).await.unwrap();
        let recipe = format!("{LAND_RECIPE}parallel_safe = false\n");
        let gh = landing_gh(|g| {
            g.on(
                &format!("git/commits/{MERGE}"),
                &serde_json::json!({"parents": [{"sha": "a".repeat(40)}]}).to_string(),
            )
            .on(
                &format!("contents/recipes/alpha.toml?ref={MERGE}"),
                &config_file('b', &recipe),
            )
            .on(
                &format!("contents/recipes/alpha.toml?ref={LAND_MAIN}"),
                &config_file('b', &recipe),
            )
            .on(
                &format!("contents/release.toml?ref={MERGE}"),
                &config_file('c', LAND_RELEASE),
            )
            .on(
                &format!("contents/release.toml?ref={LAND_MAIN}"),
                &config_file('c', LAND_RELEASE),
            )
        });
        let line = "Recipe recipe.alpha not activated: builder linux-a (version 2026.12.8) cannot read fields step.parallel_safe.";
        let opts = land::LandOpts::default();
        if retry {
            b.state_put("test.fault.notes-done", "stop").await.unwrap();
            let stopped = land::land(&gh, &s, &b, "alpha", 7, HEAD, &opts)
                .await
                .unwrap();
            assert_eq!(stopped.outcome.kind(), crate::gate::Kind::Partial);
            let record = crate::progress::read(&b, "alpha", 7)
                .await
                .unwrap()
                .unwrap();
            assert!(record.has(crate::progress::CONFIG));
            assert!(record.deferred_recipes.is_empty());
            assert!(record.landed_body.unwrap().lines().any(|s| s == line));
            assert!(!landed_notes(&b).await.is_empty());
            assert_eq!(posts(&gh, "issues/7/comments"), 0);
            builder.running_version = "2026.12.9".into();
            b.builder_put(&builder).await.unwrap();
            b.state_del("test.fault.notes-done").await.unwrap();
        }
        let landed = land::land(&gh, &s, &b, "alpha", 7, HEAD, &opts)
            .await
            .unwrap();
        assert!(landed.outcome.is_landed(), "{}", landed.outcome.line);
        assert!(landed.after.iter().any(|s| s == line));
        assert_eq!(
            b.build_get("recipe.alpha").await.unwrap().unwrap().revision,
            previous
        );
        assert_eq!(
            b.build_get("release.alpha").await.unwrap().unwrap().value,
            LAND_RELEASE.as_bytes()
        );
        let notes = b
            .read_notes(
                &[Seat::new("w1").unwrap(), Seat::broadcast()],
                1,
                100,
                Duration::ZERO,
            )
            .await
            .unwrap();
        let notes: Vec<_> = notes
            .iter()
            .filter(|n| n.note.kind == Kind::Landed)
            .collect();
        assert_eq!(notes.len(), 3, "author, task and review cleanup");
        for note in notes {
            assert_eq!(note.note.body.lines().filter(|s| *s == line).count(), 1);
        }
        assert_eq!(posts(&gh, "issues/7/comments"), 1);
        assert!(
            gh.sent_bodies("issues/7/comments")
                .iter()
                .any(|body| body.contains(line))
        );
        assert_eq!(posts(&gh, "pulls/7/merge-async"), 1);
    }
}

#[tokio::test]
async fn landing_retries_forge_failure_after_refusal_then_defers_the_whole_recipe_set() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-ai".into(), "alpha".into(), "beta".into()];
    s.pins.clear();
    let alpha = b.build_put("recipe.alpha", b"old-alpha").await.unwrap();
    let beta = b.build_put("recipe.beta", b"old-beta").await.unwrap();
    b.builder_put(&old_builder()).await.unwrap();
    let unreadable = format!(
        "{}parallel_safe = true\n",
        LAND_RECIPE.replace("alpha", "beta")
    );
    let gh = entry_reads_gh(0, |g| {
        g.on(
            &format!("git/commits/{MERGE}"),
            &serde_json::json!({"parents": [{"sha": "a".repeat(40)}]}).to_string(),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={MERGE}"),
            &config_file('b', LAND_RECIPE),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={LAND_MAIN}"),
            &config_file('b', LAND_RECIPE),
        )
        .on(
            &format!("contents/recipes/beta.toml?ref={MERGE}"),
            &config_file('c', &unreadable),
        )
        .on(
            &format!("contents/recipes/beta.toml?ref={LAND_MAIN}"),
            &config_file('c', &unreadable),
        )
        .push_fail_once(
            &format!("contents/release.toml?ref={MERGE}"),
            "gh: read failed (HTTP 500)",
        )
    });
    let opts = land::LandOpts {
        closes: Some(7),
        seats: vec![Seat::new("w1").unwrap()],
        ..Default::default()
    };
    let stopped = land::land(&gh, &s, &b, "hgl-ai", 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(stopped.outcome.kind(), crate::gate::Kind::Partial);
    assert!(
        stopped.outcome.line.contains("repository configuration"),
        "{}",
        stopped.outcome.line
    );
    assert!(landed_notes(&b).await.is_empty());
    let resumed = land::land(&gh, &s, &b, "hgl-ai", 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(
        resumed.outcome.kind(),
        crate::gate::Kind::Resumed,
        "{}",
        resumed.outcome.line
    );
    for (key, revision) in [("recipe.alpha", alpha), ("recipe.beta", beta)] {
        assert_eq!(b.build_get(key).await.unwrap().unwrap().revision, revision);
        let prefix = format!("Recipe {key} not activated:");
        assert_eq!(
            resumed
                .after
                .iter()
                .filter(|line| line.starts_with(&prefix))
                .count(),
            1
        );
    }
    assert!(!landed_notes(&b).await.is_empty());
    assert_eq!(posts(&gh, "issues/7/comments"), 1);
}

#[tokio::test]
async fn hgl_ai_landing_activates_another_repositorys_recipe_and_reports_its_revision() {
    for configured in [true, false] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let previous = b.build_put("recipe.alpha", b"previous").await.unwrap();
        let mut s = settings();
        s.repos = vec!["hgl-ai".into(), "beta".into()];
        if configured {
            s.repos.insert(1, "alpha".into());
        }
        s.pins.clear();
        let parent = "a".repeat(40);
        let gh = FakeGh::default()
            .on("issues/7/comments", "[]")
            .on("pulls/7", &fixture("pr-merged.json"))
            .on(
                "git/ref/heads/main",
                &serde_json::json!({"object":{"sha":MERGE}}).to_string(),
            )
            .on(
                &format!("git/commits/{MERGE}"),
                &serde_json::json!({"parents": [{"sha": parent}]}).to_string(),
            )
            .on(
                &format!("contents/recipes/alpha.toml?ref={MERGE}"),
                &config_file('b', LAND_RECIPE),
            )
            .on(
                &format!("contents/recipes/alpha.toml?ref={parent}"),
                &config_file('c', "previous recipe"),
            );
        let opts = land::LandOpts {
            notify: false,
            comment: false,
            ..Default::default()
        };

        let landed = land::land(&gh, &s, &b, "hgl-ai", 7, HEAD, &opts)
            .await
            .unwrap();
        let recipe = b.build_get("recipe.alpha").await.unwrap().unwrap();
        assert_eq!(
            recipe.value,
            LAND_RECIPE.as_bytes(),
            "configured={configured}"
        );
        assert!(recipe.revision > previous);
        let line = format!("Imported recipe.alpha revision {}.", recipe.revision);
        assert!(landed.after.contains(&line), "{:?}", landed.after);
        assert!(b.build_get("recipe.hgl-ai").await.unwrap().is_none());
        assert!(b.build_get("recipe.beta").await.unwrap().is_none());
    }
}

#[tokio::test]
async fn landing_leaves_unchanged_or_superseded_configuration_alone() {
    for unchanged in [true, false] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins.clear();
        let active = b.build_put("recipe.alpha", b"active").await.unwrap();
        let parent = "a".repeat(40);
        let main = "f".repeat(40);
        let main_file = format!("contents/recipes/alpha.toml?ref={main}");
        let gh = FakeGh::default()
            .on("issues/7/comments", "[]")
            .on("pulls/7", &fixture("pr-merged.json"))
            .on(
                "git/ref/heads/main",
                &serde_json::json!({"object":{"sha":main}}).to_string(),
            )
            .on(
                &format!("git/commits/{MERGE}"),
                &serde_json::json!({"parents": [{"sha": parent}]}).to_string(),
            )
            .on(
                &format!("contents/recipes/alpha.toml?ref={MERGE}"),
                &config_file('b', LAND_RECIPE),
            )
            .on(
                &format!("contents/recipes/alpha.toml?ref={parent}"),
                &config_file(if unchanged { 'b' } else { 'c' }, LAND_RECIPE),
            )
            .on(&main_file, &config_file('d', "newer recipe"))
            .on(
                &format!("compare/{MERGE}...{main}"),
                r#"{"status":"ahead"}"#,
            );
        let opts = land::LandOpts {
            notify: false,
            comment: false,
            ..Default::default()
        };
        let landed = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts)
            .await
            .unwrap();
        assert_eq!(
            landed.outcome.kind(),
            crate::gate::Kind::Resumed,
            "{}",
            landed.outcome.line
        );
        assert_eq!(
            b.build_get("recipe.alpha").await.unwrap().unwrap().revision,
            active
        );
        assert_eq!(
            gh.calls().iter().any(|c| c.contains(&main_file)),
            !unchanged
        );
    }
}

#[tokio::test]
async fn landing_waits_if_github_still_shows_main_before_the_merge() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins.clear();
    let parent = "a".repeat(40);
    let gh = FakeGh::default()
        .on("issues/7/comments", "[]")
        .on("pulls/7", &fixture("pr-merged.json"))
        .once(
            CONFIG_MAIN_REQUEST,
            &serde_json::json!({"object":{"sha": parent}}).to_string(),
        )
        .on(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha": MERGE}}).to_string(),
        )
        .on(
            &format!("git/commits/{MERGE}"),
            &serde_json::json!({"parents": [{"sha": parent}]}).to_string(),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={MERGE}"),
            &config_file('b', LAND_RECIPE),
        )
        .on(
            &format!("compare/{MERGE}...{parent}"),
            r#"{"status":"behind"}"#,
        );
    let opts = land::LandOpts::default();
    let partial = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(partial.outcome.kind(), crate::gate::Kind::Partial);
    assert!(
        partial
            .outcome
            .line
            .contains("GitHub main does not yet show")
    );
    assert!(b.build_get("recipe.alpha").await.unwrap().is_none());
    let resumed = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(resumed.outcome.kind(), crate::gate::Kind::Resumed);
    assert_eq!(
        b.build_get("recipe.alpha").await.unwrap().unwrap().value,
        LAND_RECIPE.as_bytes()
    );
}

struct ConcurrentImport<'a> {
    gh: FakeGh,
    other: &'a Bus,
    during: &'a str,
    key: &'a str,
}

impl crate::exec::Gh for ConcurrentImport<'_> {
    async fn exec(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
    ) -> crate::Result<crate::exec::Output> {
        if args.join(" ").contains(self.during) {
            self.other
                .build_put(self.key, b"concurrent import")
                .await
                .unwrap();
        }
        self.gh.exec(args, stdin).await
    }
}

#[tokio::test]
async fn landing_refuses_a_recipe_written_during_its_main_read() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    b.build_put("recipe.alpha", b"original").await.unwrap();
    let other = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins.clear();
    let parent = "a".repeat(40);
    let gh = FakeGh::default()
        .on("issues/7/comments", "[]")
        .on("pulls/7", &fixture("pr-merged.json"))
        .on(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha": MERGE}}).to_string(),
        )
        .on(
            &format!("git/commits/{MERGE}"),
            &serde_json::json!({"parents": [{"sha": parent}]}).to_string(),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={MERGE}"),
            &config_file('b', LAND_RECIPE),
        );
    let gh = ConcurrentImport {
        gh,
        other: &other,
        during: CONFIG_MAIN_REQUEST,
        key: "recipe.alpha",
    };
    let result = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &Default::default())
        .await
        .unwrap();
    assert_eq!(result.outcome.kind(), crate::gate::Kind::Partial);
    assert!(result.outcome.line.contains("repository configuration"));
    assert_eq!(
        b.build_get("recipe.alpha").await.unwrap().unwrap().value,
        b"concurrent import"
    );
    assert!(landed_notes(&b).await.is_empty());
}

#[tokio::test]
async fn landing_cannot_defer_a_partially_written_recipe_set_after_restart() {
    Box::pin(check_recipe_restart(RecipeRestart::Cas)).await;
    Box::pin(check_recipe_restart(RecipeRestart::Recheck)).await;
}

#[tokio::test]
async fn landing_cannot_defer_a_recipe_discovered_after_the_first_write() {
    Box::pin(check_recipe_restart(RecipeRestart::NewTarget)).await;
}

#[tokio::test]
async fn landing_cannot_defer_a_partial_write_from_a_legacy_record() {
    Box::pin(check_recipe_restart(RecipeRestart::Legacy)).await;
}

enum RecipeRestart {
    Cas,
    Recheck,
    NewTarget,
    Legacy,
}

async fn check_recipe_restart(case: RecipeRestart) {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-ai".into(), "alpha".into()];
    s.pins.clear();
    let old_beta = LAND_RECIPE.replace("alpha", "beta");
    let beta = format!("{old_beta}parallel_safe = true\n");
    let gh = entry_reads_gh(0, |g| {
        let mut g = g.on(
            &format!("git/commits/{MERGE}"),
            &serde_json::json!({"parents": [{"sha": "a".repeat(40)}]}).to_string(),
        );
        for sha in [MERGE, LAND_MAIN] {
            g = g
                .on(
                    &format!("contents/recipes/alpha.toml?ref={sha}"),
                    &config_file('b', LAND_RECIPE),
                )
                .on(
                    &format!("contents/recipes/beta.toml?ref={sha}"),
                    &config_file('c', &beta),
                );
        }
        g
    });
    let opts = land::LandOpts {
        seats: vec![Seat::new("w1").unwrap()],
        ..Default::default()
    };
    let (first, gh) = if matches!(case, RecipeRestart::NewTarget) {
        b.state_put("test.fault.config-imported", "stop")
            .await
            .unwrap();
        let first = land::land(&gh, &s, &b, "hgl-ai", 7, HEAD, &opts)
            .await
            .unwrap();
        b.state_del("test.fault.config-imported").await.unwrap();
        assert!(b.build_get("recipe.beta").await.unwrap().is_none());
        // Only the retry discovers beta through the active recipe keys.
        b.build_put("recipe.beta", old_beta.as_bytes())
            .await
            .unwrap();
        (first, gh)
    } else {
        s.repos.push("beta".into());
        let initial = if matches!(case, RecipeRestart::Recheck) {
            &beta
        } else {
            &old_beta
        };
        b.build_put("recipe.beta", initial.as_bytes())
            .await
            .unwrap();
        // The last configuration read runs after both recipe revisions were sampled.
        let other = bus(&h).await;
        let race = ConcurrentImport {
            gh,
            other: &other,
            during: "contents/release.toml?",
            key: "recipe.beta",
        };
        let first = land::land(&race, &s, &b, "hgl-ai", 7, HEAD, &opts)
            .await
            .unwrap();
        assert_eq!(
            b.build_get("recipe.beta").await.unwrap().unwrap().value,
            b"concurrent import"
        );
        (first, race.gh)
    };
    assert_eq!(
        first.outcome.kind(),
        crate::gate::Kind::Partial,
        "{}",
        first.outcome.line
    );
    let alpha = b.build_get("recipe.alpha").await.unwrap().unwrap();
    assert_eq!(alpha.value, LAND_RECIPE.as_bytes());
    let before_retry = b.build_get("recipe.beta").await.unwrap().unwrap();
    let pending = crate::progress::read(&b, "hgl-ai", 7)
        .await
        .unwrap()
        .unwrap();
    assert!(pending.has(crate::progress::MAIN));
    assert!(!pending.has(crate::progress::CONFIG));
    assert_eq!(pending.recipe_writes_started, Some(true));
    if matches!(case, RecipeRestart::Legacy) {
        // Recreate the previous binary's record without a write checkpoint.
        let mut legacy = pending;
        legacy.recipe_writes_started = None;
        crate::progress::put_for_test(&b, "hgl-ai", 7, &legacy)
            .await
            .unwrap();
    }

    let b = bus(&h).await;
    let mut builder = old_builder();
    b.builder_put(&builder).await.unwrap();
    let blocked = land::land(&gh, &s, &b, "hgl-ai", 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(
        blocked.outcome.kind(),
        crate::gate::Kind::Partial,
        "{}",
        blocked.outcome.line
    );
    assert!(blocked.outcome.line.contains("cannot defer recipe.beta"));
    let record = crate::progress::read(&b, "hgl-ai", 7)
        .await
        .unwrap()
        .unwrap();
    assert!(!record.has(crate::progress::CONFIG));
    assert_eq!(
        b.build_get("recipe.beta").await.unwrap().unwrap().revision,
        before_retry.revision
    );
    assert!(landed_notes(&b).await.is_empty());
    assert_eq!(posts(&gh, "issues/7/comments"), 0);

    builder.running_version = "2026.12.9".into();
    b.builder_put(&builder).await.unwrap();
    let resumed = land::land(&gh, &s, &b, "hgl-ai", 7, HEAD, &opts)
        .await
        .unwrap();
    assert!(resumed.outcome.is_landed(), "{}", resumed.outcome.line);
    assert_eq!(
        b.build_get("recipe.alpha").await.unwrap().unwrap().revision,
        alpha.revision
    );
    let active = b.build_get("recipe.beta").await.unwrap().unwrap();
    assert_eq!(active.value, beta.as_bytes());
    for (name, rev) in [("alpha", alpha.revision), ("beta", active.revision)] {
        assert!(
            resumed
                .after
                .contains(&format!("Imported recipe.{name} revision {rev}."))
        );
    }
    assert_eq!(posts(&gh, "issues/7/comments"), 1);
}

#[tokio::test]
async fn landing_bounds_the_entire_deferral_report_before_saving_notifications() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = (0..260).map(|i| format!("target-{i}")).collect();
    s.pins.clear();
    // Enough refusals to reach the individual 2 KiB limit for every recipe.
    for i in 0..32 {
        let mut builder = old_builder();
        builder.label = format!("builder-{i}");
        b.builder_put(&builder).await.unwrap();
    }
    let gh = entry_reads_gh(0, |g| {
        let mut g = g.on(
            &format!("git/commits/{MERGE}"),
            &serde_json::json!({"parents": [{"sha": "a".repeat(40)}]}).to_string(),
        );
        for repo in &s.repos {
            let text = format!(
                "{}parallel_safe = true\n",
                LAND_RECIPE.replace("alpha", repo)
            );
            for sha in [MERGE, LAND_MAIN] {
                g = g.on(
                    &format!("contents/recipes/{repo}.toml?ref={sha}"),
                    &config_file('b', &text),
                );
            }
        }
        g
    });
    let opts = land::LandOpts {
        seats: vec![Seat::new("w1").unwrap()],
        ..Default::default()
    };
    b.state_put("test.fault.notes-done", "stop").await.unwrap();
    let stopped = land::land(&gh, &s, &b, "hgl-ai", 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(stopped.outcome.kind(), crate::gate::Kind::Partial);
    let record = crate::progress::read(&b, "hgl-ai", 7)
        .await
        .unwrap()
        .unwrap();
    assert!(record.deferred_recipes.is_empty());
    let body = record.landed_body.unwrap();
    assert!(body.len() < 64 * 1024);
    assert_eq!(
        body.lines()
            .filter(|l| l.starts_with("Recipe recipe."))
            .count(),
        260
    );
    assert!(body.contains("cannot read fields step.parallel_safe"));
    let notes = landed_notes(&b).await;
    assert!(!notes.is_empty());
    b.state_del("test.fault.notes-done").await.unwrap();
    let resumed = land::land(&gh, &s, &b, "hgl-ai", 7, HEAD, &opts)
        .await
        .unwrap();
    assert!(resumed.outcome.is_landed(), "{}", resumed.outcome.line);
    assert_eq!(landed_notes(&b).await, notes);
    assert_eq!(posts(&gh, "issues/7/comments"), 1);
    assert!(
        gh.sent_bodies("issues/7/comments")
            .iter()
            .any(|text| text.contains("Recipe recipe.target-259 not activated"))
    );
}

#[tokio::test]
async fn landing_recipe_failures_hide_source_and_github_diagnostics() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins.clear();
    let parent = "a".repeat(40);
    let gh = FakeGh::default()
        .on("issues/7/comments", "[]")
        .on("pulls/7", &fixture("pr-merged.json"))
        .push_fail_once(CONFIG_MAIN_REQUEST, "gh: secret-in-error\x1b[0m (HTTP 500)")
        .on(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha": MERGE}}).to_string(),
        )
        .on(
            &format!("git/commits/{MERGE}"),
            &serde_json::json!({"parents": [{"sha": parent}]}).to_string(),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={MERGE}"),
            &config_file('b', "repo = 'secret-in-toml'\n[[step"),
        );
    for expected in [
        "could not read bounded GitHub response",
        "invalid landed build recipe",
    ] {
        let result = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &Default::default())
            .await
            .unwrap();
        assert_eq!(result.outcome.kind(), crate::gate::Kind::Partial);
        assert!(
            result.outcome.line.contains(expected),
            "{}",
            result.outcome.line
        );
        assert!(!result.outcome.line.contains("secret-"));
        assert!(!result.outcome.line.contains('\x1b'));
        assert!(b.build_get("recipe.alpha").await.unwrap().is_none());
        assert!(landed_notes(&b).await.is_empty());
    }
}

#[tokio::test]
async fn split_pr_landing_tier_uses_registered_task_and_closes() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    register_pr_author(&b, "hgl-ai").await;
    let mut tree = b.trees().await.unwrap().pop().unwrap();
    b.tree_del(&tree.key()).await.unwrap();
    tree.task.issue = 53;
    tree.branch = Some("codex/980-format-patterns".into());
    b.tree_put(&tree).await.unwrap();

    let s = settings();
    let main = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
    let raw = tiered_pr(&s, HEAD, main, &["tier-1"]);
    let pr = crate::gate::Pr::from_rest(&raw).unwrap();
    let full = s.full("hgl-ai");
    let issue = |number, label| {
        serde_json::json!({"number":number,"labels":[{"name":label}],"repository_url":format!("https://api.github.com/repos/{full}")}).to_string()
    };
    let gh = FakeGh::default()
        .on("pulls/7", &raw.to_string())
        .on("/events?per_page=100", "[]")
        .on("closingIssuesReferences", r#"{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#)
        .on("issues/53", &issue(53, "risk-high"))
        .on("issues/54", &issue(54, "bug"))
        .on("issues/980", &issue(980, "bug"))
        .on(&format!("compare/{main}...{HEAD}?per_page=1"), r#"{"files":[{"filename":"src/lib.rs","status":"modified","additions":1,"deletions":0}]}"#);
    assert_eq!(
        crate::tier::for_landing(&gh, &s, "hgl-ai", &pr, main, Some(&b), None)
            .await
            .unwrap(),
        crate::tier::LandingTier::TooLow {
            label: 1,
            minimum: 3
        }
    );
    assert_eq!(
        crate::tier::for_landing(&gh, &s, "hgl-ai", &pr, main, Some(&b), Some(54))
            .await
            .unwrap(),
        crate::tier::LandingTier::Labeled(1)
    );
    assert!(gh.calls().iter().all(|call| !call.contains("issues/980")));
}

pub(super) async fn clean_gate_receipt(
    bus: &Bus,
    s: &crate::Settings,
    repo: &str,
    head: &str,
    main: &str,
) {
    register_pr_author(bus, repo).await;
    crate::authors::record(bus, repo, 980, [980], [hgl_ai_proto::Family::Kimi])
        .await
        .unwrap();
    crate::authors::record(bus, repo, 7, [980], [hgl_ai_proto::Family::Kimi])
        .await
        .unwrap();
    let mut receipt = crate::state::parse_receipt(&fixture("receipt.json")).unwrap();
    receipt.repo = repo.into();
    receipt.head = head.into();
    receipt.main = main.into();
    let mut note = Note::new(
        receipt.reviewer.clone(),
        s.controller.clone(),
        Kind::Receipt,
        serde_json::to_string(&receipt).unwrap(),
    );
    note.repo = Some(repo.into());
    note.issue = receipt.pr;
    note.head = Some(head.into());
    bus.send(&note).await.unwrap();
}

#[tokio::test]
async fn both_landing_commands_merge_tier_one_with_a_receipt_and_no_bot() {
    let repo = "hgl-ai";
    let main = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
    let mut s = settings();
    s.repos = vec![repo.into()];
    s.pins.clear();
    let gate = s.gates.get_mut(repo).unwrap();
    gate.checks = vec!["lint".into()];
    gate.verdicts.clear();
    // GitHub may still report the previous base SHA after another PR lands.
    let pr = tiered_pr(&s, HEAD, &"b".repeat(40), &["tier-1"]).to_string();
    let o = land::LandOpts {
        timeout: Duration::ZERO,
        comment: false,
        notify: false,
        ..land::LandOpts::default()
    };
    for full_landing in [false, true] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        clean_gate_receipt(&b, &s, repo, HEAD, main).await;
        let now = hgl_ai_proto::utc_now_stamp();
        b.state_put(
            state::KEY_PRS,
            &format!("# read {now}\n{repo}\t7\t{HEAD}\topen\tlimit\t1\tpass\t{now}"),
        )
        .await
        .unwrap();
        let gh = FakeGh::default()
            .approved_landing(&s.full(repo), HEAD, main, &pr)
            .on(
                &format!("git/commits/{TEST_MERGE}"),
                &serde_json::json!({"parents":[{"sha":main},{"sha":HEAD}]}).to_string(),
            )
            .on("pulls/7/merge-async", MERGED_ASYNC)
            .on("pulls/7/files", &fixture("pr-files.json"))
            .on("Accept: application/vnd.github.v3.diff", &fixture("pr.diff"))
            .on("issues/7/comments", "[]")
            .on("/events?per_page=100", "[]")
            .on("issues/7", &format!(r#"{{"number":7,"labels":[],"pull_request":{{}},"repository_url":"https://api.github.com/repos/{}"}}"#, s.full(repo)))
            .on("issues/980", &format!(r#"{{"number":980,"labels":[],"repository_url":"https://api.github.com/repos/{}"}}"#, s.full(repo)))
            .on("closingIssuesReferences", r#"{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#)
            .on("reviewThreads", r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#)
            .on(&format!("compare/{main}...{HEAD}?per_page=1"), r#"{"files":[{"filename":"docs/help.md","status":"modified","additions":1,"deletions":0}]}"#)
            .on("compare/", r#"{"ahead_by":0}"#)
            .once("check-runs", r#"{"total_count":0,"check_runs":[]}"#)
            .on("check-runs", &serde_json::json!({"total_count":1,"check_runs":[{"id":1,"head_sha":HEAD,"name":"lint","status":"completed","conclusion":"success"}]}).to_string())
            .on("/status?per_page", r#"{"total_count":0,"statuses":[]}"#)
            .on("git/ref/heads/main", &format!(r#"{{"object":{{"sha":"{main}"}}}}"#));
        // Each tier assessment reads the PR twice, in addition to the landing entry reads.
        let open_reads = if full_landing { 9 } else { 8 };
        let gh = (0..open_reads)
            .fold(gh, |gh, _| gh.once("pulls/7", &pr))
            .on("pulls/7", &fixture("pr-merged.json"));
        let waiting = land::plan(&gh, &s, Some(&b), repo, 7, HEAD, &o)
            .await
            .unwrap();
        assert_eq!(
            waiting.outcome.kind(),
            crate::gate::Kind::Wait,
            "{}",
            waiting.outcome.line
        );
        assert!(
            waiting
                .outcome
                .line
                .contains("required-checks-missing: lint")
        );
        let landed = if full_landing {
            land::land(&gh, &s, &b, repo, 7, HEAD, &o).await
        } else {
            land::merge_once(&gh, &s, &b, repo, 7, HEAD, &o).await
        }
        .unwrap();
        assert_eq!(
            landed.outcome.kind(),
            crate::gate::Kind::Merged,
            "{}",
            landed.outcome.line
        );
        assert_eq!(posts(&gh, "pulls/7/merge-async"), 1);
        let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
        assert_eq!(crate::progress::log_merges_of(&log, repo, 7), [MERGE]);
    }
}

#[tokio::test]
async fn delegated_bump_landing_requires_the_recorded_exact_head() {
    use serde_json::json;

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let repo = "hgl-ai";
    let main = LAND_MAIN;
    let mut s = settings();
    s.pins.clear();
    let gate = s.gates.get_mut(repo).unwrap();
    gate.checks = vec!["lint".into()];
    gate.verdicts.clear();
    assert!(s.gate_rules(repo).receipt);

    let mut pr = tiered_pr(&s, HEAD, main, &["tier-1"]);
    let branch = format!("release-bump/{repo}/1.2.4/{main}");
    pr["head"]["ref"] = json!(branch);
    let pr = pr.to_string();
    let config = "[[release]]\n[release.version]\nscheme='semver'\ntag='v{version}'\nsources=[{kind='file',path='docs/version.txt'}]\n[release.trigger]\nkind='tag'\ntimeout='1m'";
    let tree = |sha| {
        json!({"truncated":false,"tree":[{"path":"docs/version.txt","type":"blob","mode":"100644","sha":sha}]})
            .to_string()
    };
    let fake = |gh: FakeGh, merge: bool| {
        let gh = gh.approved_landing(&s.full(repo), HEAD, main, &pr)
            .on("pulls/7/merge-async", MERGED_ASYNC)
            .on("pulls/7/files", &fixture("pr-files.json"))
            .on("Accept: application/vnd.github.v3.diff", &fixture("pr.diff"))
            .on("issues/7/comments", "[]")
            .on("/events?per_page=100", "[]")
            .on("closingIssuesReferences", r#"{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#)
            .on("reviewThreads", r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#)
            .on("git/ref/heads/main", &json!({"object":{"sha":main}}).to_string())
            .on(&format!("contents/release.toml?ref={main}"), &config_file('a', config))
            .on(&format!("git/trees/{main}"), &tree(main))
            .on(&format!("git/trees/{HEAD}"), &tree(HEAD))
            .on(&format!("contents/docs/version.txt?ref={main}"), &config_file('b', "1.2.3"))
            .on(&format!("contents/docs/version.txt?ref={HEAD}"), &config_file('c', "1.2.4"))
            .on(&format!("compare/{main}...{HEAD}?per_page=1"), r#"{"files":[{"filename":"docs/version.txt","status":"modified","additions":1,"deletions":1}]}"#)
            .on("compare/", r#"{"ahead_by":0}"#)
            .on("check-runs", &serde_json::json!({"total_count":1,"check_runs":[{"id":1,"head_sha":HEAD,"name":"lint","status":"completed","conclusion":"success"}]}).to_string())
            .on("/status?per_page", r#"{"total_count":0,"statuses":[]}"#);
        if merge {
            // Two entry reads and two tier assessments, with two reads each.
            (0..6)
                .fold(gh, |gh, _| gh.once("pulls/7", &pr))
                .on("pulls/7", &fixture("pr-merged.json"))
        } else {
            gh.on("pulls/7", &pr)
        }
    };
    let opts = land::LandOpts {
        gate: crate::gate::Opts {
            pinned_main: Some(main.as_bytes().try_into().unwrap()),
            no_update: true,
            ..Default::default()
        },
        lock_wait: Duration::ZERO,
        comment: false,
        notify: false,
        ..Default::default()
    };
    let gh = fake(FakeGh::default(), false);
    let save_intent = async |head: &str| {
        let intent =
            json!({"name":repo,"base":main,"next":"1.2.4","head":head,"pr":7,"done":false});
        b.build_put("bump.hgl-ai", &serde_json::to_vec(&intent).unwrap())
            .await
            .unwrap();
    };
    // An ordinary PR on the reserved branch still needs its own receipt. So does a
    // new head of a recorded PR.
    for recorded_head in [None, Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")] {
        if let Some(head) = recorded_head {
            save_intent(head).await;
        }
        let stopped = land::land(&gh, &s, &b, repo, 7, HEAD, &opts).await.unwrap();
        assert_eq!(stopped.outcome.kind(), crate::gate::Kind::Blocked);
        assert!(stopped.outcome.line.contains(crate::authors::TASK_UNKNOWN));
        assert_eq!(posts(&gh, "pulls/7/merge-async"), 0);
    }

    save_intent(HEAD).await;
    let missing_check = fake(
        FakeGh::default().on("check-runs", r#"{"total_count":0,"check_runs":[]}"#),
        false,
    );
    let waiting = land::land(&missing_check, &s, &b, repo, 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(
        waiting.outcome.kind(),
        crate::gate::Kind::Wait,
        "{}",
        waiting.outcome.line
    );
    assert!(
        waiting
            .outcome
            .line
            .contains("required-checks-missing: lint")
    );
    assert_eq!(posts(&missing_check, "pulls/7/merge-async"), 0);

    let gh = fake(FakeGh::default(), true);
    let landed = land::land(&gh, &s, &b, repo, 7, HEAD, &opts).await.unwrap();
    assert_eq!(
        landed.outcome.kind(),
        crate::gate::Kind::Merged,
        "{}",
        landed.outcome.line
    );
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1);
}

#[tokio::test]
async fn a_landing_is_recorded() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let sub = "{\"type\":\"submodule\",\"sha\":\"5555555555555555555555555555555555555555\"}";
    let gh = FakeGh::default()
        .on(
            "git/ref/heads/main",
            "{\"object\":{\"sha\":\"cccccccccccccccccccccccccccccccccccccccc\"}}",
        )
        .on("contents/", sub);
    let merge = "01e99ea5e46457bac035ca8a2699b6b6575b32ed";
    land::record(&gh, &s, &b, "alpha", 7, merge, None)
        .await
        .unwrap();
    land::record(&gh, &s, &b, "alpha", 8, merge, None)
        .await
        .unwrap();
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[1].ends_with(&format!(" alpha #8 {merge}")), "{log}");
    let main = b.state_get(state::KEY_MAIN).await.unwrap().unwrap().value;
    assert!(main.starts_with("updated "), "{main}");
    assert!(main.contains("alpha main cccccccccccccccccccccccccccccccccccccccc\n"));
    assert!(main.contains("hgl-project pins hgl_spec 5555555555555555555555555555555555555555\n"));
}

#[tokio::test]
async fn delegated_landing_uses_advisory_gate_when_the_table_reports_failed_checks() {
    use crate::gate::{Kind, Opts};
    use hgl_ai_config::github::HostedChecks;

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let repo = "alpha";
    let mut s = settings();
    s.repos = vec![repo.into()];
    s.pins.clear();
    s.gates.entry(repo.into()).or_default().verdicts = vec!["linux".into()];
    let (_, rev) = hgl_ai_build::store::recipe_put(&b, LAND_RECIPE, None)
        .await
        .unwrap();
    let key = hgl_ai_proto::build::verdict_key(repo, 7, "linux", HEAD, LAND_MAIN, rev);
    let now = hgl_ai_proto::utc_now_stamp();
    b.state_put(
        state::KEY_PRS,
        &format!("# read {now}\n{repo}\t7\t{HEAD}\topen\tclean\t0\tfail\t{now}"),
    )
    .await
    .unwrap();
    let opts = land::LandOpts {
        gate: Opts {
            pinned_main: Some(LAND_MAIN.as_bytes().try_into().unwrap()),
            ..Opts::default()
        },
        ..land::LandOpts::default()
    };
    let gh = || {
        let gh = landing_gh(|gh| gh);
        put_first(
            &gh,
            FakeGh::default().on(
                &format!("commits/{HEAD}/check-runs"),
                &serde_json::json!({"total_count":1,"check_runs":[{"id":82,"head_sha":HEAD,"name":"images","status":"completed","conclusion":"failure"}]}).to_string(),
            ),
        );
        gh
    };

    b.verdict_put(&key, &format!("{HEAD} {LAND_MAIN} pass"))
        .await
        .unwrap();
    let strict = gh();
    let wait = land::land(&strict, &s, &b, repo, 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(wait.outcome.kind(), Kind::Wait);
    assert!(
        wait.outcome
            .line
            .contains("the table reports a check failed")
    );
    assert_eq!(posts(&strict, "merge-async"), 0);

    s.gates.get_mut(repo).unwrap().hosted = HostedChecks::Advisory;
    let mut no_verdicts = s.clone();
    no_verdicts.gates.get_mut(repo).unwrap().verdicts.clear();
    let no_verdicts_gh = gh();
    let wait = land::land(&no_verdicts_gh, &no_verdicts, &b, repo, 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(wait.outcome.kind(), Kind::Wait);
    assert!(
        wait.outcome
            .line
            .contains("the table reports a check failed")
    );
    assert_eq!(posts(&no_verdicts_gh, "merge-async"), 0);

    b.verdict_put(&key, &format!("{HEAD} {} pass", "a".repeat(40)))
        .await
        .unwrap();
    let stale = gh();
    let wait = land::land(&stale, &s, &b, repo, 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(wait.outcome.kind(), Kind::Wait);
    assert!(wait.outcome.line.contains("no-local-build-verdict (linux)"));
    assert_eq!(posts(&stale, "merge-async"), 0);

    b.verdict_put(&key, &format!("{HEAD} {LAND_MAIN} pass"))
        .await
        .unwrap();
    let advisory = gh();
    let landed = land::land(&advisory, &s, &b, repo, 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(
        landed.outcome.kind(),
        Kind::Merged,
        "{}",
        landed.outcome.line
    );
    assert!(landed.outcome.line.contains("hosted checks advisory"));
    assert!(landed.outcome.line.contains("`images` (`failure`)"));
    assert_eq!(posts(&advisory, "merge-async"), 1);
    assert!(
        advisory
            .sent_bodies("issues/7/comments")
            .iter()
            .any(|body| body.contains("hosted checks advisory"))
    );
}

#[tokio::test]
async fn advisory_hosted_checks_are_reported_after_an_interrupted_landing() {
    use hgl_ai_config::github::HostedChecks;
    use serde_json::json;

    let Some(h) = hub() else { return };
    let (b, other) = (bus(&h).await, bus(&h).await);
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins.clear();
    let gate = s.gates.entry("alpha".into()).or_default();
    gate.verdicts = vec!["linux".into()];
    gate.hosted = HostedChecks::Advisory;
    let opts = land::LandOpts::default();
    let pr = crate::testutil::json("pr-open.json");
    let main = pr["base"]["sha"].as_str().unwrap();
    let (_, rev) = hgl_ai_build::store::recipe_put(&b, &GATE_RECIPE.replace("demo", "alpha"), None)
        .await
        .unwrap();
    let key = hgl_ai_proto::build::verdict_key("alpha", 7, "linux", HEAD, main, rev);

    let hosted = || {
        let gh = entry_reads_gh(1, |gh| gh);
        let name = format!("@someone`\nghp_{}", "x".repeat(240));
        let checks = json!({"total_count": 2, "check_runs": [
            {"id": 82, "head_sha": HEAD, "name": "images (linux/amd64)", "status": "completed", "conclusion": "failure"},
            {"id": 83, "head_sha": HEAD, "name": name, "status": "queued", "html_url": "https://untrusted.invalid/private"}
        ]});
        put_first(
            &gh,
            FakeGh::default().on(&format!("commits/{HEAD}/check-runs"), &checks.to_string()),
        );
        let statuses = json!({"total_count": 1, "sha": HEAD, "statuses": [{"id": 84, "context": "docs", "state": "pending"}]});
        put_first(
            &gh,
            FakeGh::default().on(&format!("commits/{HEAD}/status?"), &statuses.to_string()),
        );
        gh
    };
    let planned = async |s: &crate::Settings| {
        land::plan(&hosted(), s, Some(&b), "alpha", 7, HEAD, &opts)
            .await
            .unwrap()
            .outcome
    };
    b.verdict_put(&key, &format!("{HEAD} {} pass", "a".repeat(40)))
        .await
        .unwrap();
    let held = crate::lock::LandLock::acquire(&other, "alpha", "another landing", Duration::ZERO)
        .await
        .unwrap();
    let epoch = crate::lock::epoch_key("alpha");
    let before = b.state_get(&epoch).await.unwrap().unwrap().revision;
    let missing = planned(&s).await;
    assert!(
        missing
            .line
            .contains(&format!("would request a build of {HEAD} on linux"))
    );
    assert_eq!(b.state_get(&epoch).await.unwrap().unwrap().revision, before);
    assert!(b.state_keys("gate.build.").await.unwrap().is_empty());
    assert!(b.build_keys("run.").await.unwrap().is_empty());
    held.release().await;
    assert_eq!(missing.kind(), crate::gate::Kind::Wait, "{}", missing.line);
    assert!(missing.line.contains("no-local-build-verdict (linux)"));
    b.verdict_put(&key, &format!("{HEAD} {main} pass"))
        .await
        .unwrap();
    s.gates.get_mut("alpha").unwrap().hosted = HostedChecks::Required;
    let required = planned(&s).await;
    assert_eq!(
        required.kind(),
        crate::gate::Kind::Blocked,
        "{}",
        required.line
    );
    s.gates.get_mut("alpha").unwrap().hosted = HostedChecks::Advisory;
    let advisory = planned(&s).await;
    assert_eq!(
        advisory.kind(),
        crate::gate::Kind::WouldMerge,
        "{}",
        advisory.line
    );
    let report = format!(
        "`images (linux/amd64)` (`failure`) <https://github.com/{}/runs/82>",
        s.full("alpha")
    );
    assert!(advisory.line.contains(&report), "{}", advisory.line);
    assert!(advisory.line.contains("`queued`"));
    assert!(advisory.line.contains(&format!(
        "`docs` (`pending`) <https://github.com/{}/commit/{HEAD}>",
        s.full("alpha")
    )));
    assert!(advisory.line.contains(r"\u{60}\n[redacted]"));
    for unsafe_text in ["ghp_", "untrusted.invalid", "\n"] {
        assert!(!advisory.line.contains(unsafe_text));
    }

    let gh = hosted();
    store::put_latest(&b, "test.fault.merged", "1")
        .await
        .unwrap();
    let stopped = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(
        stopped.outcome.kind(),
        crate::gate::Kind::Partial,
        "{}",
        stopped.outcome.line
    );
    assert!(landed_notes(&b).await.is_empty());
    b.state_del("test.fault.merged").await.unwrap();

    let mut merged = crate::testutil::json("pr-merged.json");
    merged["title"] = format!("Title\nghp_{}", "y".repeat(36)).into();
    put_first(&gh, FakeGh::default().on("pulls/7", &merged.to_string()));

    let (first, second) = tokio::join!(
        land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts),
        land::merge_once(&gh, &s, &other, "alpha", 7, HEAD, &opts),
    );
    let outcomes = [first.unwrap().outcome, second.unwrap().outcome];
    for kind in [crate::gate::Kind::Resumed, crate::gate::Kind::AlreadyMerged] {
        assert_eq!(
            outcomes.iter().filter(|o| o.kind() == kind).count(),
            1,
            "{outcomes:?}"
        );
    }
    assert_eq!(posts(&gh, "merge-async"), 1);
    assert_eq!(posts(&gh, "issues/7/comments"), 1);
    let notes = b
        .read_notes(
            &[Seat::new("w1").unwrap(), Seat::broadcast()],
            1,
            100,
            Duration::ZERO,
        )
        .await
        .unwrap();
    let landed: Vec<_> = notes
        .iter()
        .filter(|n| n.note.kind == Kind::Landed)
        .collect();
    assert_eq!(landed.len(), 3);
    assert!(landed.iter().all(|n| n.note.body.contains(&report)));
    assert!(
        landed
            .iter()
            .all(|n| n.note.body.contains("Title [redacted]"))
    );
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1);
}

#[tokio::test]
async fn review_record_survives_a_landing_retry() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins.clear();
    let at = chrono::Utc::now() + chrono::Duration::minutes(1);
    let mut pr: serde_json::Value = serde_json::from_str(&fixture("pr-merged.json")).unwrap();
    pr["merged_at"] = serde_json::json!(at.to_rfc3339());
    pr["labels"] = serde_json::json!([{"name":"tier-2"}]);

    let mut receipt: hgl_ai_proto::ReviewReceipt =
        serde_json::from_str(&fixture("receipt.json")).unwrap();
    receipt.head = "a".repeat(40); // A turn on an earlier revision still belongs to this PR.
    let mut note = Note::new(
        receipt.reviewer.clone(),
        s.controller.clone(),
        Kind::Receipt,
        serde_json::to_string(&receipt).unwrap(),
    );
    note.repo = Some("alpha".into());
    note.issue = 7;
    note.head = Some(receipt.head.clone());
    b.send(&note).await.unwrap();
    note.recipient = s.coord_seat.clone();
    b.send(&note).await.unwrap();
    note.sender = Seat::new("foreign").unwrap();
    b.send(&note).await.unwrap();

    let mut comments: Vec<serde_json::Value> =
        serde_json::from_str(&fixture("comments-clean.json")).unwrap();
    comments.push(serde_json::json!({
        "user":{"login":"octo"}, "created_at": (at - chrono::Duration::minutes(2)).to_rfc3339(),
        "body": format!("[codex] Ready: alpha#7 at {HEAD}")
    }));
    comments.push(serde_json::json!({
        "user":{"login":"octo"}, "created_at": (at - chrono::Duration::minutes(1)).to_rfc3339(),
        "body": "[claude] Sent back: two findings"
    }));
    let gh = FakeGh::default()
        .on("pulls/7/reviews", "[]")
        .on("pulls/7", &pr.to_string())
        .on(
            "issues/7/comments",
            &serde_json::to_string(&comments).unwrap(),
        )
        .fail("git/ref/heads/main", "gh: Server Error (HTTP 502)");
    let opts = land::LandOpts {
        comment: false,
        notify: false,
        sync_pins: false,
        ..Default::default()
    };
    let failed_read = FakeGh::default()
        .on("pulls/7/reviews", "[]")
        .on("pulls/7", &pr.to_string())
        .fail(
            "issues/7/comments",
            "secret-in-untrusted-github-diagnostic\nforged row",
        );
    let mut intent = crate::progress::Progress::intent(HEAD);
    intent.same_patch = true;
    crate::progress::put_for_test(&b, "alpha", 7, &intent)
        .await
        .unwrap();
    let stopped = land::land(&failed_read, &s, &b, "alpha", 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(stopped.outcome.kind(), crate::gate::Kind::Partial);
    assert!(stopped.outcome.line.contains("could not read PR comments"));
    assert!(!stopped.outcome.line.contains("secret-in-untrusted"));
    assert!(b.state_get(state::KEY_LANDED).await.unwrap().is_none());

    let partial = land::land(&gh, &s, &b, "alpha", 7, HEAD, &opts)
        .await
        .unwrap();
    assert_eq!(partial.outcome.kind(), crate::gate::Kind::Partial);
    let before = b.state_get(state::KEY_LANDED).await.unwrap().unwrap();
    let (_, record) = before.value.split_once('\t').unwrap();
    let record: serde_json::Value = serde_json::from_str(record).unwrap();
    assert_eq!(
        record,
        serde_json::json!({
            "tier": 2, "carried": "same-patch", "batch": null, "rounds": 1, "reviewer_turns": 1,
            "bot_rounds": 1, "ready_to_landed": 120, "dropped": false
        })
    );

    // Simulate losing the writer between appending the line and marking the step done.
    let mut progress = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .unwrap();
    progress.done.clear();
    crate::progress::put_for_test(&b, "alpha", 7, &progress)
        .await
        .unwrap();

    let retry = FakeGh::default().on("pulls/7", &pr.to_string()).on(
        "git/ref/heads/main",
        &format!(r#"{{"object":{{"sha":"{MERGE}"}}}}"#),
    );
    let landed = land::land(&retry, &s, &b, "alpha", 7, HEAD, &opts)
        .await
        .unwrap();
    assert!(landed.outcome.is_landed(), "{}", landed.outcome.line);
    let after = b.state_get(state::KEY_LANDED).await.unwrap().unwrap();
    assert_eq!(
        (before.revision, before.value),
        (after.revision, after.value)
    );
}

#[tokio::test]
async fn review_status_reports_each_window_once_across_writers() {
    use crate::review_record::{ReviewRecord, post_status};

    let Some(h) = hub() else { return };
    let (a, b) = (bus(&h).await, bus(&h).await);
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    // GitHub's merge times can be ahead of the hub's status-event timestamps.
    let stamp = hgl_ai_proto::utc_stamp(chrono::Utc::now() + chrono::Duration::hours(1));
    let row = |pr| {
        ReviewRecord {
            tier: Some(2),
            batch: (pr == 1).then_some(1),
            dropped: pr == 2,
            rounds: (pr > 10) as usize,
            reviewer_turns: 2,
            ..Default::default()
        }
        .line(&stamp, "alpha", pr, MERGE)
    };
    let mut log = format!("{}\n", state::landed_line(&stamp, "alpha", 100, MERGE));
    for pr in 1..25 {
        log.push_str(&format!("{}\n", row(pr)));
    }
    store::put_latest(&a, state::KEY_LANDED, &log)
        .await
        .unwrap();
    post_status::<FakeGh>(&a, &s, &s.controller, "Before the threshold", || {
        panic!("GitHub read early")
    })
    .await
    .unwrap();
    log.push_str(&format!("{}\n", row(25)));
    store::put_latest(&a, state::KEY_LANDED, &log)
        .await
        .unwrap();

    let github = || {
        Some(FakeGh::default().on("issues?state=all&labels=escaped", &serde_json::json!([
        {"number":100, "user":{"login":"OCTO"}, "title":"An escape from #1", "body":"Records alpha#1 twice. Other: foreign/alpha#2."},
        {"number":101, "user":{"login":s.owner}, "title":"Revert", "body":format!("Reverts https://github.com/{}/alpha/pull/1", s.owner)},
        {"number":102, "user":{"login":"outside"}, "title":"Edited to name #1", "body":"[octo] Escape from #2"},
        {"number":103, "title":"Unknown author names #3"},
    ]).to_string()))
    };
    let (first, second) = tokio::join!(
        post_status(&a, &s, &s.controller, "First status", github),
        post_status(&b, &s, &s.controller, "Second status", github)
    );
    assert_ne!(first.unwrap(), second.unwrap());
    let author = Seat::new("w1").unwrap();
    let first = hgl_ai_owner::status_post(&b, &author, "Ordinary status")
        .await
        .unwrap();
    let second = hgl_ai_owner::status_post(&b, &author, "Ordinary status")
        .await
        .unwrap();
    assert_ne!(first, second);
    b.send(&Note::new(
        author,
        s.controller.clone(),
        Kind::Note,
        "waiting",
    ))
    .await
    .unwrap();
    crate::tasks::inbox_watch::check(&b, &s.controller, &s.coord_seat, Duration::ZERO)
        .await
        .unwrap();
    post_status::<FakeGh>(&a, &s, &s.controller, "Restarted", || {
        panic!("report already posted")
    })
    .await
    .unwrap();
    let statuses = hgl_ai_owner::statuses(&a, chrono::DateTime::UNIX_EPOCH, 10)
        .await
        .unwrap();
    assert_eq!(statuses.len(), 7);
    let reports: Vec<_> = statuses
        .iter()
        .filter(|(_, status)| status.body.contains("Median rounds"))
        .collect();
    assert_eq!(reports.len(), 1);
    assert!(
        reports[0]
            .1
            .body
            .contains("| 2 | 25 | 1 | 2.00 | 0.00 | 2 | 2 | 1/2 |"),
        "{}",
        reports[0].1.body
    );
    assert_eq!(
        reports[0].1.review_checkpoint,
        Some(hgl_ai_owner::ReviewCheckpoint {
            controller: s.controller.clone(),
            through: format!("alpha#25@{MERGE}"),
        })
    );
    for (_, status) in &statuses[..4] {
        assert_eq!(status.review_checkpoint, reports[0].1.review_checkpoint);
    }
}

#[tokio::test]
async fn split_pr_gate_and_landing_use_the_registered_task() {
    use hgl_ai_proto::{Family, ReviewReceipt};

    for (pr, branch, task, parent) in [
        (254, "codex/q241b-landing-fence", 254, Some(241)),
        (257, "codex/q241c-intent-table-on-the-fence", 257, Some(241)),
        (
            238,
            "codex/q231-automate-the-landing-train-in-gh-land",
            238,
            Some(231),
        ),
        (7, "codex/980-format-patterns", 980, None),
    ] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        register_pr_author(&b, "alpha").await;
        if let Some(parent) = parent {
            let mut author = b.trees().await.unwrap().pop().unwrap();
            b.tree_del(&author.key()).await.unwrap();
            author.task.issue = task;
            author.branch = Some(format!("codex/q{task}-title-derived"));
            b.tree_put(&author).await.unwrap();

            author.task.issue = parent;
            author.seat = Seat::new("w2").unwrap();
            author.branch = Some(branch.into());
            author.families = vec![Family::Claude];
            author.handoff_seq = Some(100);
            b.tree_put(&author).await.unwrap();
        }
        crate::authors::record(&b, "alpha", task, [task], [Family::Kimi])
            .await
            .unwrap();
        crate::authors::record(&b, "alpha", pr, [task], [Family::Kimi])
            .await
            .unwrap();

        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins.clear();
        let o = land::LandOpts::default();
        let fake = |open_reads| {
            let gh = entry_reads_gh(open_reads, |g| g);
            for (path, response, _) in gh.rules.lock().unwrap().iter_mut() {
                *path = path
                    .replace("pulls/7", &format!("pulls/{pr}"))
                    .replace("issues/7", &format!("issues/{pr}"));
                response.stdout = response
                    .stdout
                    .replace("\"number\": 7", &format!("\"number\": {pr}"))
                    .replace("codex/980-format-patterns", branch);
            }
            gh
        };
        let mut receipt: ReviewReceipt = serde_json::from_str(&fixture("receipt.json")).unwrap();
        receipt.pr = pr;
        receipt.family = Family::Gemini;
        let mut note = Note::new(
            receipt.reviewer.clone(),
            s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&receipt).unwrap(),
        );
        note.repo = Some("alpha".into());
        note.issue = pr;
        note.head = Some(HEAD.into());
        b.send(&note).await.unwrap();

        let plan = land::plan(&fake(1), &s, Some(&b), "alpha", pr, HEAD, &o)
            .await
            .unwrap();
        assert_eq!(
            plan.outcome.kind(),
            crate::gate::Kind::WouldMerge,
            "{}",
            plan.outcome.line
        );
        assert!(
            plan.after
                .iter()
                .any(|line| line.starts_with(&format!("would send landed for alpha-{task} ")))
        );

        let gh = fake(1);
        let run = land::merge_once(&gh, &s, &b, "alpha", pr, HEAD, &o)
            .await
            .unwrap();
        assert_eq!(
            run.outcome.kind(),
            crate::gate::Kind::Merged,
            "{}",
            run.outcome.line
        );
        assert!(
            crate::progress::landed(&b, "alpha", pr, Some(MERGE))
                .await
                .unwrap()
        );
        let mut expected = vec![("w1".into(), task), ("all".into(), task)];
        if task != pr {
            expected.push(("all".into(), pr));
        }
        assert_eq!(landed_notes(&b).await, expected);
        assert!(
            !run.after.iter().any(|line| line.ends_with("to w2")),
            "{:?}",
            run.after
        );
    }
}

#[tokio::test]
async fn delegated_land_and_merge_once_poll_an_accepted_merge() {
    let main = "0a".repeat(20);
    let pending = r#"{"status":"pending","details":{"uuid":"u-1"}}"#;
    let poll = "pulls/7/merge-async/u-1";
    for full_landing in [true, false] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        authored_and_reviewed(&b).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins.clear();
        let gh = if full_landing {
            landing_gh(|g| g)
        } else {
            merge_once_gh(|g| g)
        };
        put_first(&gh, FakeGh::default().on(poll, MERGED_ASYNC));
        put_first(&gh, FakeGh::default().once(poll, pending));
        put_first(&gh, FakeGh::default().once("merge-async --input", pending));
        let o = land::LandOpts {
            gate: crate::gate::Opts {
                pinned_main: Some(main.as_bytes().try_into().unwrap()),
                merge_until: Some(tokio::time::Instant::now() + Duration::from_secs(30)),
                ..Default::default()
            },
            timeout: Duration::ZERO,
            ..Default::default()
        };
        let landed = if full_landing {
            land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await
        } else {
            land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o).await
        }
        .unwrap();
        assert_eq!(gh.calls().iter().filter(|c| c.contains(poll)).count(), 2);
        assert_eq!(posts(&gh, "merge-async"), 1);
        assert_eq!(landed.outcome.merge_commit(), Some(MERGE));
        let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap();
        assert_eq!(
            crate::progress::log_merges_of(&log.value, "alpha", 7),
            [MERGE]
        );
        assert!(b.lock_get("lock.land.alpha").await.unwrap().is_none());
    }
}

/// An accepted `merge-async` still pending at the deadline (#21): not refused, the landing
/// record is kept and the lock released; a later run that finds the pull request merged
/// finishes the landing.
#[tokio::test]
async fn a_merge_still_pending_keeps_its_record() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let o = land::LandOpts {
        timeout: Duration::from_millis(50),
        ..land::LandOpts::default()
    };
    let pending =
        "{\"status\":\"pending\",\"details\":{\"uuid\":\"u-1\",\"merge_method\":\"merge\"}}";
    let gh = mergeable()
        .once("pulls/7/merge-async --input", pending)
        .on("merge-async/u-1", pending);
    // The rules above go first: `mergeable` answers the merge as done.
    gh.rules.lock().unwrap().rotate_right(2);
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Wait,
        "{}",
        l.outcome.line
    );
    assert!(
        l.outcome.line.contains("merge accepted, not done yet"),
        "{}",
        l.outcome.line
    );
    assert!(!l.outcome.line.contains("refused"), "{}", l.outcome.line);
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .expect("the record is kept");
    assert_eq!((rec.head.as_str(), rec.merge()), (HEAD, None));
    // The lock is free again.
    LandLock::acquire(&b, "alpha", "other", Duration::ZERO)
        .await
        .unwrap()
        .release()
        .await;
    // GitHub merged it meanwhile: the next run finishes the landing without merging again.
    let gh = merge_once_gh(|g| g);
    gh.rules
        .lock()
        .unwrap()
        .retain(|r| r.0 != "pulls/7" || !r.2);
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Resumed,
        "{}",
        l.outcome.line
    );
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 0);
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(
        crate::progress::read(&b, "alpha", 7)
            .await
            .unwrap()
            .is_none()
    );
}

/// Carbon's check 4 (hgl-ai#7): the read right after the merge fails (one HTTP 502):
/// `PARTIAL`, naming every step after the merge as not done, not a bare error. The retry
/// finds the pull request merged and finishes its landing (`landed.log`, `main`, the notes,
/// the comment) instead of reporting it merged with nothing recorded; a third run finds it
/// landed and does nothing.
#[tokio::test]
async fn a_landing_cut_off_after_the_merge_is_finished_by_its_retry() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let o = land::LandOpts::default();
    let gh = landing_gh(|g| g.push_fail_once("pulls/7", "gh: Server Error (HTTP 502)"));
    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(l.outcome.kind(), crate::gate::Kind::Partial);
    assert!(!l.outcome.satisfied(), "exit 3");
    assert!(
        l.outcome.line.starts_with(
            "alpha #7 is merged, but landed.log, main, repository configuration, the landed notes and the comment are not done ("
        ) && l.outcome.line.contains("HTTP 502")
            && l.outcome
                .line
                .ends_with("; run the same command again to finish PARTIAL"),
        "{}",
        l.outcome.line
    );
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1, "merged");
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((rec.head.as_str(), rec.merge()), (HEAD, None), "the intent");
    assert!(b.state_get(state::KEY_MAIN).await.unwrap().is_none());

    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Resumed,
        "{}",
        l.outcome.line
    );
    assert!(l.outcome.satisfied());
    // r6's finding 10 on #254: no pins, so the record went under the landing's own lock,
    // not under a second one taken for it.
    let epoch = b
        .state_get(&crate::lock::epoch_key("alpha"))
        .await
        .unwrap()
        .unwrap()
        .value;
    assert!(
        epoch.contains("(land alpha#7)") && !epoch.contains("finishing"),
        "{epoch}"
    );
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1, "not merged again");
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(
        log.split_once('\t')
            .unwrap()
            .0
            .ends_with(&format!("alpha #7 {MERGE}")),
        "{log}"
    );
    let main = b.state_get(state::KEY_MAIN).await.unwrap().unwrap().value;
    assert!(main.contains("alpha main 0a0a0a0a"), "{main}");
    assert_eq!(
        landed_notes(&b).await,
        [
            ("w1".to_string(), 980),
            ("all".into(), 980),
            ("all".into(), 7)
        ]
    );
    assert_eq!(posts(&gh, "issues/7/comments"), 1, "{:?}", l.after);
    assert!(
        crate::progress::read(&b, "alpha", 7)
            .await
            .unwrap()
            .is_none(),
        "done"
    );

    // Asked with an older head (the gate updated the branch before the merge): not
    // adopted (hgl-ai#123, confirm_merge). BLOCKED names the merged head, and asked with it
    // the landing is found finished, its line ending in its status word (r6 on #133).
    let older = "e".repeat(40);
    for again in [
        land::land(&gh, &s, &b, "alpha", 7, &older, &o)
            .await
            .unwrap(),
        land::merge_once(&gh, &s, &b, "alpha", 7, &older, &o)
            .await
            .unwrap(),
    ] {
        assert_eq!(
            again.outcome.kind(),
            crate::gate::Kind::Blocked,
            "{}",
            again.outcome.line
        );
        assert!(
            again
                .outcome
                .line
                .contains(&format!("merged at {} into main", crate::short(HEAD))),
            "{}",
            again.outcome.line
        );
    }
    let again = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(again.outcome.kind(), crate::gate::Kind::AlreadyMerged);
    assert_eq!(again.outcome.head(), HEAD);
    assert_eq!(again.outcome.merge_commit(), Some(MERGE));
    assert!(
        again.outcome.line.ends_with(" MERGED")
            && again
                .outcome
                .line
                .contains(&format!("at {}", crate::short(HEAD))),
        "{}",
        again.outcome.line
    );
    let again = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(again.outcome.kind(), crate::gate::Kind::AlreadyMerged);
    assert!(
        again.after[0].starts_with("landed earlier"),
        "{:?}",
        again.after
    );
    assert_eq!(posts(&gh, "issues/7/comments"), 1, "no second comment");
    assert_eq!(landed_notes(&b).await.len(), 3);
}

/// `main` cannot be read after the merge (HTTP 502, three times): `PARTIAL` rather than a
/// `main` without the repository, naming the steps left; the retry finishes from where it
/// stopped, without a second `landed.log` line.
#[tokio::test]
async fn a_landing_that_could_not_read_main_resumes_there() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let o = land::LandOpts::default();
    let main = "{\"object\":{\"sha\":\"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\"}}";
    let gh = landing_gh(|g| {
        // The gate's read of main answers; the three of the steps after the merge do not.
        g.once("git/ref/heads/main", main)
            .push_fail_once("git/ref/heads/main", "gh: Server Error (HTTP 502)")
            .push_fail_once("git/ref/heads/main", "gh: Server Error (HTTP 502)")
            .push_fail_once("git/ref/heads/main", "gh: Server Error (HTTP 502)")
    });
    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(l.outcome.kind(), crate::gate::Kind::Partial);
    assert_eq!(l.outcome.merge_commit(), Some(MERGE));
    assert!(
        l.outcome.line.starts_with(&format!(
            "alpha #7 is merged at {}, but main, repository configuration, the landed notes and the comment are not done (",
            &MERGE[..8]
        )) && l.outcome.line.contains("HTTP 502"),
        "{}",
        l.outcome.line
    );
    assert!(l.after.is_empty(), "{:?}", l.after);
    assert!(
        b.state_get(state::KEY_MAIN).await.unwrap().is_none(),
        "no partial main"
    );
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec.merge(), Some(MERGE));
    assert_eq!(rec.done, [crate::progress::LANDED_LOG]);
    assert!(landed_notes(&b).await.is_empty());

    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Resumed,
        "{}",
        l.outcome.line
    );
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(b.state_get(state::KEY_MAIN).await.unwrap().is_some());
    assert_eq!(landed_notes(&b).await.len(), 3);
    assert_eq!(posts(&gh, "issues/7/comments"), 1);
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1);
}

/// hgl-ai#7: the comment cannot be posted after the merge (one HTTP 502) under
/// `merge-if-clean`: `PARTIAL`, naming only the comment, with the lines of the steps done;
/// the record keeps them done. The same command posts the comment, and sends no note again.
#[tokio::test]
async fn a_landing_whose_comment_failed_is_partial_and_finished_by_its_retry() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let o = land::LandOpts::default();
    let gh = merge_once_gh(|g| {
        g.push_fail_once("issues/7/comments --input -", "gh: Server Error (HTTP 502)")
    });
    // Ahead of the rule that answers every comments call.
    {
        let mut rules = gh.rules.lock().unwrap();
        let i = rules
            .iter()
            .position(|r| r.0 == "issues/7/comments --input -")
            .unwrap();
        let r = rules.remove(i);
        rules.insert(0, r);
    }
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), crate::gate::Kind::Partial);
    assert!(!l.outcome.satisfied(), "exit 3");
    assert_eq!(l.outcome.merge_commit(), Some(MERGE));
    // r5's finding 1 on #252: the gate approved the head it merged; a step after the
    // merge failing keeps that.
    assert!(l.outcome.approved(), "{}", l.outcome.line);
    assert!(
        l.outcome.line.starts_with(&format!(
            "alpha #7 is merged at {}, but the comment is not done (",
            &MERGE[..8]
        )) && l.outcome.line.contains("HTTP 502"),
        "{}",
        l.outcome.line
    );
    assert!(
        l.after
            .iter()
            .any(|a| a.starts_with("sent landed for alpha-980 to w1")),
        "{:?}",
        l.after
    );
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .expect("the record is kept");
    assert_eq!(
        rec.done,
        [
            crate::progress::LANDED_LOG,
            crate::progress::MAIN,
            crate::progress::CONFIG,
            crate::progress::NOTES
        ]
    );
    assert_eq!(landed_notes(&b).await.len(), 3);
    assert_eq!(rec.task, Some(980));
    // The bridge can remove the task's tree as soon as it receives its landed note.
    let tree = b.trees().await.unwrap().pop().unwrap();
    b.tree_del(&tree.key()).await.unwrap();

    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Resumed,
        "{}",
        l.outcome.line
    );
    assert_eq!(l.after, ["commented on alpha#7"]);
    // A resume at entry is not the gate's: unapproved.
    assert!(!l.outcome.approved(), "{}", l.outcome.line);
    assert_eq!(
        posts(&gh, "issues/7/comments"),
        2,
        "the failed post and one more"
    );
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1, "not merged again");
    assert!(
        gh.sent_bodies("issues/7/comments")
            .last()
            .unwrap()
            .contains("Heads are in state/main.")
    );
    assert_eq!(landed_notes(&b).await.len(), 3, "no note sent again");
    assert!(
        crate::progress::read(&b, "alpha", 7)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn evaluate_carries_only_past_merges_without_unresolved_findings() {
    use crate::gate::{Kind as GateKind, Opts, evaluate};
    use hgl_ai_proto::{Family, Note, ReviewReceipt, Verdict};
    use serde_json::json;

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let repo = "hgl-ai";
    register_pr_author(&b, repo).await;
    crate::authors::record(&b, repo, 980, [980], [Family::Kimi])
        .await
        .unwrap();
    crate::authors::record(&b, repo, 7, [980], [Family::Kimi])
        .await
        .unwrap();

    let source = tempfile::tempdir().unwrap();
    let path = source.path();
    git(path, &["init", "--quiet", "--template=", "-b", "main"]);
    let commit = |file: &str| {
        std::fs::write(path.join(file), file).unwrap();
        git(path, &["add", file]);
        git(path, &["commit", "--quiet", "-m", file]);
        git(path, &["rev-parse", "HEAD"])
    };
    commit("base");
    commit("guide.md");
    git(path, &["switch", "-c", "pr"]);
    std::fs::write(path.join("guide.md"), "reviewed").unwrap();
    git(path, &["commit", "-am", "reviewed"]);
    let reviewed = git(path, &["rev-parse", "HEAD"]);
    git(path, &["switch", "main"]);
    std::fs::write(path.join("guide.md"), "main").unwrap();
    git(path, &["commit", "-am", "main change"]);
    git(path, &["switch", "pr"]);
    git(path, &["merge", "--no-ff", "--no-edit", "-Xours", "main"]);
    let update = |file: &str| {
        git(path, &["switch", "main"]);
        let main = commit(file);
        git(path, &["switch", "pr"]);
        git(path, &["merge", "--no-ff", "--no-edit", "main"]);
        (main, git(path, &["rev-parse", "HEAD"]))
    };
    let (_, middle) = update("main-first");
    let (main, head) = update("main-second");

    let mut s = settings();
    s.receipt_carry_url = path.to_str().unwrap().into();
    s.clone_url.clone_from(&s.receipt_carry_url);
    let gate = s.gates.entry(repo.into()).or_default();
    gate.checks = vec!["lint".into()];
    gate.verdicts.clear();
    let script = |head: &str, nodes: &[serde_json::Value]| {
        FakeGh::default()
        .on("reviewThreads", &json!({"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":nodes}}}}}).to_string())
        .on("pulls/7/files", &fixture("pr-files.json"))
        .on("Accept: application/vnd.github.v3.diff", &fixture("pr.diff"))
        .on("pulls?state=open", &json!([{"number": 7, "head": {"sha": head}}]).to_string())
        .on("pulls/7", &tiered_pr(&s, head, &main, &["tier-2"]).to_string())
        .on("git/ref/heads/main", &json!({"object": {"sha": main}}).to_string())
        .on(&format!("compare/{main}...{head}?per_page=1"), r#"{"files":[{"filename":"src/lib.rs","status":"modified","additions":1,"deletions":0}]}"#)
        .on("compare/", r#"{"ahead_by":0}"#)
        .on("closingIssuesReferences", r#"{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#)
        .on("/events?per_page=100", "[]")
        .on("issues/980", &json!({"number": 980, "labels": [], "repository_url": format!("https://api.github.com/repos/{}", s.full(repo))}).to_string())
        .on(
            "issues/7/comments",
            &fixture("comments-clean.json").replace(HEAD, head).replace(&HEAD[..10], &head[..10]),
        )
        .on(
            &format!("git/commits/{head}"),
            &json!({"parents": [{"sha": middle}, {"sha": main}]}).to_string(),
        )
        .on(
            &format!("commits/{head}/check-runs"),
            &serde_json::json!({"total_count":1,"check_runs":[{"id":1,"head_sha":head,"name":"lint","status":"completed","conclusion":"success"}]}).to_string(),
        )
        .on(&format!("commits/{head}/status?"), r#"{"total_count":0,"statuses":[]}"#)
    };
    let scripted_gate = |nodes: &[serde_json::Value]| script(&head, nodes);
    let gh = scripted_gate(&[]);
    let receipt: ReviewReceipt = serde_json::from_str(&fixture("receipt.json")).unwrap();
    let sent = std::sync::atomic::AtomicU64::new(0);
    let send = async |sha: &str, family: Family, verdict: Verdict| {
        let seq = sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut receipt = receipt.clone();
        receipt.repo = repo.into();
        receipt.head = sha.into();
        receipt.main.clone_from(&main);
        receipt.family = family;
        receipt.verdict = verdict;
        let mut note = Note::new(
            receipt.reviewer.clone(),
            s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&receipt).unwrap(),
        );
        note.repo = Some(repo.into());
        note.issue = 7;
        note.head = Some(sha.into());
        b.send_with_id(&note, &format!("landing-receipt-{seq}"))
            .await
            .unwrap();
    };
    let run = async |gh: &FakeGh| {
        let pr = crate::gate::fetch_pr(gh, &s, repo, 7).await.unwrap();
        evaluate(
            gh,
            &s,
            Some(&b),
            repo,
            7,
            &head,
            pr,
            &Opts::default(),
            false,
            None,
            None,
        )
        .await
        .unwrap()
    };
    send(&reviewed, Family::Claude, Verdict::Clean).await;
    assert!(
        crate::gate::has_carried_receipt(&gh, &s, &b, repo, 7, &head, &main)
            .await
            .unwrap()
    );
    // Both public landing entry points must reach the merge request using the carried
    // receipt; use separate hubs so their durable landing records cannot interfere.
    for use_land in [false, true] {
        let hub = hub().unwrap();
        let bus = bus(&hub).await;
        register_pr_author(&bus, repo).await;
        crate::authors::record(&bus, repo, 980, [980], [Family::Kimi])
            .await
            .unwrap();
        crate::authors::record(&bus, repo, 7, [980], [Family::Kimi])
            .await
            .unwrap();
        let mut carried = receipt.clone();
        carried.repo = repo.into();
        carried.head.clone_from(&reviewed);
        carried.main.clone_from(&main);
        carried.family = Family::Claude;
        carried.verdict = Verdict::Clean;
        let mut note = Note::new(
            carried.reviewer.clone(),
            s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&carried).unwrap(),
        );
        note.repo = Some(repo.into());
        note.issue = 7;
        note.head = Some(reviewed.clone());
        bus.send(&note).await.unwrap();
        let mut scripted = FakeGh::default()
            .approved_landing(&s.full(repo), &head, &main, &tiered_pr(&s, &head, &main, &["tier-2"]).to_string())
            .on("pulls/7/merge-async", MERGED_ASYNC)
            .on("pulls/7/files", &fixture("pr-files.json"))
            .on("Accept: application/vnd.github.v3.diff", &fixture("pr.diff"))
            .on("issues/7/comments", &fixture("comments-clean.json").replace(HEAD, &head).replace(&HEAD[..10], &head[..10]))
            .on(&format!("compare/{main}...{head}?per_page=1"), r#"{"files":[{"filename":"src/lib.rs","status":"modified","additions":1,"deletions":0}]}"#)
            .on("compare/", r#"{"ahead_by":0,"files":[]}"#)
            .on("closingIssuesReferences", r#"{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#)
            .on("/events?per_page=100", "[]")
            .on("issues/980", &json!({"number":980,"labels":[],"repository_url":format!("https://api.github.com/repos/{}",s.full(repo))}).to_string())
            .on("graphql", r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#)
            .on(&format!("git/commits/{head}"), &json!({"parents": [{"sha": middle}, {"sha": main}]}).to_string())
            .on("check-runs", &serde_json::json!({"total_count":1,"check_runs":[{"id":1,"head_sha":&head,"name":"lint","status":"completed","conclusion":"success"}]}).to_string())
            .on("/status?", r#"{"total_count":0,"statuses":[]}"#)
            .on("git/ref/heads/main", &json!({"object":{"sha":main}}).to_string());
        // The entry and pre-merge tier checks each read the PR twice.
        for _ in 0..if use_land { 6 } else { 5 } {
            scripted = scripted.once(
                "pulls/7",
                &tiered_pr(&s, &head, &main, &["tier-2"]).to_string(),
            );
        }
        scripted = scripted.on("pulls/7", &fixture("pr-merged.json").replace(HEAD, &head));
        let opts = land::LandOpts {
            timeout: Duration::from_secs(1),
            interval: Duration::from_millis(1),
            comment: false,
            notify: false,
            sync_pins: false,
            ..Default::default()
        };
        let result = if use_land {
            land::land(&scripted, &s, &bus, repo, 7, &head, &opts)
                .await
                .unwrap()
        } else {
            land::merge_once(&scripted, &s, &bus, repo, 7, &head, &opts)
                .await
                .unwrap()
        };
        assert!(
            scripted
                .calls()
                .iter()
                .any(|c| c.contains("merge-async --input")),
            "{}",
            result.outcome.line
        );
    }
    let o = run(&gh).await;
    assert_eq!(o.kind(), GateKind::WouldMerge, "{}", o.line);
    assert!(
        o.line.contains(&format!("receipt carried from {reviewed}")),
        "{}",
        o.line
    );

    let report = async |nodes: &[serde_json::Value]| {
        let scripted = scripted_gate(nodes);
        let forge = crate::forge::for_repo(&scripted, &s, repo).unwrap();
        Box::pin(crate::land::check::check(
            &forge,
            &s,
            &b,
            repo,
            7,
            Some(&head),
        ))
        .await
        .unwrap()
    };
    let checked = report(&[]).await;
    assert_eq!(
        checked.lines[1].status,
        crate::land::check::Status::Holds,
        "{}",
        checked.text()
    );
    assert!(
        checked.lines[1].record.contains(&reviewed),
        "{}",
        checked.text()
    );

    // Only the intermediate merge touched this global prefix.
    let mut global = s.clone();
    global.gates.get_mut(repo).unwrap().global_paths = vec!["main-f".into()];
    assert!(
        !crate::gate::has_carried_receipt(&gh, &global, &b, repo, 7, &head, &main)
            .await
            .unwrap()
    );
    let forge = crate::forge::for_repo(&gh, &global, repo).unwrap();
    let blocked = Box::pin(crate::land::check::check(
        &forge,
        &global,
        &b,
        repo,
        7,
        Some(&head),
    ))
    .await
    .unwrap();
    assert_eq!(
        blocked.lines[1].status,
        crate::land::check::Status::Missing,
        "{}",
        blocked.text()
    );

    let thread = |commit: &str, priority, resolved| {
        json!({
            "id":"PRRT_land_1","isResolved":resolved,"comments":{"nodes":[{
                "author":{"login":s.review_bot,"__typename":"Bot"},
                "originalCommit":{"oid":commit},
                "commit":{"oid":head},
                "body":format!("![{priority} Badge](badge) A finding")
            }]}
        })
    };
    for (commit, priority, resolved, blocks) in [
        (reviewed.as_str(), "P1", false, true),
        (middle.as_str(), "P0", false, true),
        (reviewed.as_str(), "P1", true, false),
        (middle.as_str(), "P2", false, false),
        (main.as_str(), "P1", false, false),
    ] {
        let nodes = [thread(commit, priority, resolved)];
        let o = run(&scripted_gate(&nodes)).await;
        let checked = report(&nodes).await;
        assert_eq!(
            checked.lines[3].status == crate::land::check::Status::Fails,
            blocks,
            "{}",
            checked.text()
        );
        if blocks {
            assert_eq!(o.kind(), GateKind::Blocked, "{}", o.line);
            assert!(!o.approved());
            assert!(
                o.line.contains(&format!(
                    "unresolved bot P0/P1 threads at carried commit {}",
                    &commit[..8]
                )),
                "{}",
                o.line
            );
        } else {
            assert_eq!(o.kind(), GateKind::WouldMerge, "{}", o.line);
        }
    }

    send(&middle, Family::Claude, Verdict::Findings).await;
    send(&middle, Family::Kimi, Verdict::Clean).await;
    let checked = report(&[]).await;
    assert_eq!(
        checked.lines[1].status,
        crate::land::check::Status::Missing,
        "{}",
        checked.text()
    );
    let o = run(&gh).await;
    assert_eq!(o.kind(), GateKind::Blocked, "{}", o.line);

    send(&middle, Family::Claude, Verdict::Clean).await;
    let o = run(&gh).await;
    assert_eq!(o.kind(), GateKind::WouldMerge, "{}", o.line);
    assert!(
        o.line.contains(&format!("receipt carried from {middle}")),
        "{}",
        o.line
    );

    // hgl-ai#1924: clean -> findings -> independent clean at the carried ancestor.
    send(&middle, Family::Claude, Verdict::Findings).await;
    let o = run(&gh).await;
    assert_eq!(o.kind(), GateKind::Blocked, "{}", o.line);
    send(&middle, Family::Kimi, Verdict::Clean).await;
    let o = run(&gh).await;
    assert_eq!(o.kind(), GateKind::Blocked, "{}", o.line);
    send(&middle, Family::Gemini, Verdict::Clean).await;
    let o = run(&gh).await;
    assert_eq!(o.kind(), GateKind::WouldMerge, "{}", o.line);
    assert!(
        o.line.contains(&format!("receipt carried from {middle}")),
        "{}",
        o.line
    );

    let past_receipt = scripted_gate(&[thread(&reviewed, "P1", false)]);
    let o = run(&past_receipt).await;
    assert_eq!(o.kind(), GateKind::WouldMerge, "{}", o.line);

    send(&head, Family::Claude, Verdict::Findings).await;
    send(&head, Family::Kimi, Verdict::Clean).await;
    let o = run(&gh).await;
    assert_eq!(o.kind(), GateKind::Blocked, "{}", o.line);
    assert!(
        o.line.contains("receipts at the head have findings"),
        "{}",
        o.line
    );

    send(&head, Family::Claude, Verdict::Clean).await;
    let o = run(&gh).await;
    assert_eq!(o.kind(), GateKind::WouldMerge, "{}", o.line);
    assert!(o.line.contains("receipt r1/claude"), "{}", o.line);

    // hgl-ai#1924: clean -> findings -> independent clean at the exact head.
    send(&head, Family::Claude, Verdict::Findings).await;
    let o = run(&gh).await;
    assert_eq!(o.kind(), GateKind::Blocked, "{}", o.line);
    assert!(
        o.line.contains("receipts at the head have findings"),
        "{}",
        o.line
    );
    send(&head, Family::Kimi, Verdict::Clean).await;
    assert_eq!(run(&gh).await.kind(), GateKind::Blocked);
    send(&head, Family::Gemini, Verdict::Clean).await;
    let o = run(&gh).await;
    assert_eq!(o.kind(), GateKind::WouldMerge, "{}", o.line);
    assert!(o.line.contains("receipt r1/gemini"), "{}", o.line);

    // A broken build record denies the regeneration proof, but the proven
    // parent must still be checked for bot findings.
    let generated = commit("g.txt");
    let recipe = format!(
        "{}[[generated]]\nstep = \"check\"\npaths = [\"g.txt\"]\n",
        GATE_RECIPE.replace("demo", repo)
    );
    let (_, rev) = hgl_ai_build::store::recipe_put(&b, &recipe, None)
        .await
        .unwrap();
    let vkey = hgl_ai_proto::build::verdict_key(repo, 7, "linux", &generated, &main, rev);
    let tree = git(path, &["rev-parse", "HEAD^{tree}"]);
    b.state_put(
        &vkey,
        &format!("{generated} {main} pass b-gen-1 linux-a r{rev} tree={tree}"),
    )
    .await
    .unwrap();
    b.build_put(&hgl_ai_proto::build::run_key("b-gen-1"), b"{")
        .await
        .unwrap();
    let mut configured = s.clone();
    configured.gates.get_mut(repo).unwrap().verdicts = vec!["linux".into()];
    let gh = script(&generated, &[thread(&head, "P1", false)]);
    let forge = crate::forge::for_repo(&gh, &configured, repo).unwrap();
    let report = Box::pin(crate::land::check::check(
        &forge,
        &configured,
        &b,
        repo,
        7,
        Some(&generated),
    ))
    .await
    .unwrap();
    assert_eq!(
        report.lines[1].status,
        crate::land::check::Status::Missing,
        "{}",
        report.text()
    );
    assert!(
        report.lines[1].record.contains("run.b-gen-1"),
        "{}",
        report.text()
    );
    assert_eq!(
        report.lines[3].status,
        crate::land::check::Status::Fails,
        "{}",
        report.text()
    );
    assert!(
        report.lines[3].record.contains("P0/P1"),
        "{}",
        report.text()
    );
}

#[tokio::test]
async fn generated_carry_follows_receipt_chronology() {
    use crate::gate::{Kind as GateKind, Opts, evaluate};
    use hgl_ai_proto::{Family, Note, ReviewReceipt, Verdict};
    use serde_json::json;

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let (mut fx, repos) = super::forgejo::mergeable();
    let main = repos.base.clone();
    let reviewed = repos.head(7);
    git(&repos.work, &["checkout", "-qb", "pr-7", &reviewed]);
    std::fs::write(repos.work.join("g.txt"), "generated\n").unwrap();
    git(&repos.work, &["add", "g.txt"]);
    git(&repos.work, &["commit", "-qm", "generated"]);
    let head = git(&repos.work, &["rev-parse", "HEAD"]);
    let tree = git(&repos.work, &["rev-parse", &format!("{head}^{{tree}}")]);
    git(
        &repos.work,
        &[
            "push",
            "-q",
            repos.forge.to_str().unwrap(),
            &format!("{head}:refs/pull/7/head"),
        ],
    );
    {
        let gate = fx.s.gates.entry("alpha".into()).or_default();
        gate.verdicts = vec!["linux".into()];
        gate.checks.clear();
    }
    fx.api.set(|r| {
        let pr = r.pulls.get_mut(&7).unwrap();
        pr.head.clone_from(&head);
        pr.diff = crate::testutil::forgejo::git::git(&repos.forge, &["diff", &main, &head]);
        pr.diff.push('\n');
        pr.files = vec![
            json!({"filename": "b.txt", "status": "added", "additions": 1, "deletions": 0}),
            json!({"filename": "g.txt", "status": "added", "additions": 1, "deletions": 0}),
        ];
    });
    let recipe = format!(
        "{}[[generated]]\nstep = \"check\"\npaths = [\"g.txt\"]\n",
        GATE_RECIPE.replace("demo", "alpha")
    );
    let (_, rev) = hgl_ai_build::store::recipe_put(&b, &recipe, None)
        .await
        .unwrap();
    let mut summary: hgl_ai_proto::build::Summary = serde_json::from_value(json!({
        "v": 1, "id": "b-gen-chron", "repo": "alpha", "head": head, "base": main, "tree": tree,
        "host": "linux-a", "platform": "linux", "executor": "local", "status": "pass",
        "steps": [{"name": "check", "status": "pass", "selection": "full"}],
        "started_at": "2026-12-12T00:00:00Z", "ended_at": "2026-12-12T00:00:01Z", "log_dir": ""
    }))
    .unwrap();
    summary.recipe_rev = Some(rev);
    hgl_ai_build::store::run_put(&b, &summary).await.unwrap();
    let vkey = hgl_ai_proto::build::verdict_key("alpha", 7, "linux", &head, &main, rev);
    b.state_put(
        &vkey,
        &format!("{head} {main} pass b-gen-chron linux-a r{rev} tree={tree}"),
    )
    .await
    .unwrap();
    register_pr_author(&b, "alpha").await;
    crate::authors::record(&b, "alpha", 980, [980], [Family::Kimi])
        .await
        .unwrap();
    crate::authors::record(&b, "alpha", 7, [980], [Family::Kimi])
        .await
        .unwrap();
    let mut receipt: ReviewReceipt = serde_json::from_str(&fixture("receipt.json")).unwrap();
    receipt.repo = "alpha".into();
    receipt.head.clone_from(&reviewed);
    receipt.main.clone_from(&main);

    let send = async |family, verdict| {
        let mut r = receipt.clone();
        r.family = family;
        r.verdict = verdict;
        let mut note = Note::new(
            r.reviewer.clone(),
            fx.s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&r).unwrap(),
        );
        note.repo = Some("alpha".into());
        note.issue = 7;
        note.head = Some(reviewed.clone());
        b.send(&note).await.unwrap();
    };
    let eval = async || {
        fx.run(async {
            let pr = crate::gate::fetch_pr(&fx.gh, &fx.s, "alpha", 7)
                .await
                .unwrap();
            Box::pin(evaluate(
                &fx.gh,
                &fx.s,
                Some(&b),
                "alpha",
                7,
                &head,
                pr,
                &Opts::default(),
                false,
                None,
                None,
            ))
            .await
            .unwrap()
        })
        .await
    };

    send(Family::Claude, Verdict::Clean).await;
    assert_eq!(eval().await.kind(), GateKind::WouldMerge);
    send(Family::Claude, Verdict::Findings).await;
    assert_eq!(eval().await.kind(), GateKind::Blocked);
    send(Family::Kimi, Verdict::Clean).await;
    assert_eq!(eval().await.kind(), GateKind::Blocked);
    send(Family::Gemini, Verdict::Clean).await;
    assert_eq!(eval().await.kind(), GateKind::WouldMerge);
}

/// Ready order (WORK-6) from the hub: the latest `ready` note to the controller per
/// repository and head, other kinds and other seats' notes left out.
#[tokio::test]
async fn ready_notes_are_read_from_the_controllers_notes() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = |kind: Kind, to: &str, head: &str, at: &str| {
        let mut n = hgl_ai_proto::Note::new(
            Seat::new("w1").unwrap(),
            Seat::new(to).unwrap(),
            kind,
            format!("[codex] {kind}: alpha#7 at {head} ({at})"),
        );
        n.repo = Some("alpha".into());
        n.issue = 7;
        n.head = Some(head.into());
        n.created_at = at.into();
        n
    };
    let other = "2222222222222222222222222222222222222222";
    for n in [
        note(Kind::Ready, "controller", HEAD, "20261128T090000Z"),
        note(Kind::Ready, "controller", HEAD, "20261128T100000Z"),
        note(Kind::Ready, "controller", other, "20261128T080000Z"),
        note(Kind::Blocked, "controller", HEAD, "20261128T110000Z"),
        note(Kind::Ready, "r1", HEAD, "20261128T120000Z"),
    ] {
        b.send(&n).await.unwrap();
    }
    let got = crate::candidates::read_ready_notes(&b, &settings())
        .await
        .unwrap();
    let at = |s| crate::table::parse_time(s).unwrap();
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(
        got[&("alpha".to_string(), HEAD.to_string())],
        at("20261128T100000Z")
    );
    assert_eq!(
        got[&("alpha".to_string(), other.to_string())],
        at("20261128T080000Z")
    );
}

/// [`landing_gh`] for `merge-if-clean`, whose one attempt reads the pull request open once
/// (the entry read the gate decides on) before the merge request.
fn merge_once_gh(after: impl FnOnce(FakeGh) -> FakeGh) -> FakeGh {
    entry_reads_gh(1, after)
}

/// The merged fixture at another head, into another base, or as another merge commit.
fn merged_otherwise(what: &str) -> String {
    let f = fixture("pr-merged.json");
    match what {
        "another head" => f.replace(HEAD, &"b".repeat(40)),
        "another base" => {
            assert!(f.contains("\"ref\": \"main\""), "the fixture's form");
            f.replace("\"ref\": \"main\"", "\"ref\": \"release\"")
        }
        "another merge" => f.replace(MERGE, &"c".repeat(40)),
        _ => unreachable!(),
    }
}

/// `src`'s one rule put first in `gh`: it answers ahead of the rest.
fn put_first(gh: &FakeGh, src: FakeGh) {
    let r = src.rules.lock().unwrap().remove(0);
    gh.rules.lock().unwrap().insert(0, r);
}

/// Nothing landed: no `landed.log`, no `main`, no `landed` notes, no comment.
async fn nothing_landed(b: &Bus, gh: &FakeGh, what: &str) {
    assert!(
        b.state_get(state::KEY_LANDED).await.unwrap().is_none(),
        "{what}"
    );
    assert!(
        b.state_get(state::KEY_MAIN).await.unwrap().is_none(),
        "{what}"
    );
    assert!(landed_notes(b).await.is_empty(), "{what}");
    assert_eq!(posts(gh, "issues/7/comments"), 0, "{what}");
}

/// hgl-ai#123, part 1, `land::resume_recorded`: a record with a merge is not evidence
/// alone. GitHub, read now, shows that merge at the record's head into `main`, or nothing
/// is finished: BLOCKED, the record untouched.
#[tokio::test]
async fn a_recorded_merge_github_does_not_show_is_not_finished() {
    for what in ["another head", "another base", "another merge"] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        authored_and_reviewed(&b).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        let rec = crate::progress::Progress::recorded(HEAD, Some(MERGE));
        store::put_latest(
            &b,
            &crate::progress::key("alpha", 7),
            &serde_json::to_string(&rec).unwrap(),
        )
        .await
        .unwrap();
        let gh = landing_gh(|g| g);
        put_first(
            &gh,
            FakeGh::default().on("pulls/7", &merged_otherwise(what)),
        );
        for l in [
            land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
                .await
                .unwrap(),
            land::land(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
                .await
                .unwrap(),
        ] {
            assert_eq!(
                l.outcome.kind(),
                crate::gate::Kind::Blocked,
                "{what}: {}",
                l.outcome.line
            );
            assert!(l.outcome.line.ends_with(" BLOCKED"), "{what}");
        }
        assert_eq!(
            crate::progress::read(&b, "alpha", 7).await.unwrap(),
            Some(rec),
            "{what}: untouched"
        );
        nothing_landed(&b, &gh, what).await;
    }
}

/// hgl-ai#123, part 1, `land::landed_earlier`: a `landed.log` line for the number, no
/// record. Found finished only when GitHub shows that merge at the head asked for into
/// `main`; else BLOCKED, naming what GitHub shows.
#[tokio::test]
async fn a_landed_log_line_github_does_not_show_is_not_landed() {
    for what in ["another head", "another base", "another merge"] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        let line = state::landed_line("20261128T000000Z", "alpha", 7, MERGE);
        store::append_bounded(&b, state::KEY_LANDED, &line, 100)
            .await
            .unwrap();
        let gh = FakeGh::default().on("pulls/7", &merged_otherwise(what));
        let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
            .await
            .unwrap();
        assert_eq!(
            l.outcome.kind(),
            crate::gate::Kind::Blocked,
            "{what}: {}",
            l.outcome.line
        );
        assert!(l.outcome.line.ends_with(" BLOCKED"), "{}", l.outcome.line);
        assert!(!l.outcome.satisfied());
    }
    // As recorded: found landed, as before.
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let line = state::landed_line("20261128T000000Z", "alpha", 7, MERGE);
    store::append_bounded(&b, state::KEY_LANDED, &line, 100)
        .await
        .unwrap();
    let gh = FakeGh::default().on("pulls/7", &fixture("pr-merged.json"));
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::AlreadyMerged,
        "{}",
        l.outcome.line
    );
}

/// hgl-ai#123, part 1, `land::settle_merged` (adoption): a pull request merged with no
/// record and no `landed.log` line is finished only at the head asked for into `main`.
#[tokio::test]
async fn a_merge_without_a_record_is_adopted_only_as_asked() {
    for what in ["another head", "another base"] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        authored_and_reviewed(&b).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        let gh = landing_gh(|g| g);
        put_first(
            &gh,
            FakeGh::default().on("pulls/7", &merged_otherwise(what)),
        );
        let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
            .await
            .unwrap();
        assert_eq!(
            l.outcome.kind(),
            crate::gate::Kind::Blocked,
            "{what}: {}",
            l.outcome.line
        );
        assert!(
            crate::progress::read(&b, "alpha", 7)
                .await
                .unwrap()
                .is_none(),
            "{what}"
        );
        nothing_landed(&b, &gh, what).await;
    }
}

/// hgl-ai#123, part 1, `pins::unfinished`: a pin landing record is finished only when the
/// pin pull request is merged as the record intended: its head, into `main`. Part 2, row 8:
/// merged otherwise, the intent is obsolete and goes; the sync stops this time.
#[tokio::test]
async fn a_pin_record_merged_otherwise_is_not_unfinished() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    let pin_merge = "02e99ea5e46457bac035ca8a2699b6b6575b32ed";
    let head = "d".repeat(40);
    let rec = crate::progress::Progress::intent(&head);
    store::put_latest(
        &b,
        &crate::progress::key("hgl-project", 60),
        &serde_json::to_string(&rec).unwrap(),
    )
    .await
    .unwrap();
    let gh = pins_current_gh(60, pin_merge);
    assert_eq!(
        crate::pins::unfinished(&gh, &s, &b, None)
            .await
            .unwrap()
            .landings,
        [(60, head.clone())],
        "merged as intended"
    );
    for (what, from, to) in [
        (
            "another base",
            "\"ref\": \"main\"".to_string(),
            "\"ref\": \"release\"".to_string(),
        ),
        ("another head", head.clone(), "e".repeat(40)),
    ] {
        let gh = pins_current_gh(60, pin_merge);
        for r in gh
            .rules
            .lock()
            .unwrap()
            .iter_mut()
            .filter(|r| r.0 == "hgl-project/pulls/60")
        {
            assert!(r.1.stdout.contains(&from), "{what}: the fixture's form");
            r.1.stdout = r.1.stdout.replace(&from, &to);
        }
        store::put_latest(
            &b,
            &crate::progress::key("hgl-project", 60),
            &serde_json::to_string(&rec).unwrap(),
        )
        .await
        .unwrap();
        // Without the wrapper's lock the scan reads only (r5 on #241, finding 2).
        let u = crate::pins::unfinished(&gh, &s, &b, None).await.unwrap();
        assert!(u.landings.is_empty(), "{what}");
        assert!(u.stopped.is_some(), "{what}: {u:?}");
        assert_eq!(u.obsolete, [60], "{what}");
        assert!(
            crate::progress::read(&b, "hgl-project", 60)
                .await
                .unwrap()
                .is_some(),
            "{what}: kept without the lock"
        );
        let lock = crate::lock::LandLock::acquire(&b, "hgl-project", "test", Duration::ZERO)
            .await
            .unwrap();
        let u = crate::pins::unfinished(&gh, &s, &b, Some(&lock))
            .await
            .unwrap();
        lock.release().await;
        assert!(u.landings.is_empty(), "{what}");
        assert!(u.stopped.is_some(), "{what}: {u:?}");
        assert!(
            crate::progress::read(&b, "hgl-project", 60)
                .await
                .unwrap()
                .is_none(),
            "{what}: obsolete, deleted"
        );
    }
}

/// hgl-ai#123, part 1, `land::plan`: the dry run says what the run does, a pull request
/// merged at another head BLOCKED.
#[tokio::test]
async fn the_dry_run_holds_a_merge_to_the_intended_head() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let gh = FakeGh::default().on("pulls/7", &merged_otherwise("another head"));
    let l = land::plan(
        &gh,
        &s,
        Some(&b),
        "alpha",
        7,
        HEAD,
        &land::LandOpts::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Blocked,
        "{}",
        l.outcome.line
    );
}

/// A `landed.log` line for alpha #7 at `merge`.
async fn log_line(b: &Bus, merge: &str) {
    let line = state::landed_line("20261128T000000Z", "alpha", 7, merge);
    store::append_bounded(b, state::KEY_LANDED, &line, 100)
        .await
        .unwrap();
}

async fn put_alpha_record(b: &Bus, p: &crate::progress::Progress) {
    store::put_latest(
        b,
        &crate::progress::key("alpha", 7),
        &serde_json::to_string(p).unwrap(),
    )
    .await
    .unwrap();
}

/// hgl-ai#123, part 1 (r6 at 0b35e60e, P1): the hub's claims are reconciled before any
/// step. A record at HEAD (merged as MERGE, or only the intent) with a `landed.log` line
/// for the pull request at another merge: BLOCKED, the record and the log as they were, no
/// second line, no notes, no comment. With no record, the log's claim stops it before the
/// gate when GitHub shows the pull request open.
#[tokio::test]
async fn a_logged_merge_that_disagrees_stops_the_landing() {
    let other = "c".repeat(40);
    for what in ["merged record", "intent", "no record"] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        authored_and_reviewed(&b).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        log_line(&b, &other).await;
        let rec = match what {
            "merged record" => Some(crate::progress::Progress::recorded(HEAD, Some(MERGE))),
            "intent" => Some(crate::progress::Progress::intent(HEAD)),
            _ => None,
        };
        if let Some(p) = &rec {
            put_alpha_record(&b, p).await;
        }
        // GitHub: with no record it reads open, the others merged at HEAD as MERGE.
        let gh = if what == "no record" {
            merge_once_gh(|g| g)
        } else {
            let gh = merge_once_gh(|g| g);
            put_first(
                &gh,
                FakeGh::default().on("pulls/7", &fixture("pr-merged.json")),
            );
            gh
        };
        let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
            .await
            .unwrap();
        assert_eq!(
            l.outcome.kind(),
            crate::gate::Kind::Blocked,
            "{what}: {}",
            l.outcome.line
        );
        assert!(
            l.outcome.line.contains("cccccccc"),
            "{what}: {}",
            l.outcome.line
        );
        let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
        assert_eq!(log.lines().count(), 1, "{what}: {log}");
        assert!(log.contains(&other), "{what}");
        let kept = crate::progress::read(&b, "alpha", 7).await.unwrap();
        match &rec {
            Some(p) => assert_eq!(kept.as_ref(), Some(p), "{what}: the record as it was"),
            // The log says landed, GitHub shows it open: stopped before the gate, no
            // merge request made and nothing recorded.
            None => {
                assert!(kept.is_none(), "{what}");
                assert_eq!(posts(&gh, "merge-async"), 0, "{what}: no merge request");
            }
        }
        assert!(landed_notes(&b).await.is_empty(), "{what}");
        assert_eq!(posts(&gh, "issues/7/comments"), 0, "{what}");
    }
}

/// hgl-ai#123, part 1 (r6 at 0b35e60e, P2): the dry run and the run hold GitHub to the
/// same claims. Only the recorded merge wrong, or only the logged one: both BLOCKED.
#[tokio::test]
async fn the_dry_run_and_the_run_agree_on_a_wrong_claim() {
    let other = "c".repeat(40);
    for what in ["recorded", "logged"] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        if what == "recorded" {
            put_alpha_record(&b, &crate::progress::Progress::recorded(HEAD, Some(&other))).await;
        } else {
            log_line(&b, &other).await;
        }
        let gh = FakeGh::default().on("pulls/7", &fixture("pr-merged.json"));
        let o = land::LandOpts::default();
        let plan = land::plan(&gh, &s, Some(&b), "alpha", 7, HEAD, &o)
            .await
            .unwrap();
        let run = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
            .await
            .unwrap();
        assert_eq!(
            plan.outcome.kind(),
            crate::gate::Kind::Blocked,
            "{what}: {}",
            plan.outcome.line
        );
        assert_eq!(
            run.outcome.kind(),
            crate::gate::Kind::Blocked,
            "{what}: {}",
            run.outcome.line
        );
        assert!(!plan.outcome.satisfied() && !run.outcome.satisfied());
    }
}

/// hgl-ai#123, part 1 (r6 at fcbcd22f, P1): GitHub shows the pull request open, and the hub
/// claims a merge (a `landed.log` line, with or without an intent; or a merged record). No
/// merge is requested, the dry run and the run both say BLOCKED, and every record is kept.
#[tokio::test]
async fn no_merge_is_requested_over_a_merge_the_hub_claims() {
    let other = "c".repeat(40);
    for what in ["intent and logged", "logged", "recorded"] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        authored_and_reviewed(&b).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        let rec = match what {
            "intent and logged" => Some(crate::progress::Progress::intent(HEAD)),
            "recorded" => Some(crate::progress::Progress::recorded(HEAD, Some(&other))),
            _ => None,
        };
        if let Some(p) = &rec {
            put_alpha_record(&b, p).await;
        }
        if what != "recorded" {
            log_line(&b, &other).await;
        }
        let gh = mergeable();
        let o = land::LandOpts::default();
        let plan = land::plan(&gh, &s, Some(&b), "alpha", 7, HEAD, &o)
            .await
            .unwrap();
        let run = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
            .await
            .unwrap();
        for l in [&plan, &run] {
            assert_eq!(
                l.outcome.kind(),
                crate::gate::Kind::Blocked,
                "{what}: {}",
                l.outcome.line
            );
            assert!(
                l.outcome.line.contains("cccccccc"),
                "{what}: {}",
                l.outcome.line
            );
        }
        assert_eq!(posts(&gh, "merge-async"), 0, "{what}: no merge request");
        assert_eq!(
            crate::progress::read(&b, "alpha", 7).await.unwrap(),
            rec,
            "{what}: the record as it was"
        );
        let log = b
            .state_get(state::KEY_LANDED)
            .await
            .unwrap()
            .map(|e| e.value);
        assert_eq!(
            log.map(|l| l.lines().count()).unwrap_or(0),
            usize::from(what != "recorded")
        );
    }
}

/// `gh` that writes a `landed.log` line for alpha #7 at `merge` while the merge request is
/// made, as another lander might.
struct LogRace {
    gh: FakeGh,
    bus: Bus,
    merge: String,
    raced: std::sync::atomic::AtomicBool,
    /// The call it writes the line at; the merge request by default.
    trigger: &'static str,
}

impl crate::exec::Gh for LogRace {
    crate::exec::fake::scripted_landing!();
    async fn exec(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
    ) -> crate::Result<crate::exec::Output> {
        if args.join(" ").contains(self.trigger)
            && !self.raced.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            log_line(&self.bus, &self.merge).await;
        }
        self.gh.exec(args, stdin).await
    }
}

/// hgl-ai#123, part 1 (r6 at fcbcd22f, P1): a `landed.log` line for the pull request at
/// another merge appears during the merge request. The read back re-reads the claims before
/// the merge is written: BLOCKED, the intent kept as it was, no merged record, no step.
#[tokio::test]
async fn a_claim_written_during_the_merge_request_keeps_the_intent() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let gh = LogRace {
        gh: merge_once_gh(|g| g),
        bus: bus(&h).await,
        merge: "c".repeat(40),
        raced: Default::default(),
        trigger: "merge-async --input",
    };
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
        .await
        .unwrap();
    assert!(
        gh.raced.load(std::sync::atomic::Ordering::SeqCst),
        "the race ran"
    );
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Blocked,
        "{}",
        l.outcome.line
    );
    assert!(l.outcome.line.contains("cccccccc"), "{}", l.outcome.line);
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .expect("the intent kept");
    assert_eq!(
        (rec.head.as_str(), rec.merge()),
        (HEAD, None),
        "the intent, not merged"
    );
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(landed_notes(&b).await.is_empty());
    assert_eq!(posts(&gh.gh, "issues/7/comments"), 0);
}

/// hgl-ai#123, part 1 (r6 at fcbcd22f, P2): a pin pull request whose record and GitHub
/// agree but whose `landed.log` line names another merge. The pins read current, but the
/// sync does not say so: the source landing stays PARTIAL, both records and the log kept.
#[tokio::test]
async fn a_pin_landing_the_log_disagrees_with_keeps_the_source_partial() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    let pin_merge = "02e99ea5e46457bac035ca8a2699b6b6575b32ed";
    let pin_head = "d".repeat(40);
    let mut src = crate::progress::Progress::recorded(HEAD, Some(MERGE));
    for step in [
        crate::progress::LANDED_LOG,
        crate::progress::MAIN,
        crate::progress::NOTES,
        crate::progress::COMMENT,
    ] {
        src.mark(step);
    }
    crate::progress::put_for_test(&b, "hgl-compiler", 7, &src)
        .await
        .unwrap();
    let pin = crate::progress::Progress::recorded(&pin_head, Some(pin_merge));
    crate::progress::put_for_test(&b, "hgl-project", 50, &pin)
        .await
        .unwrap();
    let line = state::landed_line("20261128T000000Z", "hgl-project", 50, &"c".repeat(40));
    store::append_bounded(&b, state::KEY_LANDED, &line, 100)
        .await
        .unwrap();
    let gh = pins_current_gh(50, pin_merge);
    let sync = crate::pins::sync(&gh, &s, Some(&b), &crate::pins::PinOpts::default(), false)
        .await
        .unwrap();
    assert!(
        matches!(&sync, crate::pins::Synced::NotLanded(o) if o.line.contains("hgl-project #50")),
        "{sync:?}"
    );
    let l = land::land(
        &gh,
        &s,
        &b,
        "hgl-compiler",
        7,
        HEAD,
        &land::LandOpts::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Partial,
        "{}",
        l.outcome.line
    );
    assert!(!l.outcome.satisfied());
    for (repo, n) in [("hgl-compiler", 7), ("hgl-project", 50)] {
        assert!(
            crate::progress::read(&b, repo, n).await.unwrap().is_some(),
            "{repo} #{n} kept"
        );
    }
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    assert_eq!(posts(&gh, "merge-async"), 0, "nothing merged");
}

/// hgl-ai#123, part 1, one verdict (r6 at c209b33d, probe 1; read point 2): a `landed.log`
/// line for the pull request at another merge is written while the gate reads GitHub's
/// comparison. Right before the intent, the record and the log are read again: BLOCKED (rule
/// 6), no intent written, no merge request.
#[tokio::test]
async fn a_claim_logged_during_the_gate_stops_it_before_the_intent() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let gh = LogRace {
        gh: merge_once_gh(|g| g),
        bus: bus(&h).await,
        merge: "c".repeat(40),
        raced: Default::default(),
        trigger: "compare/",
    };
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
        .await
        .unwrap();
    assert!(
        gh.raced.load(std::sync::atomic::Ordering::SeqCst),
        "the race ran"
    );
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Blocked,
        "{}",
        l.outcome.line
    );
    assert!(l.outcome.line.contains("cccccccc"), "{}", l.outcome.line);
    assert_eq!(posts(&gh.gh, "merge-async"), 0, "no merge request");
    assert!(
        crate::progress::read(&b, "alpha", 7)
            .await
            .unwrap()
            .is_none(),
        "no intent"
    );
}

/// The merged fixture with GitHub not showing its merge commit yet.
fn merged_no_commit(f: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(f).unwrap();
    let mut v = v;
    v["merge_commit_sha"] = serde_json::Value::Null;
    v.to_string()
}

/// hgl-ai#123, part 1, one verdict (r6 at c209b33d, probe 2; rule 3 through `pins sync`):
/// the pin pull request merged at its record's head with no merge commit shown yet, the
/// pins reading current. The sync is not Current: the source landing stays PARTIAL, both
/// records kept.
#[tokio::test]
async fn a_pin_merge_with_no_commit_shown_keeps_the_source_partial() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    let pin_merge = "02e99ea5e46457bac035ca8a2699b6b6575b32ed";
    let pin_head = "d".repeat(40);
    let mut src = crate::progress::Progress::recorded(HEAD, Some(MERGE));
    for step in [
        crate::progress::LANDED_LOG,
        crate::progress::MAIN,
        crate::progress::NOTES,
        crate::progress::COMMENT,
    ] {
        src.mark(step);
    }
    crate::progress::put_for_test(&b, "hgl-compiler", 7, &src)
        .await
        .unwrap();
    crate::progress::put_for_test(
        &b,
        "hgl-project",
        50,
        &crate::progress::Progress::intent(&pin_head),
    )
    .await
    .unwrap();
    let gh = pins_current_gh(50, pin_merge);
    for r in gh
        .rules
        .lock()
        .unwrap()
        .iter_mut()
        .filter(|r| r.0 == "hgl-project/pulls/50")
    {
        r.1.stdout = merged_no_commit(&r.1.stdout);
    }
    let sync = crate::pins::sync(&gh, &s, Some(&b), &crate::pins::PinOpts::default(), false)
        .await
        .unwrap();
    assert!(
        matches!(&sync, crate::pins::Synced::NotLanded(o) if o.kind() == crate::gate::Kind::Wait),
        "{sync:?}"
    );
    let l = land::land(
        &gh,
        &s,
        &b,
        "hgl-compiler",
        7,
        HEAD,
        &land::LandOpts::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Partial,
        "{}",
        l.outcome.line
    );
    for (repo, n) in [("hgl-compiler", 7), ("hgl-project", 50)] {
        assert!(
            crate::progress::read(&b, repo, n).await.unwrap().is_some(),
            "{repo} #{n} kept"
        );
    }
}

/// hgl-ai#123, part 1, one verdict (r6 at c209b33d, probe 3; rule 3 before rule 9): the
/// merge request is refused, then the pull request reads merged at the head asked for with
/// no merge commit shown. WAIT, the intent kept.
#[tokio::test]
async fn a_refused_request_then_a_merge_with_no_commit_waits() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let gh = merge_once_gh(|g| g);
    put_first(
        &gh,
        FakeGh::default().fail(
            "pulls/7/merge-async",
            "gh: Pull Request is not mergeable (HTTP 405)",
        ),
    );
    for r in gh
        .rules
        .lock()
        .unwrap()
        .iter_mut()
        .filter(|r| r.0 == "pulls/7" && !r.2)
    {
        r.1.stdout = merged_no_commit(&r.1.stdout);
    }
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Wait,
        "{}",
        l.outcome.line
    );
    assert!(l.outcome.retry);
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .expect("the intent kept");
    assert_eq!((rec.head.as_str(), rec.merge()), (HEAD, None));
}

/// r6's finding 7 on #254: a merge refused (HTTP 405) with the pull request still open
/// deletes the intent, fenced; when another write under the fence came during the merge
/// request, the delete is refused, and that is the error (the intent stays), not the 405's
/// BLOCKED.
#[tokio::test]
async fn a_refused_merge_reports_a_failed_fenced_delete() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let gh = merge_once_gh(|g| g);
    put_first(
        &gh,
        FakeGh::default().fail(
            "pulls/7/merge-async",
            "gh: Pull Request is not mergeable (HTTP 405)",
        ),
    );
    // Still open after the refusal: nothing claimed.
    for r in gh
        .rules
        .lock()
        .unwrap()
        .iter_mut()
        .filter(|r| r.0 == "pulls/7" && !r.2)
    {
        r.1.stdout = fixture("pr-open.json");
    }
    let other = bus(&h).await;
    let gh = Before::new(gh, "pulls/7/merge-async", async move {
        other.state_put("landing.alpha.9", "{}").await.unwrap();
    });
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default()).await;
    assert!(
        matches!(r, Err(Error::LeaseLost(_))),
        "{:?}",
        r.map(|l| l.outcome.line)
    );
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .expect("the intent stays");
    assert_eq!((rec.head.as_str(), rec.merge()), (HEAD, None));
}

/// hgl-ai#123, part 1, one verdict (r6 at c209b33d, probe 4; rules 1 and 3): with no merge
/// commit shown, a recorded or logged commit is WAIT in the dry run and the run alike; a
/// record and log that disagree are BLOCKED in both, whatever GitHub shows.
#[tokio::test]
async fn the_dry_run_and_the_run_agree_with_no_commit_shown() {
    let other = "c".repeat(40);
    for (what, want) in [
        ("recorded", crate::gate::Kind::Wait),
        ("logged", crate::gate::Kind::Wait),
        ("record and log disagree", crate::gate::Kind::Blocked),
    ] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        match what {
            "recorded" => {
                put_alpha_record(&b, &crate::progress::Progress::recorded(HEAD, Some(MERGE))).await
            }
            "logged" => log_line(&b, MERGE).await,
            _ => {
                put_alpha_record(&b, &crate::progress::Progress::recorded(HEAD, Some(MERGE))).await;
                log_line(&b, &other).await;
            }
        }
        let gh = FakeGh::default().on("pulls/7", &merged_no_commit(&fixture("pr-merged.json")));
        let o = land::LandOpts::default();
        let plan = land::plan(&gh, &s, Some(&b), "alpha", 7, HEAD, &o)
            .await
            .unwrap();
        let run = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
            .await
            .unwrap();
        assert_eq!(
            plan.outcome.kind(),
            want,
            "{what}: plan {}",
            plan.outcome.line
        );
        assert_eq!(run.outcome.kind(), want, "{what}: run {}", run.outcome.line);
        assert_eq!(posts(&gh, "merge-async"), 0, "{what}");
    }
}

/// `gh` that, at the first read of the wrapper's gitlinks, has another lander take the
/// wrapper's landing lock and record the pin pull request #50 merged, as a concurrent pin
/// landing does; it keeps the lock (`keep`) or releases it.
struct PinRace {
    gh: FakeGh,
    bus: Bus,
    keep: bool,
    held: tokio::sync::Mutex<Option<crate::lock::LandLock>>,
    raced: std::sync::atomic::AtomicBool,
}

impl crate::exec::Gh for PinRace {
    crate::exec::fake::scripted_landing!();
    async fn exec(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
    ) -> crate::Result<crate::exec::Output> {
        if args.join(" ").contains("hgl-project/contents/")
            && !self.raced.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let lock =
                crate::lock::LandLock::acquire(&self.bus, "hgl-project", "racer", Duration::ZERO)
                    .await
                    .unwrap();
            let p = crate::progress::Progress::recorded(
                &"d".repeat(40),
                Some("02e99ea5e46457bac035ca8a2699b6b6575b32ed"),
            );
            crate::progress::put_for_test(&self.bus, "hgl-project", 50, &p)
                .await
                .unwrap();
            if self.keep {
                *self.held.lock().await = Some(lock);
            } else {
                lock.release().await;
            }
        }
        self.gh.exec(args, stdin).await
    }
}

/// r6 at 8b13d48e, P2: a pin landing concurrent with the source's pins sync records its
/// merge between the sync's scan of the pin records (the pin pull request open: a sync in
/// flight) and its read of the gitlinks. The sync does not report the pins current: the
/// source landing stays PARTIAL with its record, the pin record kept. Whether the other
/// lander still holds the wrapper's lock or has released it.
#[tokio::test]
async fn a_pin_landing_during_the_pins_read_keeps_the_source_partial() {
    for keep in [true, false] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let mut s = settings();
        s.repos = vec!["hgl-compiler".into()];
        let pin_merge = "02e99ea5e46457bac035ca8a2699b6b6575b32ed";
        let pin_head = "d".repeat(40);
        let mut src = crate::progress::Progress::recorded(HEAD, Some(MERGE));
        for step in [
            crate::progress::LANDED_LOG,
            crate::progress::MAIN,
            crate::progress::NOTES,
            crate::progress::COMMENT,
        ] {
            src.mark(step);
        }
        crate::progress::put_for_test(&b, "hgl-compiler", 7, &src)
            .await
            .unwrap();
        crate::progress::put_for_test(
            &b,
            "hgl-project",
            50,
            &crate::progress::Progress::intent(&pin_head),
        )
        .await
        .unwrap();
        // The pin pull request reads open at the scan, merged after.
        let gh = pins_current_gh(50, pin_merge);
        let open = fixture("pr-open.json")
            .replace("\"number\": 7", "\"number\": 50")
            .replace(HEAD, &pin_head)
            .replace("codex/980-format-patterns", "codex/pins-compiler-cccccccc");
        put_first(&gh, FakeGh::default().once("hgl-project/pulls/50", &open));
        let gh = PinRace {
            gh,
            bus: bus(&h).await,
            keep,
            held: Default::default(),
            raced: Default::default(),
        };
        let l = land::land(
            &gh,
            &s,
            &b,
            "hgl-compiler",
            7,
            HEAD,
            &land::LandOpts::default(),
        )
        .await
        .unwrap();
        assert!(
            gh.raced.load(std::sync::atomic::Ordering::SeqCst),
            "keep {keep}: the race ran"
        );
        assert_eq!(
            l.outcome.kind(),
            crate::gate::Kind::Partial,
            "keep {keep}: {}",
            l.outcome.line
        );
        for (repo, n) in [("hgl-compiler", 7), ("hgl-project", 50)] {
            assert!(
                crate::progress::read(&b, repo, n).await.unwrap().is_some(),
                "keep {keep}: {repo} #{n} kept"
            );
        }
        if let Some(lock) = gh.held.lock().await.take() {
            lock.release().await;
        }
    }
}

/// r6 at 8b13d48e, P2: the dry run takes the head as the run does: 40 hex, refused before
/// any GitHub call.
#[tokio::test]
async fn the_dry_run_refuses_a_short_head_as_the_run_does() {
    let s = settings();
    let gh = FakeGh::default().on("pulls/7", &fixture("pr-merged.json"));
    assert!(
        land::plan(
            &gh,
            &s,
            None,
            "alpha",
            7,
            "1234",
            &land::LandOpts::default()
        )
        .await
        .is_err()
    );
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

/// `gh` that, at the first read of the pull request after the merge request (the read
/// back), lets the landing's lease expire and has the next holder take the lock and act on
/// the record: `next` writes its accepted intent (`Some`) or finishes the merge, deleting
/// the record and logging the merge (`None`).
struct LeaseRace {
    gh: FakeGh,
    bus: Bus,
    next: Option<crate::progress::Progress>,
    put: std::sync::atomic::AtomicBool,
    raced: std::sync::atomic::AtomicBool,
    held: tokio::sync::Mutex<Option<LandLock>>,
}

impl crate::exec::Gh for LeaseRace {
    crate::exec::fake::scripted_landing!();
    async fn exec(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
    ) -> crate::Result<crate::exec::Output> {
        use std::sync::atomic::Ordering::SeqCst;
        let call = args.join(" ");
        if call.contains("pulls/7/merge-async") {
            self.put.store(true, SeqCst);
        } else if call.contains("pulls/7")
            && !call.contains("pulls/7/")
            && self.put.load(SeqCst)
            && !self.raced.swap(true, SeqCst)
        {
            let end = Instant::now() + Duration::from_secs(20);
            let lock = loop {
                match LandLock::acquire(&self.bus, "alpha", "next", Duration::ZERO).await {
                    Ok(l) => break l,
                    Err(Error::Locked(_)) if Instant::now() < end => {
                        tokio::time::sleep(Duration::from_millis(100)).await
                    }
                    Err(e) => panic!("{e}"),
                }
            };
            match &self.next {
                Some(p) => crate::progress::put_for_test(&self.bus, "alpha", 7, p)
                    .await
                    .unwrap(),
                None => {
                    log_line(&self.bus, MERGE).await;
                    crate::progress::delete_for_test(&self.bus, "alpha", 7)
                        .await
                        .unwrap();
                }
            }
            *self.held.lock().await = Some(lock);
        }
        self.gh.exec(args, stdin).await
    }
}

/// r6 at 8b13d48e (supplement), P1: the landing's lease expires during the read back after
/// the merge request and the next holder acts on the record. The former holder confirms
/// the lease after the read and, having lost it, writes nothing: refused, it does not
/// delete the next holder's intent; merged, it does not recreate a record the next holder
/// finished and removed. GitHub reported the merge (not refused): the merge is evidenced,
/// so it is PARTIAL naming the lost lock, not a bare error (r5's finding 13 on #257).
#[tokio::test]
async fn a_lease_lost_during_the_read_back_writes_nothing() {
    for refused in [true, false] {
        let Some(h) = hub() else { return };
        let a = Bus::connect_url(&h.url, None).await.unwrap();
        a.provision_with(ProvisionOptions {
            locks_max_age: Duration::from_secs(1),
        })
        .await
        .unwrap();
        authored_and_reviewed(&a).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        let open = fixture("pr-open.json");
        let gh = merge_once_gh(|g| if refused { g.once("pulls/7", &open) } else { g });
        if refused {
            put_first(
                &gh,
                FakeGh::default().fail(
                    "pulls/7/merge-async",
                    "gh: Pull Request is not mergeable (HTTP 405)",
                ),
            );
        }
        let next = crate::progress::Progress::intent(HEAD);
        let gh = LeaseRace {
            gh,
            bus: Bus::connect_url(&h.url, None).await.unwrap(),
            next: refused.then(|| next.clone()),
            put: Default::default(),
            raced: Default::default(),
            held: Default::default(),
        };
        // Never refreshed in the background: it expires after the bucket's max_age.
        let held = LandLock::acquire_every(
            &a,
            "lock.land.alpha",
            "former",
            Duration::ZERO,
            Duration::from_secs(3600),
        )
        .await
        .unwrap();
        let r = land::merge_locked(
            &gh,
            &s,
            &a,
            "alpha",
            7,
            HEAD,
            &land::LandOpts::default(),
            &held,
        )
        .await;
        assert!(
            gh.raced.load(std::sync::atomic::Ordering::SeqCst),
            "refused {refused}: the race ran"
        );
        if refused {
            assert!(
                matches!(&r, Err(Error::LeaseLost(m))
                    if m.ends_with("stopped before recording the merge request's result for alpha #7")),
                "refused {refused}: {:?}",
                r.as_ref().map(|l| l.outcome.line.clone())
            );
        } else {
            let l = r.as_ref().expect("evidenced: an outcome");
            assert_eq!(
                l.outcome.kind(),
                crate::gate::Kind::Partial,
                "{}",
                l.outcome.line
            );
            assert!(
                l.outcome
                    .line
                    .contains("stopped before recording the merge request's result")
                    && l.outcome.line.contains("the landing lock was lost"),
                "{}",
                l.outcome.line
            );
        }
        assert_eq!(posts(&gh.gh, "pulls/7/merge-async"), 1, "refused {refused}");
        let rec = crate::progress::read(&a, "alpha", 7).await.unwrap();
        if refused {
            assert_eq!(rec, Some(next), "the next holder's intent kept");
        } else {
            assert_eq!(rec, None, "no record recreated over the finished landing");
        }
        assert_eq!(held.release().await, crate::lock::LeaseRelease::Superseded);
        if let Some(l) = gh.held.lock().await.take() {
            l.release().await;
        }
    }
}

/// r6 at 8b13d48e (supplement), P2: the pull request reads open at the landing's entry and
/// merged at every read after. The gate decides on the entry read (no read of its own), so
/// the merge is judged by the shared verdict at the read back: merged as intended with its
/// commit, CONFIRMED and landed; merged into another base, BLOCKED and not retried. Neither
/// is a WAIT.
#[tokio::test]
async fn a_merge_after_the_entry_read_is_judged_by_the_verdict() {
    for base in ["main", "release"] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        authored_and_reviewed(&b).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        let gh = merge_once_gh(|g| g);
        if base == "release" {
            for r in gh
                .rules
                .lock()
                .unwrap()
                .iter_mut()
                .filter(|r| r.0 == "pulls/7" && !r.2)
            {
                r.1.stdout = merged_otherwise("another base");
            }
        }
        // Merged already: GitHub refuses the merge request.
        put_first(
            &gh,
            FakeGh::default().fail(
                "pulls/7/merge-async",
                "gh: Pull Request is not mergeable (HTTP 405)",
            ),
        );
        let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
            .await
            .unwrap();
        let rec = crate::progress::read(&b, "alpha", 7).await.unwrap();
        if base == "main" {
            assert_eq!(
                l.outcome.kind(),
                crate::gate::Kind::Merged,
                "{}",
                l.outcome.line
            );
            assert!(l.outcome.satisfied(), "{}", l.outcome.line);
            let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
            assert!(
                log.split_once('\t')
                    .unwrap()
                    .0
                    .ends_with(&format!("alpha #7 {MERGE}")),
                "{log}"
            );
            assert_eq!(rec, None, "finished");
        } else {
            assert_eq!(
                (l.outcome.kind(), l.outcome.retry),
                (crate::gate::Kind::Blocked, false),
                "{}",
                l.outcome.line
            );
            assert!(
                l.outcome.line.contains("into release"),
                "{}",
                l.outcome.line
            );
            nothing_landed(&b, &gh, base).await;
        }
    }
}

/// `gh` that, at the second read of the pin pull request #50 (the final scan under the
/// wrapper's lock, after its records are listed), waits for that lock's lease to expire,
/// takes it as another lander, and leaves a new pin landing (#51) with only `landed.log`
/// done, keeping the lock.
struct PinLeaseRace {
    gh: FakeGh,
    bus: Bus,
    reads: std::sync::atomic::AtomicUsize,
    held: tokio::sync::Mutex<Option<crate::lock::LandLock>>,
}

impl crate::exec::Gh for PinLeaseRace {
    crate::exec::fake::scripted_landing!();
    async fn exec(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
    ) -> crate::Result<crate::exec::Output> {
        if args.join(" ").contains("hgl-project/pulls/50")
            && self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1
        {
            let end = Instant::now() + Duration::from_secs(20);
            let lock = loop {
                match crate::lock::LandLock::acquire(
                    &self.bus,
                    "hgl-project",
                    "racer",
                    Duration::ZERO,
                )
                .await
                {
                    Ok(l) => break l,
                    Err(Error::Locked(_)) if Instant::now() < end => {
                        tokio::time::sleep(Duration::from_millis(100)).await
                    }
                    Err(e) => panic!("{e}"),
                }
            };
            let merge = "03e99ea5e46457bac035ca8a2699b6b6575b32ed";
            let mut p = crate::progress::Progress::recorded(&"e".repeat(40), Some(merge));
            p.mark(crate::progress::LANDED_LOG);
            crate::progress::put_for_test(&self.bus, "hgl-project", 51, &p)
                .await
                .unwrap();
            let line = state::landed_line("20261128T000000Z", "hgl-project", 51, merge);
            store::append_bounded(&self.bus, state::KEY_LANDED, &line, 100)
                .await
                .unwrap();
            *self.held.lock().await = Some(lock);
        }
        self.gh.exec(args, stdin).await
    }
}

/// r6 at 11a9617d, P2: the wrapper's lease expires during the final pin scan, after its
/// records are listed, and another lander takes it and leaves a new pin landing with only
/// `landed.log` done. The lease is confirmed before the pins are reported current: lost, the
/// sync is not Current, the source landing stays PARTIAL, and every record is kept.
#[tokio::test]
async fn a_lease_lost_during_the_final_pin_scan_keeps_the_source_partial() {
    let Some(h) = hub() else { return };
    let b = Bus::connect_url(&h.url, None).await.unwrap();
    b.provision_with(ProvisionOptions {
        locks_max_age: Duration::from_secs(1),
    })
    .await
    .unwrap();
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    let pin_merge = "02e99ea5e46457bac035ca8a2699b6b6575b32ed";
    let pin_head = "d".repeat(40);
    let mut src = crate::progress::Progress::recorded(HEAD, Some(MERGE));
    for step in [
        crate::progress::LANDED_LOG,
        crate::progress::MAIN,
        crate::progress::NOTES,
        crate::progress::COMMENT,
    ] {
        src.mark(step);
    }
    crate::progress::put_for_test(&b, "hgl-compiler", 7, &src)
        .await
        .unwrap();
    // A pin intent whose pull request is open: listed by the scan, no landing in flight.
    crate::progress::put_for_test(
        &b,
        "hgl-project",
        50,
        &crate::progress::Progress::intent(&pin_head),
    )
    .await
    .unwrap();
    let gh = pins_current_gh(50, pin_merge);
    let open = fixture("pr-open.json")
        .replace("\"number\": 7", "\"number\": 50")
        .replace(HEAD, &pin_head)
        .replace("codex/980-format-patterns", "codex/pins-compiler-cccccccc");
    put_first(&gh, FakeGh::default().on("hgl-project/pulls/50", &open));
    let gh = PinLeaseRace {
        gh,
        bus: Bus::connect_url(&h.url, None).await.unwrap(),
        reads: Default::default(),
        held: Default::default(),
    };
    let l = land::land(
        &gh,
        &s,
        &b,
        "hgl-compiler",
        7,
        HEAD,
        &land::LandOpts::default(),
    )
    .await
    .unwrap();
    assert!(
        gh.held.lock().await.is_some(),
        "the race ran: the lease expired and was taken"
    );
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Partial,
        "{}",
        l.outcome.line
    );
    assert!(!l.outcome.satisfied());
    for (repo, n) in [
        ("hgl-compiler", 7),
        ("hgl-project", 50),
        ("hgl-project", 51),
    ] {
        assert!(
            crate::progress::read(&b, repo, n).await.unwrap().is_some(),
            "{repo} #{n} kept"
        );
    }
    if let Some(lock) = gh.held.lock().await.take() {
        lock.release().await;
    }
}

/// r5's finding 10 on hgl-ai#241: `main` ahead and a comparison with no file list is a
/// failed read, not evidence that nothing moved in: no merge request, even with
/// `--no-update`. The explicit empty list is the control: merged.
#[tokio::test]
async fn a_comparison_without_its_file_list_allows_no_merge() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let mut o = land::LandOpts {
        timeout: Duration::from_millis(50),
        ..land::LandOpts::default()
    };
    o.gate.no_update = true;
    let gh = entry_reads_gh(1, |g| g);
    gh.rules.lock().unwrap().insert(
        0,
        (
            "compare/".into(),
            crate::exec::Output {
                ok: true,
                stdout: "{\"ahead_by\":1,\"behind_by\":1}".into(),
                stderr: String::new(),
            },
            false,
        ),
    );
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o).await;
    assert!(
        r.as_ref().is_err() || r.as_ref().is_ok_and(|l| !l.outcome.is_landed()),
        "{r:?}"
    );
    assert_eq!(posts(&gh, "merge-async"), 0, "{r:?}");
    let gh = entry_reads_gh(1, |g| g);
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Merged,
        "{}",
        l.outcome.line
    );
}

/// `progress::record_exists` (hgl-ai#241, for the #231 train; r5's finding 12): true for
/// an intent, a merged record, an unreadable one and bytes that are not UTF-8; false with
/// none, or with only another pull request's; nothing written.
#[tokio::test]
async fn record_exists_reports_any_landing_record() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let key = crate::progress::key("alpha", 7);
    let exists = |n: u64| crate::progress::record_exists(&b, "alpha", n);
    assert!(!exists(7).await.unwrap());
    let put = |n: u64, p: crate::progress::Progress| {
        let b = &b;
        async move {
            store::put_latest(
                b,
                &crate::progress::key("alpha", n),
                &serde_json::to_string(&p).unwrap(),
            )
            .await
            .unwrap();
        }
    };
    put(8, crate::progress::Progress::intent(HEAD)).await;
    assert!(!exists(7).await.unwrap(), "another pull request's");
    put(7, crate::progress::Progress::intent(HEAD)).await;
    let rev = b.state_get(&key).await.unwrap().unwrap().revision;
    assert!(exists(7).await.unwrap(), "an intent");
    assert_eq!(
        b.state_get(&key).await.unwrap().unwrap().revision,
        rev,
        "read only"
    );
    put(
        7,
        crate::progress::Progress::merged(
            &crate::landing::LandedMerge::for_test(HEAD, MERGE),
            crate::intent::Lander::Controller,
        ),
    )
    .await;
    assert!(exists(7).await.unwrap(), "a merged record");
    store::put_latest(&b, &key, "not json").await.unwrap();
    assert!(exists(7).await.unwrap(), "an unreadable record");
    let raw = async_nats::connect(&h.url).await.unwrap();
    async_nats::jetstream::new(raw)
        .get_key_value(hgl_ai_proto::KV_STATE)
        .await
        .unwrap()
        .put(&key, vec![0xff, 0xfe, 0x00].into())
        .await
        .unwrap();
    assert!(b.state_get(&key).await.is_err(), "not UTF-8: undecodable");
    assert!(
        exists(7).await.unwrap(),
        "bytes that are not UTF-8: Ok(true)"
    );
    b.state_del(&key).await.unwrap();
    assert!(!exists(7).await.unwrap(), "deleted");
}

/// Replaces alpha #7's landing record with an intent at `other` (a second JetStream
/// client) when the merge request is sent.
struct RecordRace {
    gh: FakeGh,
    bus: Bus,
    other: String,
    raced: std::sync::atomic::AtomicBool,
}

impl crate::exec::Gh for RecordRace {
    crate::exec::fake::scripted_landing!();
    async fn exec(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
    ) -> crate::Result<crate::exec::Output> {
        if args.join(" ").contains("merge-async --input")
            && !self.raced.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            put_alpha_record(&self.bus, &crate::progress::Progress::intent(&self.other)).await;
        }
        self.gh.exec(args, stdin).await
    }
}

/// r5's finding 2 on #252: the record replaced by one for head B during the merge request
/// for A, then the read back failing. Under the fence (part c) the foreign write stops the
/// landing, B's record left as written. GitHub reported A merged, so the outcome is
/// PARTIAL about A, naming the lost lock (r5's finding 13 on #257), never about B.
#[tokio::test]
async fn a_record_replaced_during_the_merge_is_not_approved() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let other = "b".repeat(40);
    let gh = RecordRace {
        gh: merge_once_gh(|g| g.push_fail_once("pulls/7", "gh: Server Error (HTTP 502)")),
        bus: bus(&h).await,
        other: other.clone(),
        raced: Default::default(),
    };
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default()).await;
    assert!(
        gh.raced.load(std::sync::atomic::Ordering::SeqCst),
        "the race ran"
    );
    let l = r.expect("evidenced: an outcome");
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Partial,
        "{}",
        l.outcome.line
    );
    assert_eq!(l.outcome.head(), HEAD, "about A, the head that passed");
    assert!(
        l.outcome.line.contains("is fenced")
            && l.outcome.line.contains("the landing lock was lost"),
        "{}",
        l.outcome.line
    );
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .expect("B's record kept");
    assert_eq!((rec.head.as_str(), rec.merge()), (other.as_str(), None));
}

/// r5's finding 5 on #252: a merged read for #8 at the asked head, answering the read of
/// #7, is a failed read: nothing recorded as #7's landing.
#[tokio::test]
async fn a_read_naming_another_pull_request_records_no_landing() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let eight = fixture("pr-merged.json").replace("\"number\": 7", "\"number\": 8");
    assert_ne!(eight, fixture("pr-merged.json"), "the fixture's form");
    let gh = merge_once_gh(|g| g.on("pulls/7", &eight));
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default()).await;
    assert!(
        r.as_ref().is_err() || r.as_ref().is_ok_and(|l| !l.outcome.is_landed()),
        "{r:?}"
    );
    assert!(
        b.state_get(state::KEY_LANDED).await.unwrap().is_none(),
        "no landed.log line"
    );
    // The entry read naming #8: no merge request at all.
    let gh = FakeGh::default().on("pulls/7", &eight);
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default()).await;
    assert!(
        r.as_ref().is_err_and(|e| e.to_string().contains("got #8")),
        "{r:?}"
    );
    assert_eq!(posts(&gh, "merge-async"), 0);
}

/// Replaces alpha #7's record with an intent at `other` (when given) at the merge request,
/// then, at the read back, makes the state stream refuse every write (a one-byte maximum
/// message size): reads go on, the merged record's write fails.
struct WriteRefused {
    gh: FakeGh,
    bus: Bus,
    url: String,
    other: Option<String>,
    step: std::sync::atomic::AtomicU8,
}

impl crate::exec::Gh for WriteRefused {
    crate::exec::fake::scripted_landing!();
    async fn exec(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
    ) -> crate::Result<crate::exec::Output> {
        use std::sync::atomic::Ordering::SeqCst;
        let call = args.join(" ");
        if call.contains("merge-async --input") && self.step.load(SeqCst) == 0 {
            if let Some(other) = &self.other {
                put_alpha_record(&self.bus, &crate::progress::Progress::intent(other)).await;
            }
            self.step.store(1, SeqCst);
        } else if call.contains("pulls/7") && self.step.load(SeqCst) == 1 {
            let js = async_nats::jetstream::new(async_nats::connect(&self.url).await.unwrap());
            let name = format!("KV_{}", hgl_ai_proto::KV_STATE);
            let mut config = js
                .get_stream(&name)
                .await
                .unwrap()
                .info()
                .await
                .unwrap()
                .config
                .clone();
            config.max_message_size = 1;
            js.update_stream(config).await.unwrap();
            self.step.store(2, SeqCst);
        }
        self.gh.exec(args, stdin).await
    }
}

/// r5 at 7c22d907 on #252 (finding 2, the last path): A passes the gate, the intent is
/// replaced by B's during the merge request, GitHub shows B merged as MERGE, and writes
/// are refused from the read back on. B's merge is never named with A's approval. A's
/// request reported merged: under the fence (part c) the foreign write stops the landing
/// at the read back, before GitHub's answer is used: PARTIAL at A, no merge commit,
/// approved (A's own merge). A's request refused (HTTP 405), the read back showing B merged
/// and the merged write refused (r5's case): PARTIAL naming B, not approved. The control, no
/// replacement: PARTIAL at A with MERGE, approved.
#[tokio::test]
async fn a_refused_merged_write_after_a_replaced_intent_is_not_approved() {
    let other = "b".repeat(40);
    for (replaced, refused) in [(true, false), (true, true), (false, false)] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        authored_and_reviewed(&b).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        let shown = if replaced {
            merged_otherwise("another head")
        } else {
            fixture("pr-merged.json")
        };
        let gh = merge_once_gh(|g| g.once("pulls/7", &shown));
        if refused {
            put_first(
                &gh,
                FakeGh::default().fail(
                    "pulls/7/merge-async",
                    "gh: Pull Request is not mergeable (HTTP 405)",
                ),
            );
        }
        let gh = WriteRefused {
            gh,
            bus: bus(&h).await,
            url: h.url.clone(),
            other: replaced.then(|| other.clone()),
            step: Default::default(),
        };
        let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default()).await;
        let case = format!("replaced {replaced}, refused {refused}: {r:?}");
        assert!(
            gh.step.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "{case}"
        );
        match (replaced, refused) {
            (true, true) => {
                let o = &r.as_ref().unwrap().outcome;
                assert_eq!(
                    (o.kind(), o.head(), o.merge_commit(), o.approved()),
                    (
                        crate::gate::Kind::Partial,
                        other.as_str(),
                        Some(MERGE),
                        false
                    ),
                    "{case}"
                );
            }
            (true, false) => {
                let o = &r.as_ref().unwrap().outcome;
                assert_eq!(
                    (o.kind(), o.head(), o.merge_commit(), o.approved()),
                    (crate::gate::Kind::Partial, HEAD, None, true),
                    "{case}"
                );
            }
            (false, _) => {
                let o = &r.as_ref().unwrap().outcome;
                assert_eq!(
                    (o.kind(), o.head(), o.merge_commit(), o.approved()),
                    (crate::gate::Kind::Partial, HEAD, Some(MERGE), true),
                    "{case}"
                );
            }
        }
        if replaced {
            let rec = crate::progress::read(&b, "alpha", 7)
                .await
                .unwrap()
                .expect("B's record kept");
            assert_eq!(
                (rec.head.as_str(), rec.merge()),
                (other.as_str(), None),
                "{case}"
            );
        }
    }
}

/// Kill the landing between exact-head approval and merge. A fresh landing process
/// reads the owner's submitted review and completes the durable intent once.
#[tokio::test]
async fn land_reuses_approval_after_interruption_before_put() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    // An earlier gate stopped before submission. An exact review has
    // since arrived, so the restarted landing no longer uses trial E.
    let mut prior = crate::progress::Progress::intent(HEAD);
    prior.same_patch = true;
    crate::progress::put_for_test(&b, "alpha", 7, &prior)
        .await
        .unwrap();
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins.clear();
    let opts = land::LandOpts::default();
    let gh = landing_gh(|g| g);
    let pull = "--hostname github.com -- repos/hhenson/alpha/pulls/7";
    let review = serde_json::json!({"id":12,"user":{"login":"hhenson"}, "state":"APPROVED", "commit_id":HEAD});
    let foreign = serde_json::json!([{"user":{"login":"outside"}, "state":"APPROVED", "commit_id":HEAD, "body":"hhenson APPROVED"}]);
    put_first(
        &gh,
        FakeGh::default().once(
            "POST repos/hhenson/alpha/pulls/7/reviews",
            &review.to_string(),
        ),
    );
    put_first(
        &gh,
        FakeGh::default().once(
            "--include -- repos/hhenson/alpha/pulls/7/reviews",
            &foreign.to_string(),
        ),
    );
    put_first(
        &gh,
        FakeGh::default().push_fail_once(pull, "private upstream diagnostic"),
    );
    put_first(&gh, FakeGh::default().once(pull, &fixture("pr-open.json")));
    let error = land::land(&gh, &s, &b, "alpha", 7, HEAD, &opts)
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("private"));
    assert_eq!(posts(&gh, "/reviews"), 1);
    assert_eq!(posts(&gh, "/merge-async"), 0);
    let pending = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.head, HEAD);
    assert!(pending.pre_dispatch && !pending.same_patch);

    let gh = landing_gh(|g| g);
    let resumed = land::land(&gh, &s, &bus(&h).await, "alpha", 7, HEAD, &opts)
        .await
        .unwrap();
    assert!(resumed.outcome.satisfied(), "{}", resumed.outcome.line);
    assert_eq!(resumed.outcome.merge_commit(), Some(MERGE));
    assert_eq!(posts(&gh, "/reviews"), 0);
    assert_eq!(posts(&gh, "/merge-async"), 1);
    assert_eq!(posts(&gh, "issues/7/comments"), 1);
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1);
    assert!(!log.contains("same-patch"), "{log}");
    assert!(
        crate::progress::read(&b, "alpha", 7)
            .await
            .unwrap()
            .is_none()
    );
}

/// GitHub's update-branch is asynchronous. Serve the old head once after acceptance,
/// then the update; report the PR merged only after the SHA-pinned PUT.
struct BehindPr {
    gh: FakeGh,
    open: String,
    updated: String,
    merged: String,
    lagged: std::sync::atomic::AtomicBool,
}

impl crate::exec::Gh for BehindPr {
    crate::exec::fake::scripted_landing!();
    async fn exec(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
    ) -> crate::Result<crate::exec::Output> {
        if args.iter().any(|a| a.contains("issues/7/comments?")) {
            let response = if posts(&self.gh, "update-branch") > 0 {
                &self.updated
            } else {
                &self.open
            };
            let pr: serde_json::Value = serde_json::from_str(response).unwrap();
            return Ok(crate::exec::Output {
                ok: true,
                stdout: fixture("comments-clean.json")
                    .replace(HEAD, pr["head"]["sha"].as_str().unwrap()),
                stderr: String::new(),
            });
        }
        if args
            .last()
            .is_some_and(|a| a == "repos/hhenson/hgl-ai/pulls/7")
            && !args.iter().any(|a| a.contains("v3.diff"))
        {
            let body = if posts(&self.gh, "merge-async") != 0 {
                &self.merged
            } else if posts(&self.gh, "update-branch") != 0
                && self.lagged.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                &self.updated
            } else {
                &self.open
            };
            return Ok(crate::exec::Output {
                ok: true,
                stdout: body.clone(),
                stderr: String::new(),
            });
        }
        self.gh.exec(args, stdin).await
    }
}

#[tokio::test]
async fn delegated_landing_finishes_its_own_branch_update() {
    let repo = "hgl-ai";
    let checkout = tempfile::tempdir().unwrap();
    let path = checkout.path();
    git(path, &["init", "-q", "-b", "main"]);
    git(path, &["commit", "--allow-empty", "-qm", "base"]);
    git(path, &["checkout", "-qb", "pr"]);
    std::fs::write(path.join("pr"), "pr").unwrap();
    git(path, &["add", "pr"]);
    git(path, &["commit", "-qm", "pr"]);
    let head = git(path, &["rev-parse", "HEAD"]);
    git(path, &["checkout", "-q", "main"]);
    std::fs::write(path.join("base"), "base").unwrap();
    git(path, &["add", "base"]);
    git(path, &["commit", "-qm", "main"]);
    let main = git(path, &["rev-parse", "HEAD"]);
    git(path, &["checkout", "-q", "pr"]);
    git(path, &["merge", "--no-edit", "main"]);
    let updated = git(path, &["rev-parse", "HEAD"]);
    // Same parents, but a tree containing additional changes.
    std::fs::write(path.join("pr"), "changed").unwrap();
    git(path, &["commit", "-qam", "changed", "--amend"]);
    let unrelated = git(path, &["rev-parse", "HEAD"]);
    git(path, &["branch", "clean-update", &updated]);

    let mut s = settings();
    s.clone_url = path.to_str().unwrap().into();
    s.receipt_carry_url.clone_from(&s.clone_url);
    s.repos = vec![repo.into()];
    s.pins.clear();
    let gate = s.gates.get_mut(repo).unwrap();
    gate.checks = vec!["lint".into()];
    gate.verdicts.clear();
    let opts = land::LandOpts {
        gate: crate::gate::Opts {
            pinned_main: Some(main.as_bytes().try_into().unwrap()),
            ..Default::default()
        },
        interval: Duration::from_millis(5),
        timeout: Duration::from_secs(30),
        notify: false,
        comment: false,
        ..Default::default()
    };
    for (candidate, restart) in [(&updated, false), (&unrelated, false), (&updated, true)] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        clean_gate_receipt(&b, &s, repo, &head, &main).await;
        let pr = |sha: &str| tiered_pr(&s, sha, &main, &["tier-1"]).to_string();
        let files = r#"{"ahead_by":1,"files":[{"filename":"docs/help.md","status":"modified","additions":1,"deletions":0}]}"#;
        let approval = serde_json::json!({"user":{"login":"hhenson"},"state":"APPROVED","commit_id":candidate,"id":12});
        let tree = git(path, &["rev-parse", &format!("{candidate}^{{tree}}")]);
        let gh = FakeGh::default()
            .on("git/ref/heads/main", &serde_json::json!({"object":{"sha":main}}).to_string())
            .on(
                &format!("git/commits/{TEST_MERGE}"),
                &serde_json::json!({"parents":[{"sha":main},{"sha":candidate}]}).to_string(),
            )
            .on("git/commits/", &serde_json::json!({"sha":candidate, "tree":{"sha":tree}, "parents":[{"sha":head},{"sha":main}]}).to_string())
            .on("pulls/7/files", &fixture("pr-files.json"))
            .on("v3.diff", &fixture("pr.diff"))
            .on("/events?per_page=100", "[]")
            .on("issues/980", r#"{"number":980,"labels":[],"repository_url":"https://api.github.com/repos/hhenson/hgl-ai"}"#)
            .on("closingIssuesReferences", r#"{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#)
            .on("reviewThreads", r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#)
            .on(&format!("compare/{candidate}...{main}"), r#"{"ahead_by":0}"#)
            .on("compare/", files)
            .on(&format!("commits/{candidate}/check-runs"), &serde_json::json!({"total_count":1,"check_runs":[{"id":1,"head_sha":candidate,"name":"lint","status":"completed","conclusion":"success"}]}).to_string())
            .on("/status?per_page", r#"{"total_count":0,"statuses":[]}"#)
            .on("update-branch", "{}")
            .on("reviews?per_page", "[]")
            .on("-X POST repos/hhenson/hgl-ai/pulls/7/reviews", &approval.to_string())
            .on("merge-async", MERGED_ASYNC);
        let gh = BehindPr {
            gh,
            open: pr(&head),
            updated: pr(candidate),
            merged: fixture("pr-merged.json").replace(HEAD, candidate),
            lagged: restart.into(),
        };
        let result = if restart {
            let first = land::merge_once(&gh, &s, &b, repo, 7, &head, &opts)
                .await
                .unwrap();
            assert_eq!(first.outcome.kind(), crate::gate::Kind::Updated);
            land::merge_once(&gh, &s, &bus(&h).await, repo, 7, &head, &opts).await
        } else {
            let first = land::land(&gh, &s, &b, repo, 7, &head, &opts)
                .await
                .unwrap();
            assert_eq!(
                first.outcome.kind(),
                crate::gate::Kind::Wait,
                "{}",
                first.outcome.line
            );
            assert!(first.outcome.line.contains("waiting for branch update"));
            assert!(b.lock_get("lock.land.hgl-ai").await.unwrap().is_none());
            land::land(&gh, &s, &b, repo, 7, &head, &opts).await
        }
        .unwrap();
        assert_eq!(posts(&gh.gh, "update-branch"), 1, "{}", result.outcome.line);
        if candidate == &unrelated {
            assert_eq!(result.outcome.kind(), crate::gate::Kind::Blocked);
            assert!(
                result.outcome.line.contains("helper target changed"),
                "{}",
                result.outcome.line
            );
            assert_eq!(posts(&gh.gh, "/reviews"), 0);
            assert_eq!(posts(&gh.gh, "merge-async"), 0);
            continue;
        }
        assert_eq!(
            result.outcome.kind(),
            crate::gate::Kind::Merged,
            "{}",
            result.outcome.line
        );
        assert_eq!(result.outcome.head(), updated);
        assert_eq!(result.outcome.merge_commit(), Some(MERGE));
        let inputs = gh.gh.inputs.lock().unwrap();
        for (endpoint, field) in [("/reviews", "commit_id"), ("merge-async", "sha")] {
            let sent: Vec<_> = inputs
                .iter()
                .filter(|(path, _)| path.contains(endpoint))
                .collect();
            assert_eq!(sent.len(), 1);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&sent[0].1).unwrap()[field],
                updated
            );
        }
    }
}

async fn delegated_build_rig() -> Option<(GateRig, Bus)> {
    use hgl_ai_install::{
        nats::Auth,
        users::{Registry, Role},
    };
    let mut users = Registry::default();
    let lander = users.issue("lander", Role::Seat, false).unwrap();
    let builder = users.issue("builder", Role::Builder, false).unwrap();
    let admin = users.issue("admin", Role::Admin, false).unwrap();
    let h = hub_with_auth(&Auth::Users(&users))?;
    let connect = async |credential: &str| {
        Bus::connect_with(&h.url, hgl_ai_bus::parse_credential(credential).unwrap())
            .await
            .unwrap()
    };
    let (admin, builder, lander) = (
        connect(&admin).await,
        connect(&builder).await,
        connect(&lander).await,
    );
    admin.provision().await.unwrap();
    Some((GateRig::with_hub(h, admin, Some(builder), 1).await, lander))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delegated_landing_returns_each_wait_and_merges_on_a_fresh_attempt() {
    let Some((r, lander)) = Box::pin(delegated_build_rig()).await else {
        return;
    };
    let repo = "hgl-ai";
    let mut s = settings();
    s.pins.clear();
    let rules = s.gates.get_mut(repo).unwrap();
    rules.verdicts = vec![r.name.into()];
    rules.checks = vec!["lint".into()];
    rules.hosted = hgl_ai_config::github::HostedChecks::Required;
    let (head, main) = (&r.head, &r.m1);
    clean_gate_receipt(&r.b, &s, repo, head, main).await;
    let rev = hgl_ai_build::store::recipe_put(&r.b, &GATE_RECIPE.replace("demo", repo), None)
        .await
        .unwrap()
        .1;
    let key = hgl_ai_proto::build::verdict_key(repo, 7, r.name, head, main, rev);
    assert!(r.b.verdict_get(&key).await.unwrap().is_none());
    let now = hgl_ai_proto::utc_now_stamp();
    r.b.state_put(
        state::KEY_PRS,
        &format!("# read {now}\n{repo}\t7\t{head}\topen\tnone\t0\tfail\t{now}"),
    )
    .await
    .unwrap();
    let pr = tiered_pr(&s, head, main, &["tier-1"]).to_string();
    let files = r#"{"ahead_by":0,"files":[{"filename":"tests/help.rs","status":"modified","additions":1,"deletions":0}]}"#;
    let approval =
        serde_json::json!({"user":{"login":"hhenson"},"state":"APPROVED","commit_id":head,"id":12});
    let gh = FakeGh::default()
        .on("git/ref/heads/main", &serde_json::json!({"object":{"sha":main}}).to_string())
        .on("pulls/7/files", &fixture("pr-files.json"))
        .on("v3.diff", &fixture("pr.diff"))
        .on("/events?per_page=100", "[]")
        .on("issues/980", r#"{"number":980,"labels":[],"repository_url":"https://api.github.com/repos/hhenson/hgl-ai"}"#)
        .on("closingIssuesReferences", r#"{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#)
        .once("reviewThreads", r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[{"id":"PRRT_land_2","isResolved":false}]}}}}}"#)
        .on("reviewThreads", r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#)
        .on("compare/", files)
        .once("check-runs", &serde_json::json!({"total_count":1,"check_runs":[{"id":1,"head_sha":head,"name":"lint","status":"in_progress","conclusion":null}]}).to_string())
        .on("check-runs", &serde_json::json!({"total_count":1,"check_runs":[{"id":1,"head_sha":head,"name":"lint","status":"completed","conclusion":"success"}]}).to_string())
        .on("/status?per_page", r#"{"total_count":0,"statuses":[]}"#)
        .on("reviews?per_page", "[]")
        .on("-X POST repos/hhenson/hgl-ai/pulls/7/reviews", &approval.to_string())
        .on("merge-async", MERGED_ASYNC);
    let gh = BehindPr {
        gh,
        open: pr.clone(),
        updated: pr,
        merged: fixture("pr-merged.json").replace(HEAD, head),
        lagged: false.into(),
    };
    let opts = land::LandOpts {
        gate: crate::gate::Opts {
            pinned_main: Some(main.as_bytes().try_into().unwrap()),
            ..Default::default()
        },
        interval: Duration::from_secs(90),
        timeout: Duration::from_secs(120),
        notify: false,
        comment: false,
        ..Default::default()
    };
    let land = async || {
        // Each controller retry starts a new helper with no in-memory build requests.
        let opts = land::LandOpts {
            builds: Some(std::sync::Arc::new(controller_builds())),
            ..opts.clone()
        };
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            Box::pin(land::land(&gh, &s, &lander, repo, 7, head, &opts)),
        )
        .await
        .expect("no gate retry sleep")
        .unwrap();
        assert!(lander.lock_get("lock.land.hgl-ai").await.unwrap().is_none());
        result
    };
    let table = land().await;
    assert_eq!(table.outcome.kind(), crate::gate::Kind::Wait);
    assert!(
        table.outcome.line.contains("a check failed"),
        "{}",
        table.outcome.line
    );
    r.b.state_del(state::KEY_PRS).await.unwrap();
    let blocked = land().await;
    assert_eq!(blocked.outcome.kind(), crate::gate::Kind::Blocked);
    assert!(blocked.outcome.line.contains("unresolved threads"));
    assert!(r.b.build_keys("run.").await.unwrap().is_empty());
    let building = land().await;
    assert_eq!(building.outcome.kind(), crate::gate::Kind::Wait);
    assert!(
        building.outcome.line.contains("asked "),
        "{}",
        building.outcome.line
    );
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if r.b
                .verdict_get(&key)
                .await
                .unwrap()
                .is_some_and(|entry| entry.value.starts_with(&format!("{head} {main} pass ")))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("builder wrote the passing verdict");
    let checking = land().await;
    assert_eq!(checking.outcome.kind(), crate::gate::Kind::Wait);
    assert!(
        checking.outcome.line.contains("lint"),
        "{}",
        checking.outcome.line
    );
    assert_eq!(posts(&gh.gh, "/reviews"), 0);
    assert_eq!(posts(&gh.gh, "merge-async"), 0);
    let merged = land().await;
    assert_eq!(
        merged.outcome.merge_commit(),
        Some(MERGE),
        "{}",
        merged.outcome.line
    );
    let verdict = r.b.verdict_get(&key).await.unwrap().unwrap();
    assert!(verdict.value.starts_with(&format!("{head} {main} pass ")));
    assert_eq!(r.b.build_keys("run.").await.unwrap().len(), 1);
    assert_eq!(posts(&gh.gh, "/reviews"), 1);
    assert_eq!(posts(&gh.gh, "merge-async"), 1);
    r.stop().await;
}

#[tokio::test]
async fn activate_recipes_imports_only_touched_recipes_and_preserves_overrides() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let override_rev = b
        .build_put("recipe.alpha", b"intentional-override")
        .await
        .unwrap();
    let old_beta_rev = b.build_put("recipe.beta", b"old-beta").await.unwrap();
    let beta_recipe = "repo = 'beta'\n[[step]]\nname = 'test'\nrun = 'true'\n";
    let mut s = settings();
    s.repos = vec!["hgl-ai".into(), "alpha".into(), "beta".into()];
    let parent = "a".repeat(40);
    let gh = FakeGh::default()
        .on(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha":MERGE}}).to_string(),
        )
        .on(
            &format!("git/commits/{MERGE}"),
            &serde_json::json!({"parents": [{"sha": parent}]}).to_string(),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={MERGE}"),
            &config_file('1', LAND_RECIPE),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={parent}"),
            &config_file('1', LAND_RECIPE),
        )
        .on(
            &format!("contents/recipes/beta.toml?ref={MERGE}"),
            &config_file('2', beta_recipe),
        )
        .on(
            &format!("contents/recipes/beta.toml?ref={parent}"),
            &config_file('3', "old-beta"),
        );

    let forge = crate::forge::for_repo(&gh, &s, "hgl-ai").unwrap();
    let report = activate_recipes(&forge, &s, &b, "hgl-ai", MERGE, Default::default())
        .await
        .unwrap();
    assert!(!report.unchanged);
    assert_eq!(report.main.as_deref(), Some(MERGE));
    assert_eq!(report.imported.len(), 1);
    assert_eq!(report.imported[0].repo, "beta");
    assert_eq!(report.imported[0].key, "recipe.beta");
    assert!(report.imported[0].revision > old_beta_rev);

    let alpha = b.build_get("recipe.alpha").await.unwrap().unwrap();
    assert_eq!(alpha.revision, override_rev);
    assert_eq!(alpha.value, b"intentional-override");

    let beta = b.build_get("recipe.beta").await.unwrap().unwrap();
    assert_eq!(beta.value, beta_recipe.as_bytes());
    assert_eq!(beta.revision, report.imported[0].revision);
}

#[tokio::test]
async fn activate_recipes_refuses_missing_builder_tools_before_writing_unless_overridden() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let original = b.build_put("recipe.alpha", b"original").await.unwrap();
    let mut builder: hgl_ai_proto::build::BuilderRecord =
        serde_json::from_value(serde_json::json!({
            "label": "linux-a",
            "inbox": "builder-linux-a",
            "platform": "linux",
            "executor": "local",
            "reachable": true,
            "state": "active",
            "slots": 1,
            "busy": 0,
            "toolchains": {"git": "fixture version"},
            "missing_toolchains": ["nats-server"],
            "updated_at": hgl_ai_proto::utc_now_stamp()
        }))
        .unwrap();
    b.builder_put(&builder).await.unwrap();

    let recipe =
        "repo = 'alpha'\n[[step]]\nname = 'test'\nrun = 'true'\nneeds = ['tool:nats-server']\n";
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let parent = "a".repeat(40);
    let gh = FakeGh::default()
        .on(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha":MERGE}}).to_string(),
        )
        .on(
            &format!("git/commits/{MERGE}"),
            &serde_json::json!({"parents": [{"sha": parent}]}).to_string(),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={MERGE}"),
            &config_file('b', recipe),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={parent}"),
            &config_file('c', "old"),
        );
    let forge = crate::forge::for_repo(&gh, &s, "alpha").unwrap();

    let error = activate_recipes(&forge, &s, &b, "alpha", MERGE, Default::default())
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("recipe alpha was not activated"), "{error}");
    assert!(error.contains("builder linux-a (linux)"), "{error}");
    assert!(error.contains("steps test"), "{error}");
    assert!(error.contains("sudo apt install nats-server"), "{error}");
    assert!(error.contains("--allow-missing"), "{error}");
    let current = b.build_get("recipe.alpha").await.unwrap().unwrap();
    assert_eq!(current.revision, original);
    assert_eq!(current.value, b"original");

    let report = activate_recipes(&forge, &s, &b, "alpha", MERGE, ALLOW_MISSING)
        .await
        .unwrap();
    assert_eq!(report.missing_tools.len(), 1);
    assert_eq!(report.missing_tools[0].builder, "linux-a");
    assert_eq!(report.missing_tools[0].missing[0].name, "nats-server");
    let active = b.build_get("recipe.alpha").await.unwrap().unwrap();
    assert_eq!(active.value, recipe.as_bytes());
    assert_eq!(active.revision, report.imported[0].revision);

    let confirmed = activate_recipes(&forge, &s, &b, "alpha", MERGE, Default::default())
        .await
        .unwrap();
    assert!(confirmed.missing_tools.is_empty());
    assert_eq!(confirmed.imported[0].revision, active.revision);
    let unchanged = b.build_get("recipe.alpha").await.unwrap().unwrap();
    assert_eq!(unchanged.revision, active.revision);
    assert_eq!(unchanged.value, recipe.as_bytes());

    // A legacy advertisement has versions but no record of failed lookups. An
    // unknown tool must also allow a changed recipe through the activation gate.
    b.build_put("recipe.alpha", b"original").await.unwrap();
    builder.missing_toolchains.clear();
    b.builder_put(&builder).await.unwrap();
    let report = activate_recipes(&forge, &s, &b, "alpha", MERGE, Default::default())
        .await
        .unwrap();
    assert!(report.missing_tools.is_empty());
    let active = b.build_get("recipe.alpha").await.unwrap().unwrap();
    assert_eq!(active.value, recipe.as_bytes());
    assert_eq!(active.revision, report.imported[0].revision);
}

fn old_builder() -> hgl_ai_proto::build::BuilderRecord {
    serde_json::from_value(serde_json::json!({
        "label": "linux-a",
        "running_version": "2026.12.8",
        "inbox": "builder-linux-a",
        "platform": "linux",
        "executor": "local",
        "reachable": true,
        "state": "active",
        "slots": 1,
        "busy": 0,
        "toolchains": {"git": "fixture version"},
        "missing_toolchains": ["nats-server"],
        "updated_at": hgl_ai_proto::utc_now_stamp()
    }))
    .unwrap()
}

#[tokio::test]
async fn activate_recipes_preflights_every_pending_recipe_and_retries_after_reader_upgrade() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let alpha_before = b.build_put("recipe.alpha", b"old-alpha").await.unwrap();
    let beta_before = b.build_put("recipe.beta", b"old-beta").await.unwrap();
    let mut builder = old_builder();
    b.builder_put(&builder).await.unwrap();

    let alpha = "repo = 'alpha'\n[[step]]\nname = 'test'\nrun = 'true'\nneeds = ['tool:git']\n";
    let beta = "repo = 'beta'\n[[step]]\nname = 'test'\nrun = 'true'\nparallel_safe = true\nneeds = ['tool:nats-server']\n";
    let mut s = settings();
    s.repos = vec!["hgl-ai".into(), "alpha".into(), "beta".into()];
    let parent = "a".repeat(40);
    let gh = FakeGh::default()
        .on(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha":MERGE}}).to_string(),
        )
        .on(
            &format!("git/commits/{MERGE}"),
            &serde_json::json!({"parents": [{"sha": parent}]}).to_string(),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={MERGE}"),
            &config_file('b', alpha),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={parent}"),
            &config_file('c', "old-alpha"),
        )
        .on(
            &format!("contents/recipes/beta.toml?ref={MERGE}"),
            &config_file('d', beta),
        )
        .on(
            &format!("contents/recipes/beta.toml?ref={parent}"),
            &config_file('e', "old-beta"),
        );
    let forge = crate::forge::for_repo(&gh, &s, "hgl-ai").unwrap();
    let error = activate_recipes(&forge, &s, &b, "hgl-ai", MERGE, ALLOW_MISSING)
        .await
        .unwrap_err()
        .to_string();
    for expected in [
        "recipe beta was not activated",
        "linux-a",
        "2026.12.8",
        "parallel_safe",
        "--allow-old-readers",
    ] {
        assert!(error.contains(expected), "{error}");
    }
    let override_readers = RecipeOverrides {
        allow_old_readers: true,
        ..Default::default()
    };
    let error = activate_recipes(&forge, &s, &b, "hgl-ai", MERGE, override_readers)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("tool:nats-server"), "{error}");
    builder.missing_toolchains.clear();
    builder.running_version.clear();
    b.builder_put(&builder).await.unwrap();
    let error = activate_recipes(&forge, &s, &b, "hgl-ai", MERGE, Default::default())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("unreported") && error.contains("parallel_safe"),
        "{error}"
    );
    for (key, revision, value) in [
        ("recipe.alpha", alpha_before, b"old-alpha".as_slice()),
        ("recipe.beta", beta_before, b"old-beta".as_slice()),
    ] {
        let current = b.build_get(key).await.unwrap().unwrap();
        assert_eq!(current.revision, revision, "{key}");
        assert_eq!(current.value, value, "{key}");
    }
    assert!(b.build_get("recipe.hgl-ai").await.unwrap().is_none());

    builder.running_version = "2026.12.9".into();
    b.builder_put(&builder).await.unwrap();
    let report = activate_recipes(&forge, &s, &b, "hgl-ai", MERGE, Default::default())
        .await
        .unwrap();
    assert!(report.old_readers.is_empty());
    assert_eq!(report.imported.len(), 2);
    assert_eq!(
        b.build_get("recipe.alpha").await.unwrap().unwrap().value,
        alpha.as_bytes()
    );
    assert_eq!(
        b.build_get("recipe.beta").await.unwrap().unwrap().value,
        beta.as_bytes()
    );
}

#[tokio::test]
async fn activate_recipes_skips_unchanged_and_superseded_main_without_rollback() {
    for unchanged in [true, false] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let active = b
            .build_put("recipe.alpha", b"active-override")
            .await
            .unwrap();
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        let parent = "a".repeat(40);
        let main = "f".repeat(40);
        let gh = FakeGh::default()
            .on(
                "git/ref/heads/main",
                &serde_json::json!({"object":{"sha":main}}).to_string(),
            )
            .on(
                &format!("git/commits/{MERGE}"),
                &serde_json::json!({"parents": [{"sha": parent}]}).to_string(),
            )
            .on(
                &format!("contents/recipes/alpha.toml?ref={MERGE}"),
                &config_file('b', LAND_RECIPE),
            )
            .on(
                &format!("contents/recipes/alpha.toml?ref={parent}"),
                &config_file(if unchanged { 'b' } else { 'c' }, LAND_RECIPE),
            )
            .on(
                &format!("contents/recipes/alpha.toml?ref={main}"),
                &config_file('d', "newer recipe"),
            )
            .on(
                &format!("compare/{MERGE}...{main}"),
                r#"{"status":"ahead"}"#,
            );

        let forge = crate::forge::for_repo(&gh, &s, "alpha").unwrap();
        let report = activate_recipes(&forge, &s, &b, "alpha", MERGE, Default::default())
            .await
            .unwrap();
        assert!(report.unchanged);
        assert!(report.imported.is_empty());
        let current = b.build_get("recipe.alpha").await.unwrap().unwrap();
        assert_eq!(current.revision, active);
        assert_eq!(current.value, b"active-override");
    }
}

#[tokio::test]
async fn activate_recipes_fails_closed_on_invalid_toml_wrong_repo_and_cas_conflict() {
    use crate::exec::{Gh, Output};

    for bad_body in [
        "repo = 'alpha'\n[[step",
        "repo = 'other'\n[[step]]\nname = 'test'\nrun = 'true'\n",
    ] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let rev = b.build_put("recipe.alpha", b"original").await.unwrap();
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        let parent = "a".repeat(40);
        let gh = FakeGh::default()
            .on(
                "git/ref/heads/main",
                &serde_json::json!({"object":{"sha":MERGE}}).to_string(),
            )
            .on(
                &format!("git/commits/{MERGE}"),
                &serde_json::json!({"parents": [{"sha": parent}]}).to_string(),
            )
            .on(
                &format!("contents/recipes/alpha.toml?ref={MERGE}"),
                &config_file('b', bad_body),
            )
            .on(
                &format!("contents/recipes/alpha.toml?ref={parent}"),
                &config_file('c', "old"),
            );
        let forge = crate::forge::for_repo(&gh, &s, "alpha").unwrap();
        assert!(
            activate_recipes(&forge, &s, &b, "alpha", MERGE, Default::default())
                .await
                .is_err()
        );
        let current = b.build_get("recipe.alpha").await.unwrap().unwrap();
        assert_eq!(current.revision, rev);
        assert_eq!(current.value, b"original");
    }

    struct ConcurrentWrite<'a> {
        gh: FakeGh,
        other: &'a Bus,
    }
    impl Gh for ConcurrentWrite<'_> {
        async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> crate::Result<Output> {
            if args.join(" ").contains(CONFIG_MAIN_REQUEST) {
                self.other
                    .build_put("recipe.alpha", b"concurrent-writer")
                    .await
                    .unwrap();
            }
            self.gh.exec(args, stdin).await
        }
    }

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    b.build_put("recipe.alpha", b"original").await.unwrap();
    let other = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let parent = "a".repeat(40);
    let gh = FakeGh::default()
        .on(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha":MERGE}}).to_string(),
        )
        .on(
            &format!("git/commits/{MERGE}"),
            &serde_json::json!({"parents": [{"sha": parent}]}).to_string(),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={MERGE}"),
            &config_file('b', LAND_RECIPE),
        )
        .on(
            &format!("contents/recipes/alpha.toml?ref={parent}"),
            &config_file('c', "old"),
        );
    let gh = ConcurrentWrite { gh, other: &other };
    let forge = crate::forge::for_repo(&gh, &s, "alpha").unwrap();
    assert!(
        activate_recipes(&forge, &s, &b, "alpha", MERGE, Default::default())
            .await
            .is_err()
    );
    let current = b.build_get("recipe.alpha").await.unwrap().unwrap();
    assert_eq!(current.value, b"concurrent-writer");
}

/// hgl-ai#1925: ordinary and generated carry pass their selected carry proof's ancestors
/// to Forgejo's final `check_findings` preflight so a bot P0/P1 thread opened after gate
/// evaluation refuses the landing and leaves `main` untouched.
#[tokio::test]
async fn forgejo_landing_rechecks_ordinary_and_generated_carry_ancestors_before_merge() {
    use crate::forge::http::{Method, Reply};
    use crate::testutil::forgejo::{Hook, git::Repos};
    use hgl_ai_proto::{Family, ReviewReceipt, Verdict};
    use serde_json::json;

    let install_thread_hook = |fx: &crate::testutil::forgejo::Fixture,
                               repo: &str,
                               ancestor: String,
                               head: String,
                               bot: String| {
        let api = std::sync::Arc::downgrade(&fx.api);
        let full = fx.s.full(repo);
        fx.api.on(
            Method::Get,
            "pulls/7/reviews",
            1,
            Hook::After(Box::new(move |reply: Reply| {
                let api = api.upgrade().unwrap();
                api.repo(&full).reviews.push((
                    7,
                    json!({
                        "id": 9001,
                        "comments_count": 1,
                        "state": "COMMENT",
                        "user": {"login": bot},
                        "commit_id": ancestor
                    }),
                    json!({
                        "id": 9002,
                        "path": "b.txt",
                        "position": 1,
                        "original_position": 0,
                        "body": "![P1 Badge](badge) Finding opened after evaluation",
                        "user": {"login": bot},
                        "created_at": "2026-12-12T00:00:00Z",
                        "original_commit_id": ancestor,
                        "commit_id": head
                    }),
                ));
                Ok(reply)
            })),
        );
    };

    // 1. Ordinary carry (`hgl-ai`): `reviewed` -> docs-only merge of `main` -> `head`.
    {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let repos = std::sync::Arc::new(Repos::new());
        let reviewed = repos.head(7);
        git(&repos.work, &["switch", "main"]);
        std::fs::write(repos.work.join("docs.md"), "docs\n").unwrap();
        git(&repos.work, &["add", "docs.md"]);
        git(&repos.work, &["commit", "-qm", "docs"]);
        let main = git(&repos.work, &["rev-parse", "HEAD"]);
        git(&repos.work, &["checkout", "-qb", "pr-7", &reviewed]);
        git(&repos.work, &["merge", "--no-edit", "main"]);
        let head = git(&repos.work, &["rev-parse", "HEAD"]);
        git(
            &repos.work,
            &[
                "push",
                "-q",
                repos.forge.to_str().unwrap(),
                "main:refs/heads/main",
                &format!("{head}:refs/pull/7/head"),
            ],
        );
        git(
            &repos.work,
            &[
                "push",
                "-q",
                repos.mirror.to_str().unwrap(),
                "main:refs/heads/main",
            ],
        );

        let mut fx = crate::testutil::forgejo::Fixture::new(&["hgl-ai"]);
        fx.s.pins.clear();
        fx.s.clone_url = repos.forge.display().to_string();
        fx.s.receipt_carry_url.clone_from(&fx.s.clone_url);
        fx.s.resolved_repos.get_mut("hgl-ai").unwrap().clone_url = fx.s.clone_url.clone();
        fx.s.landing_mirrors
            .insert("hgl-ai".into(), repos.mirror.display().to_string());
        let cred = fx.s.repo_credentials.get_mut("hgl-ai").unwrap();
        cred.role = Some("lander".into());
        cred.landing_token_file.clone_from(&cred.token_file);
        {
            let gate = fx.s.gates.get_mut("hgl-ai").unwrap();
            gate.verdicts.clear();
            gate.checks.clear();
        }
        fx.api.set(|r| {
            r.local = Some(repos.clone());
            r.main = main.clone();
            r.issue(980);
            let pr = r.pull(7, &head);
            pr.branch = Some("codex/980-format-patterns".into());
            pr.base = Some(main.clone());
            pr.diff = crate::testutil::forgejo::git::git(&repos.forge, &["diff", &main, &head]);
            pr.diff.push('\n');
            pr.files = vec![
                json!({"filename": "b.txt", "status": "added", "additions": 1, "deletions": 0}),
            ];
            r.set_labels(7, &["tier-2"]);
        });

        register_pr_author(&b, "hgl-ai").await;
        crate::authors::record(&b, "hgl-ai", 980, [980], [Family::Kimi])
            .await
            .unwrap();
        crate::authors::record(&b, "hgl-ai", 7, [980], [Family::Kimi])
            .await
            .unwrap();
        let mut receipt: ReviewReceipt = serde_json::from_str(&fixture("receipt.json")).unwrap();
        receipt.repo = "hgl-ai".into();
        receipt.head.clone_from(&reviewed);
        receipt.main.clone_from(&main);
        receipt.family = Family::Claude;
        receipt.verdict = Verdict::Clean;
        let mut note = Note::new(
            receipt.reviewer.clone(),
            fx.s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&receipt).unwrap(),
        );
        note.repo = Some("hgl-ai".into());
        note.issue = 7;
        note.head = Some(reviewed.clone());
        b.send(&note).await.unwrap();

        install_thread_hook(
            &fx,
            "hgl-ai",
            reviewed,
            head.clone(),
            fx.s.review_bot.clone(),
        );
        let lock = crate::lock::LandLock::acquire(&b, "hgl-ai", "test", Duration::ZERO)
            .await
            .unwrap();
        let out = fx
            .run(async {
                let pr = crate::gate::fetch_pr(&fx.gh, &fx.s, "hgl-ai", 7)
                    .await
                    .unwrap();
                Box::pin(crate::gate::evaluate(
                    &fx.gh,
                    &fx.s,
                    Some(&b),
                    "hgl-ai",
                    7,
                    &head,
                    pr,
                    &crate::gate::Opts::default(),
                    true,
                    Some(&lock),
                    None,
                ))
                .await
                .unwrap()
            })
            .await;
        lock.release().await;
        assert_eq!(out.kind(), crate::gate::Kind::Blocked, "{}", out.line);
        assert!(
            out.line.contains("unresolved review finding(s) at landing"),
            "{}",
            out.line
        );
        assert_eq!(repos.main(), main);
        assert_eq!(repos.mirror_main(), main);
    }

    // 2. Generated carry (`alpha`): `reviewed` -> commit changing declared `g.txt` -> `head`.
    {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let (mut fx, repos) = super::forgejo::mergeable();
        let main = repos.base.clone();
        let reviewed = repos.head(7);
        git(&repos.work, &["checkout", "-qb", "pr-7", &reviewed]);
        std::fs::write(repos.work.join("g.txt"), "generated\n").unwrap();
        git(&repos.work, &["add", "g.txt"]);
        git(&repos.work, &["commit", "-qm", "generated"]);
        let head = git(&repos.work, &["rev-parse", "HEAD"]);
        let tree = git(&repos.work, &["rev-parse", &format!("{head}^{{tree}}")]);
        git(
            &repos.work,
            &[
                "push",
                "-q",
                repos.forge.to_str().unwrap(),
                &format!("{head}:refs/pull/7/head"),
            ],
        );
        {
            let gate = fx.s.gates.entry("alpha".into()).or_default();
            gate.verdicts = vec!["linux".into()];
            gate.checks.clear();
        }
        fx.api.set(|r| {
            let pr = r.pulls.get_mut(&7).unwrap();
            pr.head.clone_from(&head);
            pr.diff = crate::testutil::forgejo::git::git(&repos.forge, &["diff", &main, &head]);
            pr.diff.push('\n');
            pr.files = vec![
                json!({"filename": "b.txt", "status": "added", "additions": 1, "deletions": 0}),
                json!({"filename": "g.txt", "status": "added", "additions": 1, "deletions": 0}),
            ];
        });

        let recipe = format!(
            "{}[[generated]]\nstep = \"check\"\npaths = [\"g.txt\"]\n",
            GATE_RECIPE.replace("demo", "alpha")
        );
        let (_, rev) = hgl_ai_build::store::recipe_put(&b, &recipe, None)
            .await
            .unwrap();
        let mut summary: hgl_ai_proto::build::Summary = serde_json::from_value(json!({
            "v": 1,
            "id": "b-gen-1",
            "repo": "alpha",
            "head": head,
            "base": main,
            "tree": tree,
            "host": "linux-a",
            "platform": "linux",
            "executor": "local",
            "status": "pass",
            "steps": [{"name": "check", "status": "pass", "selection": "full"}],
            "started_at": "2026-12-12T00:00:00Z",
            "ended_at": "2026-12-12T00:00:01Z",
            "log_dir": ""
        }))
        .unwrap();
        summary.recipe_rev = Some(rev);
        hgl_ai_build::store::run_put(&b, &summary).await.unwrap();
        let vkey = hgl_ai_proto::build::verdict_key("alpha", 7, "linux", &head, &main, rev);
        b.state_put(
            &vkey,
            &format!("{head} {main} pass b-gen-1 linux-a r{rev} tree={tree}"),
        )
        .await
        .unwrap();

        register_pr_author(&b, "alpha").await;
        crate::authors::record(&b, "alpha", 980, [980], [Family::Kimi])
            .await
            .unwrap();
        crate::authors::record(&b, "alpha", 7, [980], [Family::Kimi])
            .await
            .unwrap();
        let mut receipt: ReviewReceipt = serde_json::from_str(&fixture("receipt.json")).unwrap();
        receipt.repo = "alpha".into();
        receipt.head.clone_from(&reviewed);
        receipt.main.clone_from(&main);
        receipt.family = Family::Claude;
        receipt.verdict = Verdict::Clean;
        let mut note = Note::new(
            receipt.reviewer.clone(),
            fx.s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&receipt).unwrap(),
        );
        note.repo = Some("alpha".into());
        note.issue = 7;
        note.head = Some(reviewed.clone());
        b.send(&note).await.unwrap();

        install_thread_hook(
            &fx,
            "alpha",
            reviewed,
            head.clone(),
            fx.s.review_bot.clone(),
        );
        let lock = crate::lock::LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
            .await
            .unwrap();
        let out = fx
            .run(async {
                let pr = crate::gate::fetch_pr(&fx.gh, &fx.s, "alpha", 7)
                    .await
                    .unwrap();
                Box::pin(crate::gate::evaluate(
                    &fx.gh,
                    &fx.s,
                    Some(&b),
                    "alpha",
                    7,
                    &head,
                    pr,
                    &crate::gate::Opts::default(),
                    true,
                    Some(&lock),
                    None,
                ))
                .await
                .unwrap()
            })
            .await;
        lock.release().await;
        assert_eq!(out.kind(), crate::gate::Kind::Blocked, "{}", out.line);
        assert!(
            out.line.contains("unresolved review finding(s) at landing"),
            "{}",
            out.line
        );
        assert_eq!(repos.main(), main);
        assert_eq!(repos.mirror_main(), main);
    }
}
