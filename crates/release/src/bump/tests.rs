use base64::Engine as _;
use std::collections::BTreeSet;

use serde_json::json;

use super::*;
use crate::exec::fake::FakeGh;
use crate::release::{Config, Entry};
use crate::testutil::settings;

const CONFIG: &str = include_str!("../../../../release.toml");
const MAIN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEW_MAIN: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn main_ref(sha: &str) -> String {
    json!({"object": {"sha": sha}}).to_string()
}

fn file(body: &str) -> String {
    json!({
        "type": "file",
        "encoding": "base64",
        "content": base64::engine::general_purpose::STANDARD.encode(body),
    })
    .to_string()
}

fn github(gh: FakeGh) -> FakeGh {
    gh.on(
        &format!("contents/Cargo.toml?ref={MAIN}"),
        &file(include_str!("../../../../Cargo.toml")),
    )
    .on(
        &format!("contents/Cargo.lock?ref={MAIN}"),
        &file(include_str!("../../../../Cargo.lock")),
    )
    .on(
        &format!("contents/containers/versions.toml?ref={MAIN}"),
        &file(include_str!("../../../../containers/versions.toml")),
    )
    .on(
        "/tags?per_page=100",
        concat!(
            "HTTP/2.0 200 OK\r\n",
            "Link: <https://api.github.com/repos/hhenson/hgl-ai/tags?page=2>; rel=\"next\"\r\n\r\n",
            "[{\"name\":\"2126.11.2\"}]"
        ),
    )
    .on(
        "/tags?page=2",
        r#"[{"name":"2126.11.9"},{"name":"2126.11.040"},{"name":"v2126.11.80"}]"#,
    )
}

fn sources(entry: &Entry) -> &Release {
    let Entry::Sources(release) = entry else {
        panic!("expected explicit version sources")
    };
    release
}

fn opts(entry: &Entry) -> PlanOpts<'_> {
    PlanOpts {
        repo: "hgl-ai",
        release: sources(entry),
        revision: 42,
        today: NaiveDate::from_ymd_opt(2126, 11, 30).unwrap(),
        part: None,
        merge: Some("tap"),
    }
}

#[tokio::test]
async fn tap_cannot_be_a_bump_source_even_for_a_preview() {
    let file = Config::parse("hgl-ai", CONFIG).unwrap();
    let gh = ReadOnly(FakeGh::default());
    let s = settings();
    let mut options = opts(file.select("hgl-ai", None).unwrap());
    let repo = s.tap.repo.to_ascii_uppercase();
    options.repo = &repo;
    let error = plan(&gh, None, &s, options).await.err().unwrap();
    assert!(error.to_string().contains("publication target"), "{error}");
    assert!(gh.0.calls().is_empty());
}

#[tokio::test]
async fn plan_uses_all_version_sources_at_one_main_and_all_tag_pages() {
    let file = Config::parse("hgl-ai", CONFIG).unwrap();
    let release = file.select("hgl-ai", None).unwrap();
    let gh = ReadOnly(github(
        FakeGh::default().on("git/ref/heads/main", &main_ref(MAIN)),
    ));
    let result = plan(&gh, None, &settings(), opts(release)).await.unwrap();
    assert_eq!(result.main, MAIN);
    assert_eq!(result.next, "2126.11.10");
    assert_eq!(result.tag, result.next);
    assert_eq!(
        result.files,
        ["Cargo.toml", "Cargo.lock", "containers/versions.toml"]
    );
    assert_eq!(result.merge_targets, ["tap"]);
    assert!(
        result
            .to_string()
            .contains("hgl-ai-2126.11.10-aarch64-apple-darwin.tar.gz")
    );
    let output = serde_json::to_value(result).unwrap();
    assert_eq!(output["config_revision"], 42);
    assert_eq!(output["targets"][0]["kind"], "github-release");
    assert_eq!(output["targets"][1]["kind"], "homebrew-tap");
    let calls = gh.0.calls();
    assert!(
        calls
            .iter()
            .all(|call| call.starts_with("api --method GET --hostname github.com"))
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.contains("/contents/"))
            .count(),
        3
    );
    assert_eq!(
        calls.iter().filter(|call| call.contains("/tags?")).count(),
        2
    );
}

