#![allow(clippy::result_large_err)]
//! GitHub services and gates for hgl-ai (docs/design.md §2, docs/protocol.md §8).
//!
//! GitHub operations shell out to `gh` (no GitHub library). Commands decide over facts read
//! from GitHub and the bus. The merge gate also reads Git history for receipt carry.
//! Every command has a dry run that reads the facts and prints what it would do.
//!
//! | Module | Command |
//! | --- | --- |
//! | [`coord`] | `gh coord run`: the batched pull request table `HGL_STATE/prs`, `hold`, alerts |
//! | [`backlog`] | `gh coord run`, every 15 min: the claimable queue `HGL_STATE/backlog`, daily `HGL_METRICS` |
//! | `intake` | `gh coord run`, every 15 min: new and reopened issues and PRs for triage |
//! | [`tier`] | `gh tier`: the minimum review tier for an exact pull request head |
//! | [`gate`] | `gh merge-if-clean`: the merge gate |
//! | [`builds`] | the gate builds that write the local build verdicts (BUILD-15) |
//! | [`land`] | `gh land`: the gate in a loop, then `main`, `landed.log`, `landed` notes, pins |
//! | [`land::queue`] | `land pending`: open operator asks, exact-head reconciliation and age |
//! | [`land::check`] | `land check`: the Land prerequisites of one pull request at an exact head, read only |
//! | [`progress`] | `HGL_STATE/landing.<repo>.<pr>`: what a landing has done, so a retry resumes |
//! | [`intent`] | the landing record's states: the only writer of `landing.<repo>.<pr>` |
//! | [`pins`] | `gh pins sync`: the wrapper's submodule pins |
//! | [`precheck`] | `gh precheck`: mechanical checks at an exact head |
//! | [`release`] | `gh release watch`: every workflow run on a commit |
//! | [`tap`] | `gh tap formula`, `gh tap check`: the Homebrew tap |
//! | [`verdict`] | `gh approve`, `gh sendback`: the controller's verdict on an exact head |

pub(crate) mod authors;
pub mod backlog;
pub mod batch;
pub mod bot;
pub mod bot_request;
pub use coord::build_speed;
pub mod builds;
pub mod buildwatch;
pub use hgl_ai_release::bump;
pub mod candidates;
pub use routing::cap;
pub mod coord;
pub mod disk_watch;
pub mod fleet_priority;
pub mod exec {
    pub use hgl_ai_forge::exec::*;

    #[cfg(all(test, feature = "integration-tests"))]
    mod controller_merge {
        mod tests {
            use std::time::Duration;

            use crate::Result;
            use crate::exec::{self, Gh, GhCli, LandingWrite, MergeRequest, Output};
            use crate::merge::{self, Merge};

            const HEAD: &str = "1111111111111111111111111111111111111111";

            struct Fixture<'a>(&'a GhCli, &'a std::path::Path);

            impl Gh for Fixture<'_> {
                async fn exec(&self, args: Vec<String>, input: Option<Vec<u8>>) -> Result<Output> {
                    self.0.exec(args, input).await
                }
                async fn landing_write(
                    &self,
                    req: &MergeRequest,
                    write: LandingWrite,
                ) -> Result<Output> {
                    exec::submit_landing_under(self.0, self.1, req, write).await
                }
            }

