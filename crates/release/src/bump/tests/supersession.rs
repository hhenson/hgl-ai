//! Restart bump planning from the same version journal the owner updates.
use super::*;
use crate::release_back::{
    store::{MemoryReleaseStore, ReleaseStore},
    version::VersionRecord,
};

struct Script {
    store: MemoryReleaseStore,
    working: ResolvedRepo,
    public: ResolvedRepo,
    pulls: FakeGh,
}

fn named(name: &str, prefix: &str) -> String {
    SEMVER_RELEASE
        .replace("[[release]]", &format!("[[release]]\nname='{name}'"))
        .replace("v{version}", &format!("{prefix}-v{{version}}"))
        .replace("VERSION", &format!("{name}/VERSION"))
        + "\nworkflows=['Ship']\n"
}

fn execution<'a>(config: &'a Config, name: &'a str, revision: u64) -> Execution<'a> {
    Execution {
        repo: "tool",
        name: Some(name),
        config,
        revision,
        today: NaiveDate::from_ymd_opt(2026, 1, 2).unwrap(),
        part: Some(Part::Patch),
        merge: None,
        merge_tap: false,
        interval: std::time::Duration::ZERO,
    }
}

fn imported(text: &str, revision: u64) -> hgl_ai_bus::BuildEntry {
    hgl_ai_bus::BuildEntry {
        revision,
        value: text.as_bytes().to_vec(),
        created: 0,
    }
}

impl Script {
    async fn new(superseded: bool) -> Self {
        let script = Self {
            store: MemoryReleaseStore::new(),
            working: ResolvedRepo::new(
                "tool",
                ForgeProvider::Forgejo,
                "team",
                "https://fork.example.test",
                "https://fork.example.test/api/v1",
                "https://fork.example.test/team/tool.git",
            ),
            public: settings().resolved_repo("tool"),
            pulls: FakeGh::default().fail("pulls?", "lookup failed"),
        };
        let prior = serde_json::from_value(json!({
            "name": "core", "base": MAIN, "current": "1.2.3", "next": "1.2.4", "tag": "core-v1.2.4",
            "target": TargetIdentity::of(&script.working), "public_target": TargetIdentity::of(&script.public),
            "revision": 1, "created": "2026-01-01T00:00:00Z", "merge_targets": [],
            "head": null, "pr": null, "landed": null, "tag_intent": false, "tagged": false,
            "report": null, "status_after": null, "done": superseded, "superseded": superseded
        })).unwrap();
        script.store.save_version("tool", &prior, 0).await.unwrap();
        script
    }

    async fn read(&self) -> (VersionRecord, u64) {
        self.store.load_version("tool").await.unwrap().unwrap()
    }

    async fn staged(pulls: FakeGh) -> Self {
        let mut script = Self::new(false).await;
        script.working = settings().resolved_repo("tool");
        script.pulls = pulls;
        let (mut prior, rev) = script.read().await;
        prior
            .rest
            .insert("target".into(), json!(TargetIdentity::of(&script.working)));
        prior.rest.insert("head".into(), json!("c".repeat(40)));
        script
            .store
            .save_version("tool", &prior, rev)
            .await
            .unwrap();
        script
    }

    async fn checkpoint(&self) -> Result<(execute::Checkpoint, u64)> {
        let (prior, rev) = self.read().await;
        let checkpoint = execute::Checkpoint::read(
            Some(&serde_json::to_vec(&prior).unwrap()),
            &settings(),
            &self.working,
            Some(&self.public),
        )?;
        Ok((checkpoint, rev))
    }

