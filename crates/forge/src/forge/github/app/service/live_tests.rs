//! Two throwaway RSA keys, real Unix socket and runtime files; GitHub is scripted.

use super::*;
use crate::forge::http::{Boxed, Method, Reply, Request};
use chrono::{Duration as ChronoDuration, Utc};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

const CONFIG: &str = include_str!("../../../../../../../examples/release-back.toml");
const APPS: &str = include_str!("../../../../../../../examples/release-back-apps.toml");

struct Exchange {
    repos: Vec<String>,
    owner: String,
    generation: usize,
    overscope: bool,
}

impl Transport for Exchange {
    fn send<'a>(&'a self, req: Request<'a>) -> Boxed<'a, Result<Reply>> {
        Box::pin(async move {
            assert_eq!(req.method, Method::Post);
            assert_eq!(req.authorization.unwrap().split('.').count(), 3);
            let release = req.url.ends_with("/201/access_tokens");
            assert!(release || req.url.ends_with("/202/access_tokens"));
            let mut permissions = if release {
                json!({"contents":"write"})
            } else if self.repos == ["homebrew-hgraph"] {
                json!({"contents":"write","pull_requests":"write","checks":"read","statuses":"read"})
            } else {
                json!({"actions":"read","issues":"write"})
            };
            assert_eq!(
                req.body.unwrap(),
                &json!({"repositories":self.repos, "permissions":permissions})
            );
            permissions["metadata"] = "read".into();
            if !release && self.overscope {
                permissions["actions"] = "write".into();
            }
            let role = if release { "release" } else { "fleet" };
            let repos: Vec<_> = self
                .repos
                .iter()
                .map(|r| json!({"full_name": format!("{}/{r}", self.owner)}))
                .collect();
            let grant = json!({
                "token": format!("fixture-installation-{role}-{}", self.generation),
                "permissions":permissions,
                "expires_at": Utc::now() + ChronoDuration::hours(1),
                "repositories":repos,
            });
            Ok(Reply::new(201, grant.to_string()))
        })
    }
}

#[tokio::test]
async fn fixture_signers_refresh_both_files_and_refuse_a_broader_fleet_grant() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg: Config = toml::from_str(CONFIG).unwrap();
    cfg.validate().unwrap();
    crate::Settings::from_config(&cfg).unwrap();
    let expected: Vec<_> = cfg
        .resolve_forge_repos()
        .unwrap()
        .into_iter()
        .filter(|(_, fork)| !fork.provider.is_github())
        .map(|(repo, _)| repo)
        .collect();
    let release = cfg.release.as_mut().unwrap();
    assert_eq!(release.repos.keys().cloned().collect::<Vec<_>>(), expected);
    assert!(cfg.scheduler.schedules.is_empty());
    let push = dir.path().join("push");
    let api = dir.path().join("api");
    release
        .credentials
        .insert("github".into(), push.display().to_string());
    release.api_token_file = Some(api.display().to_string());

    let tap_push = dir.path().join("tap-push");
    let tap_api = dir.path().join("tap-api");
    cfg.github.tap.api_token_file = Some(tap_api.display().to_string());
    cfg.github.tap.push_token_file = Some(tap_push.display().to_string());
    let apps = dir.path().join("apps.toml");
    std::fs::write(&apps, APPS).unwrap();
    let mut service = ReleaseCredentials::load(&cfg, &apps).unwrap();
    let mut signer = ReleaseCredentials::load(&cfg, &apps).unwrap();
    for (name, app) in [
        ("push.pem", &mut service.apps.release),
        ("api.pem", &mut signer.apps.fleet),
    ] {
        app.private_key = dir.path().join(name);
        assert!(
            Command::new("openssl")
                .args(["genrsa", "-out"])
                .arg(&app.private_key)
                .arg("2048")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        );
    }
    // Verification mints and validates both tokens without publishing either. A failed tick
    // leaves both old files alone; a redelivery gets an entirely fresh pair.
    for (generation, grant, verify, overscope) in [
        (1, Grant::Source, true, false),
        (2, Grant::Source, false, false),
        (3, Grant::Source, false, true),
        (4, Grant::Tap, false, false),
        (5, Grant::Tap, false, true),
        (6, Grant::Source, false, false),
    ] {
        let repos = match grant {
            Grant::Source => service.repos.clone(),
            Grant::Tap => vec!["homebrew-hgraph".into()],
        };
        let owner = service.profile.owner.clone();
        let exchange = || {
            Box::new(Exchange {
                repos: repos.clone(),
                owner: owner.clone(),
                generation,
                overscope,
            })
        };
        signer.http = exchange();
        service.http = exchange();
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let serve = signer.serve_on(server.into_std().unwrap());
        let (server_result, result) = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::join!(
                serve,
                service.refresh_from(grant, verify, async { Ok(client) })
            )
        })
        .await
        .unwrap();
        assert_eq!(server_result.is_err(), overscope);
        assert_eq!(result.is_err(), overscope);
        if generation < 4 {
            assert!(!tap_push.exists() && !tap_api.exists());
        } else {
            assert_eq!(
                std::fs::read_to_string(&tap_api).unwrap(),
                "fixture-installation-fleet-4"
            );
        }
        if verify {
            assert!(!push.exists() && !api.exists());
        } else {
            let expected = if overscope {
                generation - 1
            } else {
                generation
            };
            let paths = match grant {
                Grant::Source => [(&push, "release"), (&api, "fleet")],
                Grant::Tap => {
                    assert_eq!(
                        std::fs::read_to_string(&api).unwrap(),
                        "fixture-installation-fleet-2"
                    );
                    [(&tap_push, "release"), (&tap_api, "fleet")]
                }
            };
            for (path, role) in paths {
                assert_eq!(
                    std::fs::read_to_string(path).unwrap(),
                    format!("fixture-installation-{role}-{expected}")
                );
                assert_eq!(
                    std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
    }
}