            #[tokio::test]
            async fn only_exact_head_approval_and_merge_receive_the_controller_credential() {
                let dir = tempfile::tempdir().unwrap();
                let mut gh = exec::test_merge_fixture(
                    dir.path(),
                    r#"
case "$*" in
  "api --method GET --hostname github.com --include -- repos/o/r/pulls?state=open&per_page=100" | \
  "api --method GET --hostname github.com --include -- repos/o/r/pulls/7/reviews?per_page=100")
    test "$GH_TOKEN" = bot-example
    echo '[]' ;;
  "api --include --method GET --hostname github.com -- repos/o/r/pulls/7")
    test "$GH_TOKEN" = bot-example
    echo '{"number":7,"state":"open","draft":false,"base":{"ref":"main","sha":"2222222222222222222222222222222222222222"},"head":{"sha":"1111111111111111111111111111111111111111"}}' ;;
  "api --include --method GET --hostname github.com -- repos/o/r/git/ref/heads/main")
    test "$GH_TOKEN" = bot-example
    echo '{"object":{"sha":"2222222222222222222222222222222222222222"}}' ;;
  "api -X POST repos/o/r/pulls/7/reviews --input - --hostname github.com")
    test "$GH_TOKEN" = controller-example
    test "$PWD" = / && test "$GH_CONFIG_DIR" = /etc/hgl-ai/gh-empty && test -z "${HTTPS_PROXY-}${SSL_CERT_FILE-}"
    body=$(cat)
    case "$body" in *'"commit_id":"1111111111111111111111111111111111111111"'*'"event":"APPROVE"'*) ;; *) exit 1 ;; esac
    echo '{"id":12,"user":{"login":"o"},"state":"APPROVED","commit_id":"1111111111111111111111111111111111111111"}' ;;
  "api -X PUT repos/o/r/pulls/7/merge-async --input - --hostname github.com")
    test "$GH_TOKEN" = controller-example
    test "$PWD" = / && test "$GH_CONFIG_DIR" = /etc/hgl-ai/gh-empty && test -z "${HTTPS_PROXY-}${SSL_CERT_FILE-}"
    body=$(cat)
    case "$body" in *'"sha":"1111111111111111111111111111111111111111"'*) ;; *) exit 1 ;; esac
    echo '{"status":"pending","details":{"uuid":"u-1"}}' ;;
  "api --hostname github.com --include repos/o/r/pulls/7/merge-async/u-1")
    test "$GH_TOKEN" = bot-example
    echo '{"status":"merged"}' ;;
  *)
    test "$GH_TOKEN" = bot-example
    echo '{}' ;;
esac
"#,
                );
                let run = async |gh: &GhCli| {
                    merge::approve_and_merge(
                        &Fixture(gh, dir.path()),
                        &MergeRequest::new("o/r", 7, HEAD).unwrap(),
                        "2222222222222222222222222222222222222222",
                        None,
                        None,
                        tokio::time::Instant::now() + Duration::from_secs(5),
                        Duration::ZERO,
                    )
                    .await
                };
                assert_eq!(
                    run(&gh).await.unwrap(),
                    Merge::Merged {
                        uuid: Some("u-1".into())
                    }
                );
                exec::write(&gh, "POST", "repos/o/r/merges", &[])
                    .await
                    .unwrap();
                exec::write(&gh, "POST", "repos/o/r/issues/7/comments", &[])
                    .await
                    .unwrap();
                assert_eq!(gh.git_read_token(), Some("bot-example"));
                assert_eq!(gh.git_write_token().unwrap(), Some("bot-example"));
                gh.merge_token_file = None;
                assert!(run(&gh).await.unwrap_err().to_string().contains(
                    "merge needs the merge token (see docs/install-profiles.md#auto-land-owner-setup)"
                ));
                assert!(exec::get(&gh, "user").await.is_ok());
                // The controller's own transport is counted too (review of #757, P2).
                let call = "PUT repos/:o/:r/pulls/:n/merge-async";
                assert!(crate::meter::total(call, crate::meter::Outcome::Ok) >= 1);
            }
        }
    }
}
pub mod forge {
    pub use hgl_ai_forge::forge::*;

    #[allow(unused_attributes)]
    #[path = "../tests/forge"]
    pub mod write {
        #[cfg(test)]
        use hgl_ai_forge::forge::Forge;
        pub use hgl_ai_forge::forge::write::*;

        #[cfg(test)]
        #[path = "write_tests.rs"]
        pub(crate) mod tests;
    }

    #[cfg(test)]
    #[path = "conformance_2b_test.rs"]
    mod conformance_2b;
    #[cfg(test)]
    mod tests;
}
pub mod gate;
pub use hgl_ai_forge::guard;
mod intake;
pub mod intent;
pub mod labels;
pub mod land;
pub mod landing;
pub mod lock;
pub mod merge;
pub use hgl_ai_forge::meter;
#[cfg(test)]
mod no_gh;
pub mod pins;
mod pipeline;
pub mod power;
pub mod precheck;
pub use hgl_ai_release::release;
pub use hgl_ai_release::release_back;
pub use intent::progress;
pub mod repo_config;
pub mod review_recipe;
pub mod review_record;
pub mod routing;
pub mod sequence;
pub mod state;
pub mod store;
pub mod table;
pub use hgl_ai_release::tap;
pub mod task_pr;
pub mod tasks;
pub mod thread_resolve;
pub mod tier;
pub mod train;
pub mod verdict;

pub use hgl_ai_forge::{Error, GateRules, Result, Settings, short};
pub(crate) use hgl_ai_forge::{invalid, io_err, redacted_gh_error};