    async fn start(
        &self,
        base: &str,
        name: &str,
        text: &str,
        version: &str,
        part: Part,
    ) -> Result<VersionRecord> {
        let (mut checkpoint, mut rev) = self.checkpoint().await?;
        let s = settings();
        let config = Config::parse("tool", text).unwrap();
        let forge = forge::for_repo(&self.pulls, &s, "tool")?;
        checkpoint
            .intent_at_main(
                base,
                &execution(&config, name, 42),
                &forge,
                async || Ok(Some(imported(text, 42))),
                forge.version_file("tool", base, "release.toml"),
                async |record| {
                    let retired = serde_json::from_value(json!(record)).unwrap();
                    rev = self.store.save_version("tool", &retired, rev).await?;
                    Ok(())
                },
            )
            .await?;
        let entry = config.select("tool", Some(name))?;
        let req = PlanOpts {
            repo: "tool",
            merge: None,
            part: Some(part),
            ..opts(entry)
        };
        let gh = ReadOnly(
            FakeGh::default()
                .on("git/ref/heads/main", &main_ref(base))
                .on(
                    &format!("contents/{name}/VERSION?ref={base}"),
                    &file(version),
                )
                .on("/tags?per_page=100", "[]"),
        );
        let plan = plan(&gh, None, &s, req).await?;
        let record = checkpoint.start(plan, "2026-01-02T00:00:00Z".into())?;
        let next = serde_json::from_slice(&serde_json::to_vec(&record).unwrap()).unwrap();
        self.store.save_version("tool", &next, rev).await?;
        Ok(next)
    }
}

#[tokio::test]
async fn unpinned_legacy_supersession_still_excludes_the_version() {
    let script = Script::new(true).await;
    let (mut prior, rev) = script.read().await;
    prior.rest.remove("target");
    prior.rest.remove("public_target");
    script
        .store
        .save_version("tool", &prior, rev)
        .await
        .unwrap();
    let core = named("core", "core");
    for base in [MAIN, NEW_MAIN] {
        let err = script
            .start(base, "core", &core, "1.2.3", Part::Patch)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("superseded"), "{err}");
    }
    let next = script
        .start(NEW_MAIN, "core", &core, "1.2.4", Part::Patch)
        .await
        .unwrap();
    assert_eq!(next.next, "1.2.5");
}

#[tokio::test]
async fn a_restored_import_resumes_the_original_headless_intent() {
    check_restored_import(false).await;
}

#[tokio::test]
async fn a_restored_import_resumes_the_exact_staged_head() {
    check_restored_import(true).await;
}

async fn check_restored_import(staged: bool) {
    let core = named("core", "core");
    let changed = core.replace("Ship", "Other");
    let s = settings();
    let gh = FakeGh::default().on(&format!("contents/release.toml?ref={MAIN}"), &file(&core));
    let forge = forge::for_repo(&gh, &s, "tool").unwrap();
    for (revision, text, active, race) in [
        (3, &core, 3, false),
        (2, &changed, 2, false),
        (3, &core, 4, false),
        (3, &core, 3, true),
    ] {
        let script = if staged {
            Script::staged(FakeGh::default()).await
        } else {
            Script::new(false).await
        };
        let (mut original, rev) = script.read().await;
        let (mut checkpoint, expected) = script.checkpoint().await.unwrap();
        if race {
            if staged {
                original.rest.insert("pr".into(), json!(7));
            } else {
                original.rest.insert("head".into(), json!("c".repeat(40)));
            }
            script
                .store
                .save_version("tool", &original, rev)
                .await
                .unwrap();
        }
        let config = Config::parse("tool", text).unwrap();
        let result = checkpoint
            .intent_at_main(
                MAIN,
                &execution(&config, "core", revision),
                &forge,
                async || Ok(Some(imported(text, active))),
                forge.version_file("tool", MAIN, "release.toml"),
                async |record| {
                    let next = serde_json::from_value(json!(record)).unwrap();
                    script.store.save_version("tool", &next, expected).await?;
                    Ok(())
                },
            )
            .await;
        if race {
            assert!(matches!(
                result,
                Err(crate::Error::Bus(hgl_ai_bus::BusError::Conflict { .. }))
            ));
            assert_eq!(script.read().await.0, original);
        } else if revision == 2 || active != revision {
            let err = result.err().unwrap();
            assert!(
                err.to_string().contains("differs from release.toml"),
                "{err}"
            );
            assert_eq!(script.read().await, (original, rev));
        } else {
            let intent = result.unwrap().as_ref().unwrap();
            assert_eq!(intent.revision, revision);
            if staged {
                intent.check_staged_head(&"c".repeat(40)).unwrap();
                let err = intent.check_staged_head(&"d".repeat(40)).unwrap_err();
                assert!(err.to_string().contains("differs from the recorded head"));
            }
            let (resumed, written) = script.read().await;
            original.rest.insert("revision".into(), json!(revision));
            assert_eq!(resumed, original);
            assert!(written > rev);
        }
    }
}