#[tokio::test]
async fn a_new_month_starts_the_count_again() {
    let file = Config::parse("hgl-ai", CONFIG).unwrap();
    let release = file.select("hgl-ai", None).unwrap();
    let gh = ReadOnly(github(
        FakeGh::default().on("git/ref/heads/main", &main_ref(MAIN)),
    ));
    let december = PlanOpts {
        today: NaiveDate::from_ymd_opt(2126, 12, 1).unwrap(),
        ..opts(release)
    };
    let result = plan(&gh, None, &settings(), december).await.unwrap();
    assert_eq!(result.next, "2126.12.1");
}

#[tokio::test]
async fn plan_refuses_main_that_advanced_during_the_read() {
    let file = Config::parse("hgl-ai", CONFIG).unwrap();
    let gh = ReadOnly(github(
        FakeGh::default()
            .once("git/ref/heads/main", &main_ref(MAIN))
            .on("git/ref/heads/main", &main_ref(NEW_MAIN)),
    ));
    let error = plan(
        &gh,
        None,
        &settings(),
        opts(file.select("hgl-ai", None).unwrap()),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("main advanced"));
}

#[tokio::test]
async fn plan_refuses_an_out_of_sync_pin() {
    let config = Config::parse("hgl-ai", CONFIG).unwrap();
    let gh = ReadOnly(github(
        FakeGh::default()
            .once(
                "contents/containers/versions.toml",
                &file(r#"hgl_ai = "2000.1.1""#),
            )
            .on("git/ref/heads/main", &main_ref(MAIN)),
    ));
    let error = plan(
        &gh,
        None,
        &settings(),
        opts(config.select("hgl-ai", None).unwrap()),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("release version differs"));
    assert!(!error.to_string().contains("2000.1.1"));
}

#[tokio::test]
async fn plan_suppresses_remote_diagnostics_and_malformed_refs() {
    let secret = "ghp_abcdefghijklmnopqrstuvwxyz";
    let file = Config::parse("hgl-ai", CONFIG).unwrap();
    let release = file.select("hgl-ai", None).unwrap();
    for gh in [
        FakeGh::default().fail(
            "git/ref/heads/main",
            &format!("HTTP 500 {secret}\nnext line"),
        ),
        FakeGh::default().on("git/ref/heads/main", &main_ref(secret)),
    ] {
        let error = plan(&ReadOnly(gh), None, &settings(), opts(release))
            .await
            .unwrap_err();
        assert!(!error.to_string().contains(secret));
        assert!(!error.to_string().contains("next line"));
    }
    let response = "x".repeat(16 * 1024 + 1);
    let gh = FakeGh::default().on("git/ref/heads/main", &response);
    let error = plan(&ReadOnly(gh), None, &settings(), opts(release))
        .await
        .unwrap_err();
    assert!(error.to_string().len() < 100);
}

#[test]
fn schema_supports_named_releases_and_rejects_ambiguous_or_unsafe_config() {
    let other = r#"
[[release]]
name = "plugin"
[release.version]
scheme = "semver"
tag = "plugin-v{version}"
sources = [{ kind = "file", path = "VERSION" }]
[release.trigger]
kind = "workflow-dispatch"
workflow = "publish.yml"
workflows = ["Publish plugin"]
timeout = "1h"
"#;
    let text = format!("{CONFIG}{other}");
    let file = Config::parse("hgl-ai", &text).unwrap();
    let cfg = &sources(file.select("hgl-ai", Some("plugin")).unwrap()).version;
    let today = opts(file.select("hgl-ai", None).unwrap()).today;
    assert_eq!(
        cfg.next(
            "1.2.0",
            ["v9.3.0", "plugin-v1.4.0"].into_iter(),
            today,
            Some(Part::Minor)
        )
        .unwrap(),
        "1.5.0"
    );
    assert_eq!(
        parse_selector("HGL-AI:plugin").unwrap(),
        ("hgl-ai".into(), Some("plugin".into()))
    );
    assert!(file.select("hgl-ai", Some("missing")).is_err());

    let secret = "ghp_abcdefghijklmnopqrstuvwxyz";
    for text in [
        format!("{CONFIG}{CONFIG}"),
        CONFIG.replace("source = \"cargo-workspace\"", "source = \"file\""),
        CONFIG.replace("tag = \"{version}\"", "tag = \"{version}.lock\""),
        CONFIG.replace("containers/versions.toml", "../versions.toml"),
        CONFIG.replace("containers/versions.toml", "Cargo.toml"),
        CONFIG.replace(
            "workflows = [\"Release\"]",
            &format!("workflows = [\"{secret}\"]"),
        ),
        CONFIG.replace("kind = \"tag\"", &format!("kind = \"{secret}\"")),
        CONFIG.replace(
            "kind = \"tag\"",
            &format!("kind = \"tag\"\nunrecognized = \"{secret}\""),
        ),
        CONFIG.replace("Release", r"Release\nspoofed"),
    ] {
        let error = Config::parse("hgl-ai", &text).unwrap_err();
        assert!(!error.to_string().contains(secret));
    }
    assert!(parse_selector(&format!("hgl-ai:{secret}")).is_err());
}

#[test]
fn one_repository_can_preview_explicit_files_and_existing_adapter_declarations() {
    let declarations = r#"
[[release]]
name = "plugin"
[release.version]
source = "plugin-xml"
scheme = "semver"
tag = "plugin-v{version}"
[release.trigger]
kind = "workflow-dispatch"
[[release.target]]
name = "ide"
kind = "jetbrains-marketplace"
"#;
    let config = Config::parse("tools", &format!("{CONFIG}{declarations}")).unwrap();
    assert!(matches!(
        config.select("tools", None).unwrap(),
        Entry::Sources(_)
    ));
    let summary = config
        .select("tools", Some("plugin"))
        .unwrap()
        .summary("tools", 17);
    assert_eq!(
        summary,
        json!({
            "repo": "tools", "release": "plugin", "revision": 17,
            "version": {"source": "plugin-xml", "scheme": "semver"}, "trigger": "workflow-dispatch",
            "targets": [{"name": "ide", "kind": "jetbrains-marketplace"}]
        })
    );
}

#[test]
fn version_edits_preserve_every_other_byte() {
    let config = Config::parse("hgl-ai", CONFIG).unwrap();
    let r = sources(config.select("hgl-ai", None).unwrap());
    let manifest = "[workspace.package]\nversion = '2.3.4' # 2.3.4\n[other]\nversion = '2.3.4'\n";
    assert_eq!(
        r.version.sources[0]
            .rewrite(manifest, "2.3.4", "2.4.0")
            .unwrap(),
        manifest.replacen("'2.3.4'", "'2.4.0'", 1)
    );
    let lock: Source =
        toml::from_str("kind='cargo-lock'\npath='Cargo.lock'\npackages=['tool']").unwrap();
    let packages = "[[package]]\nname='tool'\nversion='2.3.4'\n[[package]]\nname='tool'\nversion='2.3.4'\nsource='registry+other'\n";
    assert_eq!(
        lock.rewrite(packages, "2.3.4", "2.4.0").unwrap(),
        packages.replacen("version='2.3.4'", "version='2.4.0'", 1)
    );
    assert!(lock.rewrite(packages, "1.2.3", "2.4.0").is_err());
}

/// A bump rewrites only the packages named in the cargo-lock source, so a workspace
/// member left out keeps its old Cargo.lock entry and `--locked` builds fail
/// (hgl-ai#1169). Derive the members from the workspace rather than repeating the list.
#[test]
fn cargo_lock_source_lists_every_workspace_member() {
    let config = Config::parse("hgl-ai", CONFIG).unwrap();
    let release = sources(config.select("hgl-ai", None).unwrap());
    let listed: BTreeSet<String> = release
        .version
        .sources
        .iter()
        .find_map(|source| match source {
            Source::CargoLock { packages, .. } => Some(packages.iter().cloned().collect()),
            _ => None,
        })
        .expect("release.toml declares a cargo-lock source");
    assert_eq!(listed, workspace_members());
}

/// Package names of the workspace members, expanding the `workspace.members`
/// directory globs at the checkout root.
fn workspace_members() -> BTreeSet<String> {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    fn manifest(path: PathBuf) -> toml::Value {
        toml::from_str(&std::fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|_| panic!("cannot parse {}", path.display()))
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let workspace = manifest(root.join("Cargo.toml"))
        .get("workspace")
        .cloned()
        .expect("the checkout root is a workspace manifest");
    let exclude: HashSet<&str> = workspace
        .get("exclude")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .collect();
    let mut names = BTreeSet::new();
    for pattern in workspace["members"].as_array().expect("workspace members") {
        let pattern = pattern.as_str().expect("workspace member pattern");
        let dir = pattern.strip_suffix("/*").unwrap_or_else(|| {
            panic!("extend this check for the workspace member pattern {pattern:?}")
        });
        for entry in std::fs::read_dir(root.join(dir)).expect("workspace member directory") {
            let member = entry.expect("workspace member entry").path();
            let relative = member.strip_prefix(&root).expect("member under the root");
            let manifest_path = member.join("Cargo.toml");
            if exclude.contains(relative.to_str().expect("UTF-8 member path"))
                || !manifest_path.is_file()
            {
                continue;
            }
            let name = manifest(manifest_path)
                .get("package")
                .and_then(|package| package.get("name"))
                .and_then(toml::Value::as_str)
                .unwrap_or_else(|| panic!("member {} has no package name", member.display()))
                .to_string();
            names.insert(name);
        }
    }
    names
}

#[tokio::test]
async fn a_saved_supersession_blocks_reuse_even_after_main_moves() {
    let prior: execute::Record = serde_json::from_value(json!({
        "name": "tool", "base": MAIN, "current": "1.2.3", "next": "1.2.4", "tag": "v1.2.4",
        "revision": 1, "created": "2026-01-01T00:00:00Z", "merge_targets": [],
        "head": null, "pr": null, "landed": null, "tag_intent": false, "tagged": false,
        "done": true, "superseded": true
    }))
    .unwrap();
    let config = Config::parse("tool", SEMVER_RELEASE).unwrap();
    let entry = config.select("tool", None).unwrap();
    for (base, version) in [(MAIN, "1.2.3"), (NEW_MAIN, "1.2.3"), (NEW_MAIN, "1.2.4")] {
        let gh = ReadOnly(
            FakeGh::default()
                .on("git/ref/heads/main", &main_ref(base))
                .on(&format!("contents/VERSION?ref={base}"), &file(version))
                .on("/tags?per_page=100", "[]"),
        );
        let req = PlanOpts {
            repo: "tool",
            merge: None,
            part: Some(Part::Patch),
            ..opts(entry)
        };
        let patch = plan(&gh, None, &settings(), req).await.unwrap();
        let result = prior.check_replacement(&patch, false);
        if version == "1.2.3" {
            assert_eq!(patch.next, "1.2.4");
            let err = result.unwrap_err();
            assert!(err.to_string().contains("superseded"), "{err}");
        } else {
            assert_eq!(patch.next, "1.2.5");
            result.unwrap();
        }
    }
}

const SEMVER_RELEASE: &str = "[[release]]\n[release.version]\nscheme='semver'\ntag='v{version}'\nsources=[{kind='file',path='VERSION'}]\n[release.trigger]\nkind='tag'\ntimeout='1m'";

#[tokio::test]
async fn tier_one_requires_only_the_exact_version_edits_and_file_modes() {
    let branch = format!("release-bump/tool/1.2.4/{MAIN}");
    for (new_mode, new_content, extra, allowed) in [
        ("100644", "1.2.4\n", false, true),
        ("100755", "1.2.4\n", false, false),
        ("100644", "1.2.4\nrun()\n", false, false),
        ("100644", "1.2.4\n", true, false),
    ] {
        let tree = |mode: &str, sha: &str, extra: bool| {
            json!({"truncated":false,"tree":[
                {"path":"VERSION","type":"blob","mode":mode,"sha":sha},
                {"path":"other","type":"blob","mode":"100644","sha":if extra {NEW_MAIN} else {MAIN}}
            ]})
            .to_string()
        };
        let gh = FakeGh::default()
            .on("contents/release.toml", &file(SEMVER_RELEASE))
            .on(&format!("git/trees/{MAIN}"), &tree("100644", MAIN, false))
            .on(
                &format!("git/trees/{NEW_MAIN}"),
                &tree(new_mode, NEW_MAIN, extra),
            )
            .on(&format!("contents/VERSION?ref={MAIN}"), &file("1.2.3\n"))
            .on(
                &format!("contents/VERSION?ref={NEW_MAIN}"),
                &file(new_content),
            );
        assert_eq!(
            version_only(&gh, "org/tool", "tool", MAIN, NEW_MAIN, &branch)
                .await
                .unwrap(),
            allowed
        );
        assert!(
            !version_only(&gh, "org/tool", "tool", NEW_MAIN, MAIN, &branch)
                .await
                .unwrap()
        );
    }
}

#[tokio::test]
async fn execution_rejects_foreign_login_and_pull_identity_without_echoing_diagnostics() {
    let secret = "ghp_abcdefghijklmnopqrstuvwxyz";
    let gh = FakeGh::default().on("user", &json!({"login":secret}).to_string());
    let target = BumpRepo::resolve(&settings(), "test").unwrap();
    let human = FakeGh::default().on("user", r#"{"login":"release-owner"}"#);
    execute::owner(&human, &target, "release-owner")
        .await
        .unwrap();
    assert!(
        execute::owner(&human, &target, target.owner())
            .await
            .is_err()
    );
    let error = execute::owner(&gh, &target, target.owner())
        .await
        .unwrap_err()
        .to_string();
    assert!(!error.contains(secret));
    let mut pr = json!({"user":{"login":"hhenson"},"head":{"ref":"release-bump/test","sha":MAIN,"repo":{"full_name":"hhenson/test"}},"base":{"ref":"main","repo":{"full_name":"hhenson/test"}}});
    for (pointer, tamper) in [
        ("/user/login", secret),
        ("/head/sha", NEW_MAIN),
        ("/head/repo/full_name", "else/test"),
        ("/base/ref", "bad\nbranch"),
    ] {
        let old = pr.pointer(pointer).unwrap().clone();
        *pr.pointer_mut(pointer).unwrap() = json!(tamper);
        let err = execute::check_pull(&pr, "hhenson/test", "release-bump/test", MAIN, "hhenson")
            .unwrap_err()
            .to_string();
        assert!(!err.contains(tamper));
        *pr.pointer_mut(pointer).unwrap() = old;
    }
}

#[tokio::test]
async fn release_reads_and_writes_preserve_guard_and_hub_failures() {
    use crate::{Error, exec::Output, guard::Guard};
    struct Stopped(fn() -> Error);
    impl Gh for Stopped {
        async fn exec(&self, _: Vec<String>, _: Option<Vec<u8>>) -> Result<Output> {
            Err(self.0())
        }
    }
    let errors: [fn() -> Error; 3] = [
        || Error::Held {
            until: "later".into(),
            before: "release".into(),
        },
        || Error::LeaseLost("release lease lost".into()),
        || {
            hgl_ai_bus::BusError::Unreachable {
                url: "hub".into(),
                reason: "offline".into(),
            }
            .into()
        },
    ];
    for make_error in errors {
        let gh = Stopped(make_error);
        let guard = Guard::new(None, None);
        let expected = std::mem::discriminant(&make_error());
        for error in [
            get::<_, serde_json::Value>(&gh, "user", 1024)
                .await
                .unwrap_err(),
            execute::lookup(&gh, "ref").await.unwrap_err(),
            execute::write(&gh, guard, "POST", "ref", json!({}), "write")
                .await
                .unwrap_err(),
        ] {
            assert_eq!(std::mem::discriminant(&error), expected);
        }
    }
}

/// Exercise resolution and the complete dry run without a GitHub executor.
#[tokio::test]
async fn fork_plan_reads_one_snapshot_and_refuses_an_incomplete_tag_list() {
    use crate::forge::{RoleCredential, http::scripted::Scripted, test_transport::CURRENT};
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("writer");
    std::fs::write(&token, "fixture").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let mut s = settings();
    let api = "https://working.example.test/prefix/api/v1";
    s.resolved_repos.insert(
        "tool".into(),
        ResolvedRepo::new(
            "tool",
            ForgeProvider::Forgejo,
            "team",
            "https://working.example.test/prefix",
            api,
            "https://working.example.test/prefix/team/tool.git",
        ),
    );
    s.repo_credentials.insert(
        "tool".into(),
        RoleCredential {
            token_file: Some(token),
            ..Default::default()
        },
    );
    let config = Config::parse(
        "tool",
        r#"[[release]]
[release.version]
scheme = "semver"
tag = "v{version}"
sources = [{kind="file",path="VERSION"}]
[release.trigger]
kind = "tag"
workflows = ["Ship"]
timeout = "10m"
"#,
    )
    .unwrap();
    let entry = config.select("tool", None).unwrap();
    let mut release = hgl_ai_config::ReleaseConfig::default();
    release.repos.insert("tool".into(), Default::default());
    s.release_config = Some(release);
    let first = "repos/team/tool/tags?limit=50";
    let second = "repos/team/tool/tags?limit=50&page=2";
    for complete in [true, false] {
        let http = Scripted::new(api)
            .ok(
                "repos/team/tool/branches/main",
                &json!({"commit":{"id":MAIN}}).to_string(),
            )
            .ok(
                &format!("repos/team/tool/contents/VERSION?ref={MAIN}"),
                &file("1.2.3\n"),
            )
            .page(
                first,
                r#"[{"name":"v1.2.4"}]"#,
                2,
                complete.then_some(format!("{api}/{second}")).as_deref(),
            )
            .page(second, r#"[{"name":"v1.2.9"}]"#, 2, None);
        let http = Arc::new(http);
        let gh = ReadOnly(FakeGh::default().on(
            "repos/hhenson/tool/tags?per_page=100",
            r#"[{"name":"v1.2.10"}]"#,
        ));
        let result = CURRENT
            .scope(
                http.clone(),
                plan(
                    &gh,
                    Some(&gh),
                    &s,
                    PlanOpts {
                        repo: "tool",
                        merge: None,
                        ..opts(entry)
                    },
                ),
            )
            .await;
        if complete {
            let plan = result.unwrap();
            assert_eq!(plan.main, MAIN);
            assert_eq!(plan.tag, "v1.2.11");
        } else {
            assert!(result.is_err());
        }
        assert!(http.all_authenticated());
        assert!(
            http.seen()
                .iter()
                .all(|r| r.method == crate::forge::http::Method::Get)
        );
    }
}

/// A delayed publish must keep the named release and merge choice from the
/// original import. Repointing either repository cannot resume that request.
#[tokio::test]
async fn publication_recovers_the_pinned_configuration_and_refuses_a_profile_switch() {
    let mut s = settings();
    let original = CONFIG.replace("[[release]]", "[[release]]\nname = \"tool\"");
    let mut active = Config::parse("hgl-ai", CONFIG).unwrap();
    let gh = ReadOnly(FakeGh::default().on(
        &format!("contents/release.toml?ref={MAIN}"),
        &file(&original),
    ));
    let target = TargetIdentity::of(&s.resolved_repo("hgl-ai"));
    let mut record: crate::release_back::version::VersionRecord = serde_json::from_value(json!({
        "name":"tool","base":MAIN,"landed":NEW_MAIN,"next":"2126.11.10","tag":"2126.11.10",
        "merge_targets":["tap"],"revision":41,"target":target,"public_target":target
    }))
    .unwrap();
    let plan = PublicationPlan::load(&gh, &s, "hgl-ai", &record, &mut active, 42)
        .await
        .unwrap();
    assert!(active.select("hgl-ai", plan.name.as_deref()).is_ok());
    assert_eq!(plan.name.as_deref(), Some("tool"));
    assert_eq!(plan.merge_targets, ["tap"]);
    assert_eq!(gh.0.calls().len(), 1);
    record.rest.get_mut("public_target").unwrap()["profile_id"] = json!("switched");
    assert!(
        PublicationPlan::load(&gh, &s, "hgl-ai", &record, &mut active, 42)
            .await
            .is_err()
    );
    record.rest.remove("public_target");
    let mut changed = s.resolved_repo("hgl-ai");
    changed.profile_id = "switched".into();
    s.resolved_repos.insert("hgl-ai".into(), changed);
    assert!(
        PublicationPlan::load(&gh, &s, "hgl-ai", &record, &mut active, 42)
            .await
            .is_err()
    );
    assert_eq!(gh.0.calls().len(), 1);
}

#[tokio::test]
async fn publication_pins_the_effective_git_destinations() {
    let mut s = settings();
    let mut release = hgl_ai_config::ReleaseConfig::default();
    release.repos.insert("tool".into(), Default::default());
    s.release_config = Some(release);
    let working = s.resolved_repo("tool");
    let public = publication_target(&s, "tool").unwrap();
    let record: crate::release_back::version::VersionRecord = serde_json::from_value(json!({
        "next":"1.2.4", "tag":"v1.2.4","target":TargetIdentity::of(&working),
        "public_target":TargetIdentity::of(&public),
    }))
    .unwrap();
    let mut active = Config::parse("hgl-ai", CONFIG).unwrap();
    let gh = FakeGh::default();
    PublicationPlan::load(&gh, &s, "tool", &record, &mut active, 1)
        .await
        .unwrap();
    let mapping = s
        .release_config
        .as_mut()
        .unwrap()
        .repos
        .get_mut("tool")
        .unwrap();
    mapping.public_url = Some(public.clone_url.trim_end_matches(".git").into());
    assert_ne!(
        publication_target(&s, "tool").unwrap().clone_url,
        public.clone_url
    );
    assert!(
        PublicationPlan::load(&gh, &s, "tool", &record, &mut active, 1)
            .await
            .is_err()
    );
    let mapping = s
        .release_config
        .as_mut()
        .unwrap()
        .repos
        .get_mut("tool")
        .unwrap();
    mapping.public_url = Some("https://other.example.test/hhenson/tool.git".into());
    assert!(publication_target(&s, "tool").is_err());
    let mapping = s
        .release_config
        .as_mut()
        .unwrap()
        .repos
        .get_mut("tool")
        .unwrap();
    mapping.public_url = None;
    mapping.fork_url = Some("https://other.example.test/team/tool.git".into());
    assert!(
        PublicationPlan::load(&gh, &s, "tool", &record, &mut active, 1)
            .await
            .is_err()
    );
}
