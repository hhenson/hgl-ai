//! `doctor`'s recipe drift check: each active recipe against `recipes/<repo>.toml` on `main`
//! of its sources, each read from the forge its repository resolves to (`[forge]`, #839).

use std::future::Future;
use std::pin::Pin;

use hgl_ai_bus::MAX_VALUE_BYTES;
use hgl_ai_config::Config;

use super::Check;
use crate::hub::Hub;

/// A file's content on `main`: `Ok(None)` when there is none there.
pub type MainFile<'a> = Pin<Box<dyn Future<Output = Result<Option<Vec<u8>>, String>> + Send + 'a>>;

/// Reads a file on a repository's `main` through the forge port, which the provider serves
/// (CRATE-1): `doctor` names no forge, owner or provider. The `hgl-ai` binary supplies it.
pub trait ForgeFiles: Send + Sync {
    /// `path` on `main` of `repo`, from the forge `cfg` resolves `repo` to; `Ok(None)` when
    /// `main` has no such file. An error is short and carries no reply text.
    fn main_file<'a>(&'a self, cfg: &'a Config, repo: &'a str, path: &'a str) -> MainFile<'a>;
}

enum SourceRead {
    Match,
    Different,
    Missing,
    Unreadable,
}

async fn read_source(
    files: &dyn ForgeFiles,
    cfg: &Config,
    source: &str,
    path: &str,
    active: &[u8],
) -> SourceRead {
    match files.main_file(cfg, source, path).await {
        // Active recipes are at most MAX_VALUE_BYTES: a longer file is not one.
        Ok(Some(content)) if content.len() > MAX_VALUE_BYTES => SourceRead::Different,
        Ok(Some(content)) if content == active => SourceRead::Match,
        Ok(Some(_)) => SourceRead::Different,
        Ok(None) => SourceRead::Missing,
        Err(_) => SourceRead::Unreadable,
    }
}

