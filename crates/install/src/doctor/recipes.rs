use std::path::Path;

use hgl_ai_bus::MAX_VALUE_BYTES;
use hgl_ai_config::Config;

use super::{Check, PROBE};
use crate::hub::Hub;
use crate::sys::{Cmd, System};

pub(super) async fn checks(
    sys: &dyn System,
    hub: &impl Hub,
    cfg: &Config,
    gh: &Path,
    token: Option<&str>,
) -> Vec<Check> {
    let recipes = match hub.active_recipes(cfg).await {
        Ok(recipes) => recipes,
        Err(e) => {
            return vec![Check::warn(
                "recipes on main",
                format!(
                    "cannot read active recipes: {}",
                    hgl_ai_proto::redact::single_line(&e, 160)
                ),
                "check hub access and rerun doctor",
            )];
        }
    };
    if recipes.is_empty() {
        return vec![Check::ok("recipes on main", "no active recipes")];
    }
    let mut checks = Vec::new();
    for recipe in recipes {
        if hgl_ai_proto::build::check_repo(&recipe.repo).is_err() {
            checks.push(Check::fail(
                "recipe on main",
                format!(
                    "active recipe has invalid repository name {:?}",
                    hgl_ai_proto::redact::single_line(&recipe.repo, 100)
                ),
                "remove the invalid recipe from the hub as admin",
            ));
            continue;
        }
        let name = format!("recipe {}", recipe.repo);
        let path = format!("recipes/{}.toml", recipe.repo);
        let endpoint = format!("repos/{}/hgl-ai/contents/{path}?ref=main", cfg.github.owner);
        let mut cmd = Cmd::unattended(gh.display().to_string())
            .args([
                "api",
                "--hostname",
                "github.com",
                "-H",
                "Accept: application/vnd.github.raw+json",
                &endpoint,
            ])
            .env("GH_DEBUG", "")
            .env("GH_PROMPT_DISABLED", "1")
            .timeout(PROBE)
            .bounded_output(MAX_VALUE_BYTES as u64);
        if let Some(token) = token {
            cmd = cmd.env("GH_TOKEN", token);
        }
        let check = match sys.query(&cmd) {
            Ok(out) if out.ok() && out.stdout.as_bytes() == recipe.content => Check::ok(
                name,
                format!(
                    "recipe.{} revision {} matches hgl-ai main",
                    recipe.repo, recipe.revision
                ),
            ),
            Ok(out) if out.ok() => Check::fail(
                name,
                format!(
                    "recipe.{} revision {} differs from {path} on hgl-ai main",
                    recipe.repo, recipe.revision
                ),
                format!("import {path} from hgl-ai main as admin"),
            ),
            Ok(out) if out.stderr.contains("HTTP 404") || out.stdout.contains("HTTP 404") => {
                Check::fail(
                    name,
                    format!(
                        "active recipe revision {} has no {path} on hgl-ai main",
                        recipe.revision
                    ),
                    format!(
                        "restore {path} on hgl-ai main or remove the stale active recipe as admin"
                    ),
                )
            }
            Ok(out) => Check::warn(
                name,
                format!("cannot read {path} on hgl-ai main ({})", out.status_text()),
                "check GitHub access to hgl-ai and rerun doctor",
            ),
            Err(_) => Check::warn(
                name,
                format!("cannot run gh to read {path} on hgl-ai main"),
                "check GitHub access to hgl-ai and rerun doctor",
            ),
        };
        checks.push(check);
    }
    checks
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::Os;
    use crate::doctor::Level;
    use crate::hub::ActiveRecipe;
    use crate::hub::fake::FakeHub;
    use crate::sys::Output;
    use crate::sys::fake::Fake;

    fn active(repo: &str, content: &str, revision: u64) -> ActiveRecipe {
        ActiveRecipe {
            repo: repo.into(),
            content: content.as_bytes().to_vec(),
            revision,
        }
    }

    #[tokio::test]
    async fn compares_every_active_recipe_with_hgl_ai_main() {
        let dir = tempdir().unwrap();
        let f = Fake::new(dir.path(), Os::Linux);
        let cfg = Config::new("test");
        let hub = FakeHub {
            active_recipes: vec![
                active("alpha", "repo = 'alpha'\n", 7),
                active("beta", "old\n", 2),
                active("gamma", "orphaned\n", 4),
            ],
            ..FakeHub::up()
        };
        f.on(|cmd| {
            assert_eq!(
                cmd.args[..5],
                [
                    "api",
                    "--hostname",
                    "github.com",
                    "-H",
                    "Accept: application/vnd.github.raw+json"
                ]
            );
            let endpoint = cmd.args.last().unwrap();
            if endpoint.contains("/alpha.toml?") {
                Output::success("repo = 'alpha'\n")
            } else if endpoint.contains("/beta.toml?") {
                Output::success("new\n")
            } else {
                Output::failure(1, "gh: Not Found (HTTP 404)")
            }
        });

        let checks = checks(&f, &hub, &cfg, Path::new("/usr/bin/gh"), Some("token")).await;
        assert_eq!(checks.len(), 3);
        assert_eq!(checks[0].level, Level::Ok);
        assert!(checks[0].detail.contains("revision 7 matches"));
        assert_eq!(checks[1].level, Level::Fail);
        assert!(checks[1].detail.contains("revision 2 differs"));
        assert_eq!(checks[2].level, Level::Fail);
        assert!(checks[2].detail.contains("has no recipes/gamma.toml"));
        for (_, cmd) in f.cmds.borrow().iter() {
            assert_eq!(cmd.args[0], "api");
            assert!(cmd.args[5].starts_with("repos/hhenson/hgl-ai/contents/recipes/"));
            assert!(
                cmd.env
                    .iter()
                    .any(|(key, value)| key == "GH_TOKEN" && value == "token")
            );
            assert_eq!(cmd.timeout, Some(PROBE));
        }
    }

    #[tokio::test]
    async fn unreadable_sources_warn_without_leaking_diagnostics() {
        let dir = tempdir().unwrap();
        let f = Fake::new(dir.path(), Os::Linux);
        let cfg = Config::new("test");
        let hub = FakeHub {
            active_recipes: vec![active("alpha", "active", 1)],
            ..FakeHub::up()
        };
        f.on(|_| Output::failure(1, "secret-in-diagnostic\n\x1b[31m"));
        let actual = checks(&f, &hub, &cfg, Path::new("/usr/bin/gh"), None).await;
        assert_eq!(actual[0].level, Level::Warn);
        assert!(actual[0].detail.contains("cannot read"));
        assert!(!actual[0].line().contains("secret-in-diagnostic"));
        assert!(!actual[0].line().contains('\x1b'));

        let empty = checks(
            &f,
            &FakeHub::up(),
            &cfg,
            Path::new("/usr/bin/gh"),
            None,
        )
        .await;
        assert_eq!(empty, [Check::ok("recipes on main", "no active recipes")]);
        let down = checks(
            &f,
            &FakeHub::down(),
            &cfg,
            Path::new("/usr/bin/gh"),
            None,
        )
        .await;
        assert_eq!(down[0].name, "recipes on main");
        assert_eq!(down[0].level, Level::Warn);
    }

    #[tokio::test]
    async fn invalid_active_recipe_name_is_not_sent_to_github() {
        let dir = tempdir().unwrap();
        let f = Fake::new(dir.path(), Os::Linux);
        let hub = FakeHub {
            active_recipes: vec![active("../alpha", "active", 1)],
            ..FakeHub::up()
        };
        let checks = checks(
            &f,
            &hub,
            &Config::new("test"),
            Path::new("/usr/bin/gh"),
            None,
        )
        .await;
        assert_eq!(checks[0].level, Level::Fail);
        assert!(f.cmds.borrow().is_empty());
    }
}