fn store_err(e: hgl_ai_build_client::store::StoreError) -> Error {
    match e {
        hgl_ai_build_client::store::StoreError::Bus(b) => Error::Bus(b),
        other => Error::Invalid(other.to_string()),
    }
}

#[cfg(test)]
use std::time::Duration;

#[cfg(test)]
use hgl_ai_config::{Config, Pin, RepoGate};

#[cfg(all(test, feature = "integration-tests"))]
mod live_tests;

#[cfg(test)]
pub(crate) mod testutil {
    pub(crate) mod forgejo;
    use super::*;

    pub fn pin_reviewer(s: &mut Settings, repo: &str, reviewer: &str) {
        use hgl_ai_install::users::{Registry, Role};
        let mut users = Registry::default();
        users.issue(reviewer, Role::Seat, false).unwrap();
        s.gates
            .entry(repo.into())
            .or_default()
            .reviewer_keys
            .insert(reviewer.into(), users.get(reviewer).unwrap().nkey.clone());
    }

    /// Settings of a host named `test`, with explicit submodule pins for the pin fixtures.
    pub fn settings() -> Settings {
        let mut cfg = Config::new("test");
        cfg.paths.data_dir = "/nonexistent/hgl-ai-test".into();
        let follow = |path: &str| Pin {
            path: path.into(),
            repo: Some(path.into()),
            from: None,
            submodule: None,
        };
        let via = |path: &str, sub: &str| Pin {
            path: path.into(),
            repo: None,
            from: Some("hgl-compiler".into()),
            submodule: Some(sub.into()),
        };
        cfg.github.pins = vec![
            follow("hgl-compiler"),
            via("hgl_spec", "spec/hgl_spec"),
            via("hgl_core", "spec/hgl_core"),
        ];
        let mut s = Settings::from_config(&cfg).unwrap();
        s.api_retry = Duration::from_millis(5);
        // The fleet account of the fixtures.
        s.note_authors.push("octo".into());
        s
    }