pub(super) async fn checks(hub: &impl Hub, cfg: &Config, files: &dyn ForgeFiles) -> Vec<Check> {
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
        let sources_len = sources.len();
        let mut different = Vec::new();
        let mut unreadable = Vec::new();
        let mut unconfigured = Vec::new();
        let mut matched = false;
        for source in sources {
            if cfg.resolve_forge_repo(source).is_err() {
                unconfigured.push(source);
                continue;
            }
            match read_source(files, cfg, source, &path, &recipe.content).await {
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
                "check forge access to the recipe sources and rerun doctor",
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
        } else if unconfigured.len() == sources_len {
            Check::warn(
                name,
                format!("no forge is configured for {}", unconfigured.join(" or ")),
                "list the recipe's repository in github.repos with a [forge] profile",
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
    use std::sync::Mutex;

    use super::*;
    use crate::doctor::Level;
    use crate::hub::ActiveRecipe;
    use crate::hub::fake::FakeHub;

    type Reply = Result<Option<Vec<u8>>, String>;
    type Replies = Box<dyn Fn(&str, &str) -> Reply + Send + Sync>;

    /// Replies from a function of repository and path; records each read.
    struct Files {
        seen: Mutex<Vec<(String, String)>>,
        reply: Replies,
    }

    impl Files {
        fn new(reply: impl Fn(&str, &str) -> Reply + Send + Sync + 'static) -> Files {
            Files {
                seen: Mutex::new(Vec::new()),
                reply: Box::new(reply),
            }
        }
        fn seen(&self) -> Vec<(String, String)> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl ForgeFiles for Files {
        fn main_file<'a>(&'a self, _: &'a Config, repo: &'a str, path: &'a str) -> MainFile<'a> {
            self.seen.lock().unwrap().push((repo.into(), path.into()));
            let out = (self.reply)(repo, path);
            Box::pin(async move { out })
        }
    }

    fn file(text: &str) -> Reply {
        Ok(Some(text.as_bytes().to_vec()))
    }

    // Synthetic fleet inventory: hgl-ai and three repositories on a synthetic forge.
    const FLEET: &str = r#"
host = "test"
[github]
repos = ["hgl-ai", "alpha", "beta", "gamma"]
branch_prefix = ""
wrapper = "w"
[forge]
default_profile = "code"
[forge.profiles.code]
provider = "forgejo"
owner = "fixture-owner"
web_base = "https://forge.example.test/forge"
api_base = "https://forge.example.test/forge/api/v1"
clone_url = "https://forge.example.test/forge/{owner}/{repo}.git"
"#;

    fn config(text: &str) -> Config {
        let cfg: Config = toml::from_str(text).unwrap();
        cfg.validate().unwrap();
        cfg
    }

    fn active(repo: &str, content: &str, revision: u64) -> ActiveRecipe {
        ActiveRecipe {
            repo: repo.into(),
            content: content.as_bytes().to_vec(),
            revision,
        }
    }

    #[tokio::test]
    async fn compares_every_active_recipe_with_its_sources() {
        let hub = FakeHub {
            active_recipes: vec![
                active("alpha", "repo = 'alpha'\n", 7),
                active("beta", "old\n", 2),
                active("gamma", "orphaned\n", 4),
            ],
            ..FakeHub::up()
        };
        let files = Files::new(|_, path| match path {
            "recipes/alpha.toml" => file("repo = 'alpha'\n"),
            "recipes/beta.toml" => file("new\n"),
            _ => Ok(None),
        });

        let checks = checks(&hub, &config(FLEET), &files).await;
        assert_eq!(checks.len(), 3);
        assert_eq!(checks[0].level, Level::Ok);
        assert!(checks[0].detail.contains("revision 7 matches hgl-ai main"));
        assert_eq!(checks[1].level, Level::Fail);
        assert!(checks[1].detail.contains("revision 2 differs"));
        assert_eq!(checks[2].level, Level::Fail);
        assert!(checks[2].detail.contains("has no recipes/gamma.toml"));
        assert_eq!(
            files.seen()[0],
            ("hgl-ai".into(), "recipes/alpha.toml".into())
        );
    }

    #[tokio::test]
    async fn owning_repository_main_is_an_authoritative_recipe_source() {
        let hub = FakeHub {
            active_recipes: vec![active("alpha", "repo = 'alpha'\n", 7)],
            ..FakeHub::up()
        };
        let files = Files::new(|repo, _| match repo {
            "hgl-ai" => Ok(None),
            "alpha" => file("repo = 'alpha'\n"),
            other => panic!("unexpected repository {other}"),
        });

        let checks = checks(&hub, &config(FLEET), &files).await;
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].level, Level::Ok);
        assert!(checks[0].detail.contains("matches alpha main"));
        assert_eq!(files.seen().len(), 2);
    }

    /// A source outside the fleet inventory has no forge to read: it is never read, and a
    /// recipe with no configured source warns instead of failing as missing.
    #[tokio::test]
    async fn a_source_with_no_configured_forge_is_not_read() {
        let hub = FakeHub {
            active_recipes: vec![active("delta", "active", 1)],
            ..FakeHub::up()
        };
        let files = Files::new(|_, _| Ok(None));
        let actual = checks(&hub, &config(FLEET), &files).await;
        assert_eq!(actual[0].level, Level::Fail, "{}", actual[0].line());
        assert!(actual[0].detail.contains("has no recipes/delta.toml"));
        assert_eq!(
            files.seen(),
            [("hgl-ai".into(), "recipes/delta.toml".into())]
        );

        let outside = config(&FLEET.replace("\"hgl-ai\", ", ""));
        let files = Files::new(|_, _| panic!("no source is configured"));
        let actual = checks(&hub, &outside, &files).await;
        assert_eq!(actual[0].level, Level::Warn, "{}", actual[0].line());
        assert!(
            actual[0]
                .detail
                .contains("no forge is configured for hgl-ai or delta")
        );
    }

    #[tokio::test]
    async fn one_byte_over_the_active_limit_is_not_a_match() {
        let hub = FakeHub {
            active_recipes: vec![ActiveRecipe {
                repo: "alpha".into(),
                content: vec![b'x'; MAX_VALUE_BYTES],
                revision: 9,
            }],
            ..FakeHub::up()
        };
        let files = Files::new(|_, _| Ok(Some(vec![b'x'; MAX_VALUE_BYTES + 1])));
        let checks = checks(&hub, &config(FLEET), &files).await;
        assert_eq!(checks[0].level, Level::Fail);
        assert!(checks[0].detail.contains("revision 9 differs"));
    }

    #[tokio::test]
    async fn unreadable_sources_warn_without_leaking_diagnostics() {
        let cfg = config(FLEET);
        let hub = FakeHub {
            active_recipes: vec![active("alpha", "active", 1)],
            ..FakeHub::up()
        };
        let files = Files::new(|_, _| Err("secret-in-diagnostic\n\x1b[31m".into()));
        let actual = checks(&hub, &cfg, &files).await;
        assert_eq!(actual[0].level, Level::Warn);
        assert!(actual[0].detail.contains("cannot read"));
        assert!(!actual[0].line().contains("secret-in-diagnostic"));
        assert!(!actual[0].line().contains('\x1b'));

        let empty = checks(&FakeHub::up(), &cfg, &files).await;
        assert_eq!(empty, [Check::ok("recipes on main", "no active recipes")]);
        let down = checks(&FakeHub::down(), &cfg, &files).await;
        assert_eq!(down[0].name, "recipes on main");
        assert_eq!(down[0].level, Level::Warn);
    }

    #[tokio::test]
    async fn invalid_active_recipe_name_is_not_sent_to_a_forge() {
        let hub = FakeHub {
            active_recipes: vec![active("../alpha", "active", 1)],
            ..FakeHub::up()
        };
        let files = Files::new(|repo, path| panic!("unexpected read {repo} {path}"));
        let checks = checks(&hub, &config(FLEET), &files).await;
        assert_eq!(checks[0].level, Level::Fail);
        assert!(files.seen().is_empty());
    }
}
