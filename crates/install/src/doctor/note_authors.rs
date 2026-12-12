//! hgl-ai#1905: a fleet comment on a forge-served repository is posted by the account of
//! that forge's token, and the coordinator reads a comment as a note only from
//! `[github] note_authors` (or the owner). A forge token whose account is not listed posts
//! Ready comments nobody reads, so `doctor` fails it.

use std::collections::BTreeMap;
use std::sync::Arc;

use hgl_ai_config::Config;
use hgl_ai_forge::http::Transport;

use super::Check;
use crate::forge::api::{Client, Req};
use crate::forge::verify::short;
use crate::sys::System;

const NAME: &str = "note authors";

/// Whether `login` is one of `authors` or the owner, in any letter case, a `[bot]` suffix aside.
fn listed(cfg: &Config, login: &str) -> bool {
    let bare = |l: &str| l.strip_suffix("[bot]").unwrap_or(l).to_ascii_lowercase();
    let login = bare(login);
    !login.is_empty()
        && cfg
            .github
            .note_authors
            .iter()
            .chain(std::iter::once(&cfg.github.owner))
            .any(|a| bare(a) == login)
}

/// One check per forge profile that serves a configured repository and has a token here.
/// `transport` is the HTTP client's (scripted in tests).
pub(super) async fn checks(
    sys: &dyn System,
    cfg: &Config,
    transport: Arc<dyn Transport>,
) -> Vec<Check> {
    // Profile → (API base, token file, the repositories it serves).
    let mut profiles: BTreeMap<String, (String, String, Vec<String>)> = BTreeMap::new();
    for repo in &cfg.github.repos {
        let Ok(resolved) = cfg.resolve_forge_repo(repo) else {
            continue;
        };
        // GitHub's note author is configured beside its token; this check is the forges'.
        if resolved.provider.is_github() {
            continue;
        }
        let Some(file) = cfg.profile_token_file(&resolved) else {
            continue;
        };
        profiles
            .entry(resolved.profile_id.clone())
            .or_insert_with(|| (resolved.api_base.clone(), file.to_string(), Vec::new()))
            .2
            .push(repo.clone());
    }
    let mut out = Vec::new();
    for (profile, (api, file, repos)) in profiles {
        let repos = repos.join(", ");
        let Ok(token) = sys.read_to_string(&sys.env().expand(&file)) else {
            out.push(Check::warn(
                NAME,
                format!("forge profile {profile} ({repos}): cannot read its token file"),
                "check [github.profile_tokens]",
            ));
            continue;
        };
        let client = Client::with_transport(api, transport.clone());
        let who = match client.send(Req::get("/user", token.trim())).await {
            Ok(r) if r.ok() => r.json(),
            Ok(r) => {
                out.push(Check::warn(
                    NAME,
                    format!(
                        "forge profile {profile} ({repos}): the forge answered {} for the token's account",
                        r.status
                    ),
                    "check the token in [github.profile_tokens]",
                ));
                continue;
            }
            Err(_) => {
                out.push(Check::warn(
                    NAME,
                    format!("forge profile {profile} ({repos}): the forge did not answer"),
                    "rerun doctor when the forge is up",
                ));
                continue;
            }
        };
        let login = who
            .as_ref()
            .and_then(|v| v["login"].as_str())
            .unwrap_or_default()
            .to_string();
        out.push(if listed(cfg, &login) {
            Check::ok(
                NAME,
                format!("forge profile {profile} posts as {}", short(&login)),
            )
        } else {
            Check::fail(
                NAME,
                format!(
                    "forge profile {profile} ({repos}) posts as {:?}, not in [github] note_authors: its Ready comments are not read",
                    short(&login)
                ),
                format!("add {:?} to [github] note_authors", short(&login)),
            )
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use hgl_ai_config::ForgeProvider;
    use hgl_ai_forge::http::{Boxed, Reply, Request};

    use super::super::Level;
    use super::super::tests::healthy;
    use super::*;

    /// A forge whose `/user` names `0`.
    struct Account(&'static str);

    impl Transport for Account {
        fn send<'a>(&'a self, req: Request<'a>) -> Boxed<'a, hgl_ai_forge::Result<Reply>> {
            assert_eq!(req.url, "https://forge.example.test/api/v1/user");
            assert_eq!(req.authorization, Some("token forge-token"));
            let body = serde_json::json!({"login": self.0}).to_string();
            Box::pin(async move { Ok(Reply::new(200, body)) })
        }
    }

    fn forge_served(f: &crate::sys::fake::Fake) -> Config {
        let mut cfg = crate::load_config(f, &f.env).unwrap().unwrap();
        cfg.github.owner = hgl_ai_config::default_legacy_owner();
        cfg.github.legacy_presence = Default::default();
        cfg.forge = Some(hgl_ai_config::Forge {
            default_profile: Some("forge".into()),
            profiles: BTreeMap::from([(
                "forge".into(),
                hgl_ai_config::ForgeProfile {
                    provider: ForgeProvider::Forgejo,
                    owner: "fixture-owner".into(),
                    web_base: "https://forge.example.test".into(),
                    api_base: "https://forge.example.test/api/v1".into(),
                    clone_url: "https://forge.example.test/{owner}/{repo}.git".into(),
                },
            )]),
            ..Default::default()
        });
        cfg.github.repos = vec!["hgl-ai".into()];
        cfg.github.note_authors = vec!["hhenson-hgl-bot".into()];
        cfg.github.profile_tokens =
            BTreeMap::from([("forge".into(), "~/.config/hgl-ai/forge.token".into())]);
        let token = f.env.home.join(".config/hgl-ai/forge.token");
        crate::sys::write_atomic(&token, b"forge-token\n", 0o600).unwrap();
        cfg
    }

    /// hgl-ai#1905: a forge token whose account is not a note author fails, naming the
    /// account and the repositories; listed (in any case), it passes.
    #[tokio::test]
    async fn a_forge_account_that_is_not_a_note_author_fails() {
        let d = tempfile::tempdir().unwrap();
        let f = healthy(d.path());
        let mut cfg = forge_served(&f);
        let got = checks(&f, &cfg, Arc::new(Account("hgl-bot"))).await;
        let [check] = &got[..] else { panic!("{got:?}") };
        assert_eq!(check.level, Level::Fail, "{check:?}");
        assert!(check.line().contains("\"hgl-bot\""), "{}", check.line());
        assert!(check.line().contains("hgl-ai"), "{}", check.line());

        cfg.github.note_authors.push("HGL-Bot".into());
        let got = checks(&f, &cfg, Arc::new(Account("hgl-bot"))).await;
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].level, Level::Ok, "{got:?}");

        // A repository GitHub serves is not this check's.
        cfg.forge = None;
        cfg.github.profile_tokens.clear();
        assert!(checks(&f, &cfg, Arc::new(Account("x"))).await.is_empty());
    }
}