#[tokio::test]
async fn enterprise_default_port_preserves_the_public_tag_namespace() {
    let enterprise = |port: &str, prefix: &str, api_prefix: &str| {
        let web = format!("https://forge.example.test{port}{prefix}");
        let target = ResolvedRepo::new(
            "tool",
            ForgeProvider::Github,
            "team",
            &web,
            format!("https://forge.example.test{port}{api_prefix}/api/v3"),
            format!("{web}/team/tool.git"),
        );
        resolved_git_url(&target).unwrap();
        target
    };
    let core = named("core", "core");
    let mut saved_target = enterprise("", "/group", "/group");
    saved_target.web_base = "https://forge.example.test/Group".into();
    resolved_git_url(&saved_target).unwrap();
    let original = enterprise("", "/group", "/group");
    let mut mixed_host = original.clone();
    mixed_host.clone_url = "https://Forge.example.test/group/team/tool.git".into();
    resolved_git_url(&mixed_host).unwrap();
    for (saved, port, prefix, api_prefix, excluded) in [
        (&mixed_host, "", "/group", "/Group", true),
        (&mixed_host, ":443", "/group", "/Group", true),
        // The raw digest cannot prove a case-only path change when the
        // original clone host spelling is unknown.
        (&mixed_host, ":443", "/Group", "/Group", true),
        (&mixed_host, ":443", "/other", "/other", false),
        (&mixed_host, ":8443", "/group", "/Group", false),
        (&original, ":443", "/group", "/group", true),
        (&original, ":443", "/group", "/Group", true),
        (&original, ":443", "/Group", "/group", true),
        (&original, ":443", "/Group", "/Group", false),
        (&original, ":8443", "/group", "/group", false),
        (&original, ":443", "/other", "/other", false),
        (&saved_target, ":443", "/group", "/Group", true),
        (&saved_target, ":443", "/Group", "/Group", false),
    ] {
        let mut script = Script::new(true).await;
        let (mut prior, rev) = script.read().await;
        prior
            .rest
            .insert("public_target".into(), json!(TargetIdentity::of(saved)));
        script
            .store
            .save_version("tool", &prior, rev)
            .await
            .unwrap();
        script.public = enterprise(port, prefix, api_prefix);
        let result = script
            .start(MAIN, "core", &core, "1.2.3", Part::Patch)
            .await;
        if excluded {
            let err = result.unwrap_err();
            assert!(err.to_string().contains("superseded"), "{err}");
        } else {
            assert_eq!(result.unwrap().tag, "core-v1.2.4");
        }
    }

    // A new journal pins the actual push path even when the web prefix
    // differs in case. Carry that pin through a replacement and restart.
    let mut script = Script::new(true).await;
    script.public = saved_target;
    script
        .start(MAIN, "core", &core, "1.2.3", Part::Patch)
        .await
        .unwrap();
    let (mut saved, rev) = script.read().await;
    saved.done = true;
    saved.superseded = true;
    saved.landed = Some(NEW_MAIN.into());
    script
        .store
        .save_version("tool", &saved, rev)
        .await
        .unwrap();
    script.public = enterprise(":443", "/group", "/Group");
    script
        .start(NEW_MAIN, "core", &core, "1.2.4", Part::Patch)
        .await
        .unwrap();
    let err = script
        .start(MAIN, "core", &core, "1.2.3", Part::Patch)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("superseded"), "{err}");
}

