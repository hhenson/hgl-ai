//! `doctor`'s recipe drift check: each active recipe against `recipes/<repo>.toml` on `main`
//! of its sources, each read from the forge its repository resolves to (`[forge]`, #839).

use std::future::Future;
use std::pin::Pin;

use hgl_ai_bus::MAX_VALUE_BYTES;
use hgl_ai_config::Config;
use serde::Serialize;

use super::Check;
use crate::hub::{ActiveRecipe, Hub};

/// A file read from `main` at its resolved commit head (`content: None` when absent there).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainBlob {
    pub head: String,
    pub content: Option<Vec<u8>>,
    /// Display label of the profile that served this file.
    pub forge: Option<String>,
}

/// A file's content on `main` at its resolved commit head: `content: None` when absent there.
pub type MainFile<'a> = Pin<Box<dyn Future<Output = Result<MainBlob, String>> + Send + 'a>>;

/// Reads a file on a repository's `main` through the forge port, which the provider serves
/// (CRATE-1): `doctor` names no forge, owner or provider. The `hgl-ai` binary supplies it.
pub trait ForgeFiles: Send + Sync {
    /// `path` on `main` of `repo` at its resolved commit head, from the forge `cfg` resolves
    /// `repo` to; `content: None` when `main` has no such file. An error is short and carries
    /// no reply text.
    fn main_file<'a>(&'a self, cfg: &'a Config, repo: &'a str, path: &'a str) -> MainFile<'a>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecipeStatus {
    Match,
    Different,
    Missing,
    Unreadable,
    Unconfigured,
    InvalidName,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecipeSourceOutcome {
    Match,
    Different,
    Missing,
    Unreadable,
    Unconfigured,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecipeSourceCheck {
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forge: Option<String>,
    pub outcome: RecipeSourceOutcome,
}

impl RecipeSourceCheck {
    fn main_label(&self) -> String {
        let mut label = format!("{} main", self.source);
        if let Some(head) = self.head.as_deref().filter(|h| !h.is_empty()) {
            label.push_str(&format!(" ({})", short_sha(head)));
        }
        if let Some(forge) = &self.forge {
            label.push_str(&format!(" via {forge}"));
        }
        label
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecipeCheck {
    pub repo: String,
    pub revision: u64,
    pub path: String,
    pub status: RecipeStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    pub sources: Vec<RecipeSourceCheck>,
}

impl RecipeCheck {
    pub fn into_doctor_check(&self) -> Check {
        match self.status {
            RecipeStatus::InvalidName => Check::fail(
                "recipe on main",
                self.detail.clone(),
                self.fix.clone().unwrap_or_default(),
            ),
            RecipeStatus::Match => Check::ok(format!("recipe {}", self.repo), self.detail.clone()),
            RecipeStatus::Different | RecipeStatus::Missing => Check::fail(
                format!("recipe {}", self.repo),
                self.detail.clone(),
                self.fix.clone().unwrap_or_default(),
            ),
            RecipeStatus::Unreadable | RecipeStatus::Unconfigured => Check::warn(
                format!("recipe {}", self.repo),
                self.detail.clone(),
                self.fix.clone().unwrap_or_default(),
            ),
        }
    }
}

fn short_sha(sha: &str) -> &str {
    &sha[..sha.len().min(8)]
}

fn format_source_heads<'a>(sources: impl Iterator<Item = &'a RecipeSourceCheck>) -> String {
    sources
        .map(RecipeSourceCheck::main_label)
        .collect::<Vec<_>>()
        .join(" or ")
}

async fn read_source(
    files: &dyn ForgeFiles,
    cfg: &Config,
    source: &str,
    path: &str,
    active: &[u8],
) -> RecipeSourceCheck {
    match files.main_file(cfg, source, path).await {
        // Active recipes are at most MAX_VALUE_BYTES: a longer file is not one.
        Ok(blob) => {
            let outcome = match blob.content {
                Some(content) if content.len() > MAX_VALUE_BYTES => RecipeSourceOutcome::Different,
                Some(content) if content == active => RecipeSourceOutcome::Match,
                Some(_) => RecipeSourceOutcome::Different,
                None => RecipeSourceOutcome::Missing,
            };
            RecipeSourceCheck {
                source: source.into(),
                head: Some(blob.head),
                forge: blob.forge,
                outcome,
            }
        }
        Err(_) => RecipeSourceCheck {
            source: source.into(),
            head: None,
            forge: None,
            outcome: RecipeSourceOutcome::Unreadable,
        },
    }
}

/// Compare one active hub recipe against `recipes/<repo>.toml` on `main` of `hgl-ai` and
/// the owning repository, pinned at each source's resolved `main` commit head.
pub async fn check_active_recipe(
    cfg: &Config,
    recipe: &ActiveRecipe,
    files: &dyn ForgeFiles,
) -> RecipeCheck {
    let path = format!("recipes/{}.toml", recipe.repo);
    if hgl_ai_proto::build::check_repo(&recipe.repo).is_err() {
        return RecipeCheck {
            repo: recipe.repo.clone(),
            revision: recipe.revision,
            path,
            status: RecipeStatus::InvalidName,
            detail: format!(
                "active recipe has invalid repository name {:?}",
                hgl_ai_proto::redact::single_line(&recipe.repo, 100)
            ),
            fix: Some("remove the invalid recipe from the hub as admin".into()),
            sources: Vec::new(),
        };
    }
    let mut sources = vec!["hgl-ai"];
    if recipe.repo != "hgl-ai" {
        sources.push(&recipe.repo);
    }
    let shown_sources = sources.join(" or ");
    let sources_len = sources.len();
    let mut checked = Vec::new();
    for source in sources {
        if cfg.resolve_forge_repo(source).is_err() {
            checked.push(RecipeSourceCheck {
                source: source.into(),
                head: None,
                forge: None,
                outcome: RecipeSourceOutcome::Unconfigured,
            });
            continue;
        }
        let read = read_source(files, cfg, source, &path, &recipe.content).await;
        if read.outcome == RecipeSourceOutcome::Match {
            let main = read.main_label();
            checked.push(read);
            return RecipeCheck {
                repo: recipe.repo.clone(),
                revision: recipe.revision,
                path,
                status: RecipeStatus::Match,
                detail: format!(
                    "recipe.{} revision {} matches {main}",
                    recipe.repo, recipe.revision
                ),
                fix: None,
                sources: checked,
            };
        }
        checked.push(read);
    }

    let unreadable: Vec<&str> = checked
        .iter()
        .filter(|s| s.outcome == RecipeSourceOutcome::Unreadable)
        .map(|s| s.source.as_str())
        .collect();
    let has_different = checked
        .iter()
        .any(|s| s.outcome == RecipeSourceOutcome::Different);
    let unconfigured: Vec<&str> = checked
        .iter()
        .filter(|s| s.outcome == RecipeSourceOutcome::Unconfigured)
        .map(|s| s.source.as_str())
        .collect();

    if !unreadable.is_empty() {
        RecipeCheck {
            repo: recipe.repo.clone(),
            revision: recipe.revision,
            path: path.clone(),
            status: RecipeStatus::Unreadable,
            detail: format!("cannot read {path} on {} main", unreadable.join(" or ")),
            fix: Some("check forge access to the recipe sources and rerun doctor".into()),
            sources: checked,
        }
    } else if has_different {
        let different = format_source_heads(
            checked
                .iter()
                .filter(|s| s.outcome == RecipeSourceOutcome::Different),
        );
        RecipeCheck {
            repo: recipe.repo.clone(),
            revision: recipe.revision,
            path: path.clone(),
            status: RecipeStatus::Different,
            detail: format!(
                "recipe.{} revision {} differs from {path} on {different}",
                recipe.repo, recipe.revision
            ),
            fix: Some(format!(
                "import the reviewed {path} from {shown_sources} main as admin"
            )),
            sources: checked,
        }
    } else if unconfigured.len() == sources_len {
        RecipeCheck {
            repo: recipe.repo.clone(),
            revision: recipe.revision,
            path,
            status: RecipeStatus::Unconfigured,
            detail: format!("no forge is configured for {}", unconfigured.join(" or ")),
            fix: Some("list the recipe's repository in github.repos with a [forge] profile".into()),
            sources: checked,
        }
    } else {
        let missing = format_source_heads(
            checked
                .iter()
                .filter(|s| s.outcome == RecipeSourceOutcome::Missing),
        );
        RecipeCheck {
            repo: recipe.repo.clone(),
            revision: recipe.revision,
            path: path.clone(),
            status: RecipeStatus::Missing,
            detail: format!(
                "active recipe revision {} has no {path} on {missing}",
                recipe.revision
            ),
            fix: Some(format!(
                "restore {path} on hgl-ai or the owning repository's main"
            )),
            sources: checked,
        }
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
        checks.push(
            check_active_recipe(cfg, &recipe, files)
                .await
                .into_doctor_check(),
        );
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

    type Reply = Result<MainBlob, String>;
    type Replies = Box<dyn Fn(&str, &str) -> Reply + Send + Sync>;

    const HGL_AI_MAIN: &str = "1111111122222222333333334444444455555555";
    const ALPHA_MAIN: &str = "aaaaaaaabbbbbbbbccccccccddddddddeeeeeeee";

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

    fn head_for(repo: &str) -> &'static str {
        match repo {
            "alpha" => ALPHA_MAIN,
            _ => HGL_AI_MAIN,
        }
    }

    fn file(repo: &str, text: &str) -> Reply {
        Ok(MainBlob {
            head: head_for(repo).into(),
            content: Some(text.as_bytes().to_vec()),
            forge: None,
        })
    }

    fn missing(repo: &str) -> Reply {
        Ok(MainBlob {
            head: head_for(repo).into(),
            content: None,
            forge: None,
        })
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
        let files = Files::new(|repo, path| match path {
            "recipes/alpha.toml" => file(repo, "repo = 'alpha'\n"),
            "recipes/beta.toml" => file(repo, "new\n"),
            _ => missing(repo),
        });

        let checks = checks(&hub, &config(FLEET), &files).await;
        assert_eq!(checks.len(), 3);
        assert_eq!(checks[0].level, Level::Ok);
        assert!(
            checks[0]
                .detail
                .contains("revision 7 matches hgl-ai main (11111111)"),
            "{}",
            checks[0].detail
        );
        assert_eq!(checks[1].level, Level::Fail);
        assert!(
            checks[1].detail.contains(
                "recipe.beta revision 2 differs from recipes/beta.toml on hgl-ai main (11111111)"
            ),
            "{}",
            checks[1].detail
        );
        assert_eq!(checks[2].level, Level::Fail);
        assert!(
            checks[2]
                .detail
                .contains("has no recipes/gamma.toml on hgl-ai main (11111111)"),
            "{}",
            checks[2].detail
        );
        assert_eq!(
            files.seen()[0],
            ("hgl-ai".into(), "recipes/alpha.toml".into())
        );

        let beta_check =
            check_active_recipe(&config(FLEET), &active("beta", "old\n", 2), &files).await;
        assert_eq!(beta_check.status, RecipeStatus::Different);
        assert_eq!(beta_check.sources[0].head.as_deref(), Some(HGL_AI_MAIN));
    }

    #[tokio::test]
    async fn owning_repository_main_is_an_authoritative_recipe_source() {
        let hub = FakeHub {
            active_recipes: vec![active("alpha", "repo = 'alpha'\n", 7)],
            ..FakeHub::up()
        };
        let files = Files::new(|repo, _| match repo {
            "hgl-ai" => missing(repo),
            "alpha" => file(repo, "repo = 'alpha'\n"),
            other => panic!("unexpected repository {other}"),
        });

        let checks = checks(&hub, &config(FLEET), &files).await;
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].level, Level::Ok);
        assert!(
            checks[0].detail.contains("matches alpha main (aaaaaaaa)"),
            "{}",
            checks[0].detail
        );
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
        let files = Files::new(|repo, _| missing(repo));
        let actual = checks(&hub, &config(FLEET), &files).await;
        assert_eq!(actual[0].level, Level::Fail, "{}", actual[0].line());
        assert!(
            actual[0]
                .detail
                .contains("has no recipes/delta.toml on hgl-ai main (11111111)")
        );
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
        let files = Files::new(|repo, _| {
            Ok(MainBlob {
                head: head_for(repo).into(),
                content: Some(vec![b'x'; MAX_VALUE_BYTES + 1]),
                forge: None,
            })
        });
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
