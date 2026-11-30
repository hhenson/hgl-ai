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
async fn plan_uses_all_version_sources_at_one_main_and_all_tag_pages() {
    let file = Config::parse("hgl-ai", CONFIG).unwrap();
    let release = file.select("hgl-ai", None).unwrap();
    let gh = ReadOnly(github(
        FakeGh::default().on("git/ref/heads/main", &main_ref(MAIN)),
    ));
    let result = plan(&gh, &settings(), opts(release)).await.unwrap();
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
async fn plan_refuses_main_that_advanced_during_the_read() {
    let file = Config::parse("hgl-ai", CONFIG).unwrap();
    let gh = ReadOnly(github(
        FakeGh::default()
            .once("git/ref/heads/main", &main_ref(MAIN))
            .on("git/ref/heads/main", &main_ref(NEW_MAIN)),
    ));
    let error = plan(&gh, &settings(), opts(file.select("hgl-ai", None).unwrap()))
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
        let error = plan(&ReadOnly(gh), &settings(), opts(release))
            .await
            .unwrap_err();
        assert!(!error.to_string().contains(secret));
        assert!(!error.to_string().contains("next line"));
    }
    let response = "x".repeat(16 * 1024 + 1);
    let gh = FakeGh::default().on("git/ref/heads/main", &response);
    let error = plan(&ReadOnly(gh), &settings(), opts(release))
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