async fn check_retired_publication(script: &Script, renamed: &str, retired: &VersionRecord) {
    use crate::release_back::{
        port::{BoxFuture, providers_from_settings},
        promote::ReleaseAlerts,
        version::{VersionOpts, publish_pass},
    };
    use std::time::Duration;

    struct NoAlerts;
    impl ReleaseAlerts for NoAlerts {
        fn alert<'a>(&'a self, _: &'a str, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<()>> {
            panic!("retirement must not trigger a release alert")
        }
        fn evidence_window(&self) -> Duration {
            Duration::ZERO
        }
    }

    // A separate publish invocation reloads the removed release at the pinned base.
    let s = settings();
    let working = FakeGh::default().on(
        &format!("contents/release.toml?ref={MAIN}"),
        &file(&named("core", "core")),
    );
    let mut config = Config::parse("tool", renamed).unwrap();
    let plan = PublicationPlan::load(&working, &s, "tool", retired, &mut config, 42)
        .await
        .unwrap();
    let release = sources(config.select("tool", plan.name.as_deref()).unwrap());
    assert_eq!(release.name("tool"), "core");
    let gh = FakeGh::default();
    let port = GhVersionPort::new(
        &gh,
        &gh,
        &s,
        (release, 42),
        crate::guard::Guard::new(None, None),
        Duration::ZERO,
        script.public.clone(),
    )
    .unwrap();
    let providers = providers_from_settings(&s, None, None);
    let opts = VersionOpts {
        repo: "tool",
        owner: &s.owner,
        holder: "test",
        branch: "main",
        now: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
    };
    let err = publish_pass(
        &providers.fork,
        &providers.public,
        &script.store,
        &port,
        &NoAlerts,
        &opts,
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("1.2.4 was retired before publication"),
        "{err}"
    );
    assert!(gh.calls().is_empty());
}

#[tokio::test]
async fn staged_head_without_a_pull_is_retired_before_the_old_name_fails_selection() {
    let script = Script::staged(FakeGh::default().on("pulls?head=", "[]")).await;
    let renamed = named("renamed", "core");
    let (_, rev) = script.read().await;
    let err = script
        .start(NEW_MAIN, "core", &renamed, "1.2.3", Part::Patch)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("select a configured release"),
        "{err}"
    );
    let (retired, written) = script.read().await;
    assert!(retired.done && !retired.superseded && written > rev);
    assert_eq!(retired.rest["head"], "c".repeat(40));
    check_retired_publication(&script, &renamed, &retired).await;
    assert_eq!(script.read().await, (retired, written));
    let next = script
        .start(NEW_MAIN, "renamed", &renamed, "1.2.3", Part::Patch)
        .await
        .unwrap();
    assert_eq!(next.rest["name"], "renamed");
    let calls = script.pulls.calls();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].contains(&format!("release-bump%2Fcore%2F1.2.4%2F{MAIN}&state=all")),
        "{calls:?}"
    );
}

#[tokio::test]
async fn a_staged_rename_needs_a_complete_empty_branch_lookup() {
    let renamed = named("renamed", "core");
    let pull = json!([{
        "number": 7, "state": "open", "base": {"ref": "main"},
        "head": {"ref": format!("release-bump/core/1.2.4/{MAIN}"), "sha": "c".repeat(40),
                 "repo": {"full_name": settings().resolved_repo("tool").full_name()}}
    }]);
    for replies in [
        FakeGh::default().fail("pulls?", "unavailable"),
        FakeGh::default().on("pulls?", &pull.to_string()),
    ] {
        let script = Script::staged(replies).await;
        let before = script.read().await;
        let err = script
            .start(NEW_MAIN, "renamed", &renamed, "1.2.3", Part::Patch)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unfinished"), "{err}");
        assert_eq!(script.pulls.calls().len(), 1);
        assert_eq!(script.read().await, before);
    }
    let script = Script::staged(FakeGh::default().on("pulls?", "[]")).await;
    let next = script
        .start(NEW_MAIN, "renamed", &renamed, "1.2.3", Part::Patch)
        .await
        .unwrap();
    assert_eq!(next.rest["name"], "renamed");
    assert!(!next.done && !next.superseded);
}

#[tokio::test]
async fn staged_retirement_cannot_overwrite_an_intervening_pr() {
    let script = Script::staged(FakeGh::default().on("pulls?", "[]")).await;
    let (mut checkpoint, rev) = script.checkpoint().await.unwrap();
    let config = Config::parse("tool", &named("renamed", "core")).unwrap();
    let s = settings();
    let forge = forge::for_repo(&script.pulls, &s, "tool").unwrap();
    let (mut competing, _) = script.read().await;
    competing.rest.insert("pr".into(), json!(7));
    let result = checkpoint
        .intent_at_main(
            NEW_MAIN,
            &execution(&config, "renamed", 42),
            &forge,
            async || panic!("retiring a staged head must not rebind its import"),
            async { panic!("retiring a staged head must not read release.toml") },
            async |record| {
                script
                    .store
                    .save_version("tool", &competing, rev)
                    .await
                    .unwrap();
                let retired = serde_json::from_value(json!(record)).unwrap();
                script.store.save_version("tool", &retired, rev).await?;
                Ok(())
            },
        )
        .await;
    assert!(matches!(
        result,
        Err(crate::Error::Bus(hgl_ai_bus::BusError::Conflict { .. }))
    ));
    assert_eq!(script.read().await.0, competing);
}

