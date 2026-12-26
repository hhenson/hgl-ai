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
}

fn named(name: &str, prefix: &str) -> String {
    SEMVER_RELEASE
        .replace("[[release]]", &format!("[[release]]\nname='{name}'"))
        .replace("v{version}", &format!("{prefix}-v{{version}}"))
        .replace("VERSION", &format!("{name}/VERSION"))
        + "\nworkflows=['Ship']\n"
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
        };
        let prior = serde_json::from_value(json!({
            "name": "core", "base": MAIN, "current": "1.2.3", "next": "1.2.4", "tag": "core-v1.2.4",
            "target": TargetIdentity::of(&script.working), "public_target": TargetIdentity::of(&script.public),
            "revision": 1, "created": "2026-01-01T00:00:00Z", "merge_targets": [],
            "head": null, "pr": null, "landed": null, "tag_intent": false, "tagged": false,
            "done": superseded, "superseded": superseded
        })).unwrap();
        script.store.save_version("tool", &prior, 0).await.unwrap();
        script
    }

    async fn read(&self) -> (VersionRecord, u64) {
        self.store.load_version("tool").await.unwrap().unwrap()
    }

    async fn start(
        &self,
        base: &str,
        name: &str,
        text: &str,
        version: &str,
        part: Part,
    ) -> Result<VersionRecord> {
        let (prior, rev) = self.read().await;
        let s = settings();
        let mut checkpoint = execute::Checkpoint::read(
            Some(&serde_json::to_vec(&prior).unwrap()),
            &s,
            &self.working,
            Some(&self.public),
        )?;
        let config = Config::parse("tool", text).unwrap();
        let entry = config.select("tool", Some(name)).unwrap();
        let req = PlanOpts {
            repo: "tool",
            merge: None,
            part: Some(part),
            ..opts(entry)
        };
        checkpoint.intent_at_main(base, req.repo, name, &config)?;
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