    /// A token file named for each Forgejo profile of `cfg`, as a fleet with one sets
    /// (hgl-ai#1220); the files are not read.
    pub fn name_forgejo_tokens(cfg: &mut Config) {
        let ids: Vec<String> = cfg
            .forge
            .iter()
            .flat_map(|f| &f.profiles)
            .filter(|(_, p)| !p.provider.is_github())
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let file = format!("/nonexistent/{id}.token");
            cfg.github.profile_tokens.insert(id, file);
        }
    }

    #[cfg(feature = "integration-tests")]
    pub fn tiered_pr(s: &Settings, head: &str, main: &str, labels: &[&str]) -> serde_json::Value {
        let full = s.full("hgl-ai");
        let mut pr = json("pr-open.json");
        pr["head"]["sha"] = head.into();
        pr["head"]["repo"]["full_name"] = full.clone().into();
        pr["base"]["sha"] = main.into();
        pr["base"]["repo"]["full_name"] = full.into();
        pr["changed_files"] = 1.into();
        pr["labels"] = labels
            .iter()
            .map(|name| serde_json::json!({"name": name}))
            .collect();
        pr
    }

    /// `s` with the review receipt (ROLE-11) turned off for `repos`, as `[github.gate.<repo>]
    /// review_receipt = false` does.
    pub fn without_receipts(mut s: Settings, repos: &[&str]) -> Settings {
        for r in repos {
            s.gates.entry(r.to_string()).or_default().review_receipt = false;
        }
        s
    }

    /// `s` with `coordinator_lands` set to `on` for `repos`.
    pub fn with_coordinator_lands(mut s: Settings, repos: &[&str], on: bool) -> Settings {
        for r in repos {
            s.gates.entry(r.to_string()).or_default().coordinator_lands = on;
        }
        s
    }

    /// The second GitHub profile of the slice 2d tests (#920): its own origin and API.
    pub const PROFILE_WEB: &str = "https://ghe.example";
    pub const PROFILE_API: &str = "https://ghe.example/api/v3";
    /// The Forgejo forge of the slice 2d tests, served by a scripted transport.
    pub const FORGEJO_API: &str = "https://forge.example.test/api/v1";
    /// The credential the profiles of the slice 2d tests resolve for their repositories.
    pub const PROFILE_TOKEN: &str = "profile-writer-token";

    /// A mode-0600 file holding [`PROFILE_TOKEN`], as a repository credential.
    fn profile_credential(s: &mut Settings, repo: &str, dir: &std::path::Path) {
        let path = dir.join(format!("{repo}.token"));
        std::fs::write(&path, format!("{PROFILE_TOKEN}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        s.repo_credentials.insert(
            s.repo_name(repo),
            forge::RoleCredential {
                role: Some("coordinator".into()),
                token_file: Some(path),
                landing_token_file: None,
            },
        );
    }

    /// `repo` on the default GitHub profile with a token of its own profile.
    pub fn with_own_github_token(s: &mut Settings, repo: &str, dir: &std::path::Path) {
        profile_credential(s, repo, dir);
    }

    /// `repo` resolved to a second GitHub profile (another origin, API and credential).
    pub fn on_second_github_profile(s: &mut Settings, repo: &str, dir: &std::path::Path) {
        let owner = s.owner_for(repo).to_owned();
        s.resolved_repos.insert(
            s.repo_name(repo),
            forge::ResolvedRepo::new(
                repo,
                forge::ForgeProvider::Github,
                owner.clone(),
                PROFILE_WEB,
                PROFILE_API,
                format!("{PROFILE_WEB}/{owner}/{repo}.git"),
            ),
        );
        profile_credential(s, repo, dir);
    }

    /// `repo` resolved to Forgejo; [`forge::test_transport::CURRENT`] serves it in tests.
    pub fn on_forgejo(s: &mut Settings, repo: &str, dir: &std::path::Path) {
        let owner = s.owner_for(repo).to_owned();
        let web = FORGEJO_API.trim_end_matches("/api/v1");
        s.resolved_repos.insert(
            s.repo_name(repo),
            forge::ResolvedRepo::new(
                repo,
                forge::ForgeProvider::Forgejo,
                owner.clone(),
                web,
                FORGEJO_API,
                format!("{web}/{owner}/{repo}.git"),
            ),
        );
        profile_credential(s, repo, dir);
    }

    pub fn fixture(name: &str) -> String {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
    }

    pub fn json(name: &str) -> serde_json::Value {
        serde_json::from_str(&fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    pub fn empty_intake(repo_count: usize) -> serde_json::Value {
        use serde_json::json;
        let mut data = json!({
            "rateLimit": { "cost": 1, "remaining": 4900, "resetAt": "2100-01-01T00:00:00Z" }
        });
        for i in 0..repo_count * 2 {
            data[format!("r{i}")] = json!({
                "items": { "pageInfo": { "hasNextPage": false, "endCursor": null }, "nodes": [] }
            });
        }
        json!({ "data": data })
    }

    pub fn intake_node(
        number: u64,
        created: chrono::DateTime<chrono::Utc>,
        updated: chrono::DateTime<chrono::Utc>,
    ) -> serde_json::Value {
        serde_json::json!({
            "id": format!("item-{number}"), "number": number, "title": format!("Item {number}"),
            "createdAt": created, "updatedAt": updated, "author": { "login": "contributor" },
            "assignees": { "totalCount": 0 }, "labels": { "nodes": [] },
            "timelineItems": { "nodes": [] }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn train_requires_explicit_repo_opt_in() {
        let mut s = testutil::settings();
        let repo = "another-repo";
        s.repos.push(repo.into());
        assert!(!s.train_allowed(repo));
        s.gates.entry(repo.into()).or_default().train = true;
        assert!(s.train_allowed(repo));
        s.repos.retain(|r| r != repo);
        assert!(!s.train_allowed(repo));
    }

    #[test]
    fn a_configured_spec_repo_with_owner_bar_can_opt_into_automation() {
        let repo = "another-spec";
        let mut cfg = Config::new("test");
        cfg.github.repos.push(repo.into());
        cfg.github.spec_repos.push(repo.into());
        cfg.github.gate.insert(
            repo.into(),
            RepoGate {
                coordinator_lands: true,
                train: true,
                ..RepoGate::default()
            },
        );
        assert!(cfg.validate().is_err());
        assert!(Settings::from_config(&cfg).is_err());
        cfg.github.gate.get_mut(repo).unwrap().owner_bar = true;
        cfg.validate().unwrap();
        let s = Settings::from_config(&cfg).unwrap();
        assert!(s.coordinator_lands("Another-Spec"));
        assert!(s.train_allowed(repo));
    }

    #[test]
    fn settings_from_defaults() {
        let s = Settings::from_config(&Config::new("test")).unwrap();
        assert_eq!(s.controller.as_str(), "controller");
        assert_eq!(s.coord_interval, Duration::from_secs(300));
        let g = s.gate_rules("hgl-compiler");
        assert!(g.global_paths.iter().any(|p| p == "spec/hgl_spec"));
        assert!(g.global_paths.iter().any(|p| p == ".github/"));
        assert_eq!(g.verdicts, ["linux", "mac", "windows"]);
        assert!(g.relax_configured());
        let other = s.gate_rules("hgl_spec");
        assert!(other.verdicts.is_empty() && !other.relax_configured());
        assert!(g.receipt && other.receipt, "required by default (ROLE-11)");
        assert!(other.tier3_paths.is_empty());
        assert!(
            s.gate_rules("hgl-ai")
                .tier3_paths
                .iter()
                .any(|path| path == "crates/gh/src/land.rs")
        );
        assert!(s.pin_sources().is_empty());
        assert_eq!(short("0123456789abcdef"), "01234567");
    }

    /// A fleet of `alpha` on a Forgejo profile and `beta` on GitHub (hgl-ai#1220).
    fn mixed_fleet(profile_token: Option<&str>) -> Config {
        let mut cfg: Config = toml::from_str(
            r#"
host = "test"
[forge]
default_profile = "github"
[forge.profiles.github]
provider = "github"
owner = "acme"
web_base = "https://github.com"
api_base = "https://api.github.com"
clone_url = "https://github.com/{owner}/{repo}.git"
[forge.profiles.local]
provider = "forgejo"
owner = "acme"
web_base = "https://forge.example.test"
api_base = "https://forge.example.test/api/v1"
clone_url = "https://forge.example.test/{owner}/{repo}.git"
[forge.repos.alpha]
profile = "local"
[github]
repos = ["alpha", "beta"]
branch_prefix = "codex/"
wrapper = "beta"
token_file = "/private/github.token"
merge_token_file = "/private/merge.token"
"#,
        )
        .unwrap();
        cfg.paths.data_dir = "/nonexistent/hgl-ai-test".into();
        if let Some(file) = profile_token {
            cfg.github
                .profile_tokens
                .insert("local".into(), file.into());
        }
        cfg
    }

    #[test]
    fn each_repository_gets_its_profile_credential() {
        let cfg = mixed_fleet(Some("/private/local.token"));
        cfg.validate().unwrap();
        let s = Settings::from_config(&cfg).unwrap();
        let alpha = s.role_credential_for("alpha");
        assert_eq!(
            alpha.token_file.as_deref(),
            Some(std::path::Path::new("/private/local.token"))
        );
        assert_eq!(
            alpha.landing_token_file, None,
            "the merge token is GitHub's"
        );
        let beta = s.role_credential_for("beta");
        assert_eq!(
            beta.token_file.as_deref(),
            Some(std::path::Path::new("/private/github.token"))
        );
        assert_eq!(
            beta.landing_token_file.as_deref(),
            Some(std::path::Path::new("/private/merge.token"))
        );
        assert!(!s.github_serves("alpha") && s.github_serves("beta"));
    }

    #[test]
    fn a_forgejo_profile_without_a_token_file_is_refused_at_start_naming_the_key() {
        let cfg = mixed_fleet(None);
        cfg.validate().unwrap();
        let error = Settings::from_config(&cfg).unwrap_err().to_string();
        assert!(
            error.contains("[github.profile_tokens] local = "),
            "{error}"
        );
        assert!(!error.contains("/private/"), "{error}");
    }

    #[test]
    fn without_a_forge_table_every_repository_keeps_the_github_credential() {
        let mut cfg = Config::new("test");
        cfg.github.token_file = Some("/private/github.token".into());
        let s = Settings::from_config(&cfg).unwrap();
        assert!(s.repo_credentials.is_empty());
        for repo in &s.repos {
            assert!(s.github_serves(repo));
            assert_eq!(s.role_credential_for(repo), s.role_credential);
        }
    }

    #[test]
    fn bad_patterns_fail() {
        let mut cfg = Config::new("test");
        cfg.github.hygiene_lines = vec!["(".into()];
        assert!(Settings::from_config(&cfg).is_err());
        let mut cfg = Config::new("test");
        cfg.github.controller = "Not A Seat".into();
        assert!(Settings::from_config(&cfg).is_err());
        let mut cfg = Config::new("test");
        cfg.github.queue_priority = vec!["not-configured".into()];
        assert!(Settings::from_config(&cfg).is_err());
        cfg.github.queue_priority = vec!["hgl_core".into()];
        assert_eq!(
            Settings::from_config(&cfg).unwrap().queue_priority,
            ["hgl_core"]
        );
    }
}