#[tokio::test]
async fn a_saved_supersession_blocks_reuse_even_after_main_moves() {
    let script = Script::new(true).await;
    let core = named("core", "core");
    let patch = |base| script.start(base, "core", &core, "1.2.3", Part::Patch);
    for base in [MAIN, NEW_MAIN] {
        assert!(
            patch(base)
                .await
                .unwrap_err()
                .to_string()
                .contains("superseded")
        );
    }
    let minor = script
        .start(MAIN, "core", &core, "1.2.3", Part::Minor)
        .await
        .unwrap();
    assert_eq!(minor.next, "1.3.0");
    assert!(minor.rest["head"].is_null() && minor.rest["pr"].is_null());
    let before = script.read().await;
    assert!(
        patch(NEW_MAIN)
            .await
            .unwrap_err()
            .to_string()
            .contains("superseded")
    );
    assert_eq!(script.read().await, before);
    let next = script
        .start(NEW_MAIN, "core", &core, "1.2.4", Part::Patch)
        .await
        .unwrap();
    assert_eq!(next.next, "1.2.5");
}

#[tokio::test]
async fn release_numbers_are_independent_but_tags_are_shared() {
    let script = Script::new(true).await;
    for (name, prefix) in [("plugin", "core"), ("core", "changed")] {
        let err = script
            .start(MAIN, name, &named(name, prefix), "1.2.3", Part::Patch)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("superseded"), "{err}");
    }
    let both = named("core", "core") + &named("plugin", "plugin");
    let plugin = script
        .start(MAIN, "plugin", &both, "1.2.3", Part::Patch)
        .await
        .unwrap();
    assert_eq!(plugin.tag, "plugin-v1.2.4");
}

#[tokio::test]
async fn replay_profile_checks_do_not_erase_public_supersessions() {
    let mut script = Script::new(true).await;
    let core = named("core", "core");
    script.working.profile_id = "renamed".into();
    let err = script
        .start(MAIN, "core", &core, "1.2.3", Part::Patch)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("superseded"), "{err}");
    script.public.owner = "other".into();
    // Changing just the API destination still leaves the original Git push route.
    let err = script
        .start(MAIN, "core", &core, "1.2.3", Part::Patch)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("superseded"), "{err}");
    script.public.clone_url = "https://public.example.test/other/tool.git".into();
    let next = script
        .start(MAIN, "core", &core, "1.2.3", Part::Patch)
        .await
        .unwrap();
    assert_eq!(next.tag, "core-v1.2.4");
}

#[tokio::test]
async fn only_a_stale_unstarted_intent_can_follow_a_release_rename() {
    let script = Script::new(false).await;
    let renamed = named("renamed", "core");
    let both = named("core", "core") + &renamed;
    let retry = |base, text| script.start(base, "renamed", text, "1.2.3", Part::Patch);
    for (base, text) in [(MAIN, &renamed), (NEW_MAIN, &both)] {
        assert!(
            retry(base, text)
                .await
                .unwrap_err()
                .to_string()
                .contains("unfinished")
        );
    }
    let (original, _) = script.read().await;
    for (key, value) in [
        ("head", json!(MAIN)),
        ("pr", json!(7)),
        ("landed", json!(MAIN)),
    ] {
        let mut record = serde_json::to_value(&original).unwrap();
        record[key] = value;
        let prior = serde_json::from_value(record).unwrap();
        let other = Script::new(false).await;
        let (_, rev) = other.read().await;
        other.store.save_version("tool", &prior, rev).await.unwrap();
        let err = other
            .start(NEW_MAIN, "renamed", &renamed, "1.2.3", Part::Patch)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unfinished"), "{err}");
    }
    let next = retry(NEW_MAIN, &renamed).await.unwrap();
    assert_eq!(next.rest["name"], "renamed");
    assert_eq!(next.rest["base"], NEW_MAIN);
    assert_eq!(next.next, original.next);
}
