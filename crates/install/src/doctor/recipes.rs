use std::path::Path;

use hgl_ai_bus::MAX_VALUE_BYTES;
use hgl_ai_config::Config;

use super::{Check, PROBE};
use crate::hub::Hub;
use crate::sys::{Cmd, System};

// Active recipes are at most MAX_VALUE_BYTES. One extra byte makes truncation a mismatch.
const READ_LIMIT: u64 = MAX_VALUE_BYTES as u64 + 1;

enum SourceRead {
    Match,
    Different,
    Missing,
    Unreadable,
}

fn read_source(
    sys: &dyn System,
    cfg: &Config,
    gh: &Path,
    token: Option<&str>,
    source: &str,
    path: &str,
    active: &[u8],
) -> SourceRead {
    let endpoint = format!(
        "repos/{}/{source}/contents/{path}?ref=main",
        cfg.github.owner
    );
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
        .bounded_output(READ_LIMIT);
    if let Some(token) = token {
        cmd = cmd.env("GH_TOKEN", token);
    }
    match sys.query(&cmd) {
        // Reaching the limit may close the pipe and kill the writer with SIGPIPE.
        Ok(out) if out.stdout.len() >= READ_LIMIT as usize => SourceRead::Different,
        Ok(out)
            if out.ok() && !out.stdout_invalid && out.stdout.as_bytes() == active =>
        {
            SourceRead::Match
        }
        Ok(out) if out.ok() => SourceRead::Different,
        Ok(out) if out.stderr.contains("HTTP 404") || out.stdout.contains("HTTP 404") => {
            SourceRead::Missing
        }
        Ok(_) | Err(_) => SourceRead::Unreadable,
    }
}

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
        let mut sources = vec!["hgl-ai"];
        if recipe.repo != "hgl-ai" {
            sources.push(&recipe.repo);
        }
        let shown_sources = sources.join(" or ");
        let mut different = Vec::new();
        let mut unreadable = Vec::new();
        let mut matched = false;
        for source in sources {
            match read_source(sys, cfg, gh, token, source, &path, &recipe.content) {
                SourceRead::Match => {
                    checks.push(Check::ok(
                        name.clone(),
                        format!(
                            "recipe.{} revision {} matches {source} main",
                            recipe.repo, recipe.revision
                        ),
                    ));
                    matched = true;
                    break;
                }
                SourceRead::Different => different.push(source),
                SourceRead::Missing => {}
                SourceRead::Unreadable => unreadable.push(source),
            }
        }
        if matched {
            continue;
        }
        checks.push(if !unreadable.is_empty() {
            Check::warn(
                name,
                format!("cannot read {path} on {} main", unreadable.join(" or ")),
                "check GitHub access to the recipe sources and rerun doctor",
            )
        } else if !different.is_empty() {
            Check::fail(
                name,
                format!(
                    "recipe.{} revision {} differs from {path} on {} main",
                    recipe.repo,
                    recipe.revision,
                    different.join(" or ")
                ),
                format!("import the reviewed {path} from {shown_sources} main as admin"),
            )
        } else {
            Check::fail(
                name,
                format!(
                    "active recipe revision {} has no {path} on {shown_sources} main",
                    recipe.revision
                ),
                format!("restore {path} on hgl-ai or the owning repository's main"),
            )
        });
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
    async fn compares_every_active_recipe_with_its_sources() {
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
            assert!(cmd.args[5].starts_with("repos/hhenson/"));
            assert!(
                cmd.env
                    .iter()
                    .any(|(key, value)| key == "GH_TOKEN" && value == "token")
            );
            assert_eq!(cmd.timeout, Some(PROBE));
        }
    }

    #[tokio::test]
    async fn owning_repository_main_is_an_authoritative_recipe_source() {
        let dir = tempdir().unwrap();
        let f = Fake::new(dir.path(), Os::Linux);
        let cfg = Config::new("test");
        let hub = FakeHub {
            active_recipes: vec![active("alpha", "repo = 'alpha'\n", 7)],
            ..FakeHub::up()
        };
        f.on(|cmd| {
            let endpoint = cmd.args.last().unwrap();
            if endpoint.starts_with("repos/hhenson/hgl-ai/") {
                Output::failure(1, "gh: Not Found (HTTP 404)")
            } else if endpoint.starts_with("repos/hhenson/alpha/") {
                Output::success("repo = 'alpha'\n")
            } else {
                panic!("unexpected endpoint {endpoint}")
            }
        });

        let checks = checks(&f, &hub, &cfg, Path::new("/usr/bin/gh"), None).await;
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].level, Level::Ok);
        assert!(checks[0].detail.contains("matches alpha main"));
        assert_eq!(f.cmds.borrow().len(), 2);
    }

    #[tokio::test]
    async fn one_byte_over_the_active_limit_is_not_a_truncated_match() {
        let dir = tempdir().unwrap();
        let f = Fake::new(dir.path(), Os::Linux);
        let hub = FakeHub {
            active_recipes: vec![ActiveRecipe {
                repo: "alpha".into(),
                content: vec![b'x'; MAX_VALUE_BYTES],
                revision: 9,
            }],
            ..FakeHub::up()
        };
        f.on(|cmd| {
            let mut content = "x".repeat(MAX_VALUE_BYTES + 1);
            content.truncate(cmd.output_limit() as usize);
            Output::success(content)
        });

        let checks = checks(
            &f,
            &hub,
            &Config::new("test"),
            Path::new("/usr/bin/gh"),
            None,
        )
        .await;
        assert_eq!(checks[0].level, Level::Fail);
        assert!(checks[0].detail.contains("revision 9 differs"));
        assert!(
            f.cmds
                .borrow()
                .iter()
                .all(|(_, cmd)| cmd.output_limit() == READ_LIMIT)
        );
    }

    #[test]
    fn lossy_utf8_and_sigpipe_overflow_are_not_matches() {
        let dir = tempdir().unwrap();
        let f = Fake::new(dir.path(), Os::Linux);
        let cfg = Config::new("test");
        let gh = Path::new("/usr/bin/gh");
        f.on(|_| Output {
            stdout: "\u{fffd}".into(),
            stdout_invalid: true,
            ..Output::success("")
        });
        assert!(matches!(
            read_source(
                &f,
                &cfg,
                gh,
                None,
                "alpha",
                "recipes/alpha.toml",
                "\u{fffd}".as_bytes(),
            ),
            SourceRead::Different
        ));

        f.on(|_| Output {
            stdout: "x".repeat(READ_LIMIT as usize),
            ..Output::default()
        });
        assert!(matches!(
            read_source(
                &f,
                &cfg,
                gh,
                None,
                "alpha",
                "recipes/alpha.toml",
                &vec![b'x'; MAX_VALUE_BYTES],
            ),
            SourceRead::Different
        ));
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

        let empty = checks(&f, &FakeHub::up(), &cfg, Path::new("/usr/bin/gh"), None).await;
        assert_eq!(empty, [Check::ok("recipes on main", "no active recipes")]);
        let down = checks(&f, &FakeHub::down(), &cfg, Path::new("/usr/bin/gh"), None).await;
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
