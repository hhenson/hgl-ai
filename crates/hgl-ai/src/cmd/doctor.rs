//! `hgl-ai doctor`: check configuration, hub, agent CLIs, skills, services and disk.

use hgl_ai_config::Config;
use hgl_ai_gh::exec::{Gh as _, GhLaunch};
use hgl_ai_gh::forge::{self, Forge};
use hgl_ai_install::{BusHub, System, doctor};

use super::server::real_system;
use super::{Ctx, EXIT_FAIL, EXIT_OK};

pub async fn run(
    ctx: &Ctx,
    podman: bool,
    fix: bool,
    watch: bool,
    local: bool,
    // `--landing MODE`, with `--landing-candidate REPO` for a preflight before the switch.
    landing: Option<(String, Option<String>)>,
    released: Option<String>,
) -> anyhow::Result<i32> {
    let sys = real_system(ctx)?;
    if watch {
        let cfg = ctx.load_config()?;
        let bus = hgl_ai_bus::Bus::connect(&cfg).await?;
        #[cfg(unix)]
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let shutdown = async move {
            let sigterm = async {
                #[cfg(unix)]
                {
                    term.recv().await;
                }
                #[cfg(not(unix))]
                std::future::pending::<()>().await;
            };
            tokio::select! {
                _ = sigterm => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        };
        doctor::watch_forge_fixes(&bus, sys.env().clone(), shutdown)
            .await
            .map_err(super::server::lift)?;
        return Ok(EXIT_OK);
    }
    let mut checks = if let Some(repo) = released.as_deref() {
        Box::pin(landing_handoff(&sys, &ctx.load_config()?, repo)).await
    } else if let Some((mode, candidate)) = &landing {
        Box::pin(doctor::lander::checks(
            &sys,
            &ctx.load_config()?,
            mode,
            candidate.as_deref(),
        ))
        .await
    } else if podman {
        doctor::podman_checks(&sys)
    } else if local {
        Box::pin(doctor::run_local(&sys, &BusHub)).await
    } else if fix {
        Box::pin(doctor::run_fix_with(&sys, &BusHub, Some(&PortFiles::new()))).await
    } else {
        Box::pin(doctor::run_with(&sys, &BusHub, Some(&PortFiles::new()))).await
    };
    if !podman && landing.is_none() && released.is_none() {
        checks.extend(builder_tool_preflight(ctx, local).await);
        if !local {
            checks.extend(release_preflight(ctx).await);
            checks.extend(Box::pin(fetch_preflight(ctx)).await);
        }
    }
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&checks)?);
    } else {
        for c in &checks {
            println!("{}", c.line());
        }
    }
    Ok(exit_code(&checks))
}

async fn landing_handoff(sys: &dyn System, cfg: &Config, repo: &str) -> Vec<doctor::Check> {
    use hgl_ai_gh::land::service;
    let name = "lander recovery";
    let fix = "keep all runners stopped and check the handover in docs/install-profiles.md#lander-service";
    let hub = match doctor::lander::LandingHub::open(sys, cfg, hgl_ai_install::users::Role::Lander)
        .await
    {
        Ok(hub) => hub,
        Err(c) => return vec![c],
    };
    let Ok(settings) = hgl_ai_gh::Settings::from_config(cfg) else {
        return vec![doctor::Check::fail(
            name,
            "cannot resolve landing settings",
            fix,
        )];
    };
    let mut checks = vec![doctor::lander::released(&settings, repo, &hub.bus).await];
    if !doctor::any_fail(&checks) {
        checks.push(
            match service::recovery_pending(&hub.bus, &settings, repo).await {
                Ok(false) => doctor::Check::ok(
                    name,
                    "no retained ask, landing journal or outstanding service work",
                ),
                Ok(true) => doctor::Check::fail(
                    name,
                    "open ask, unfinished work or retained landing journal",
                    fix,
                ),
                Err(_) => doctor::Check::fail(name, "cannot verify recovery state", fix),
            },
        );
    }
    checks.push(hub.confirm().await);
    checks
}

fn exit_code(checks: &[doctor::Check]) -> i32 {
    if doctor::any_fail(checks) {
        EXIT_FAIL
    } else {
        EXIT_OK
    }
}

/// Every live builder's reported tools against every step of every active recipe.
async fn builder_tool_preflight(ctx: &Ctx, local: bool) -> Vec<doctor::Check> {
    let Ok(cfg) = ctx.load_config() else {
        return Vec::new();
    };
    let path = if local && hgl_ai_config::credential_override().is_some() {
        cfg.token_file()
    } else if cfg.seats.is_empty()
        && cfg.server.is_none()
        && let Some(path) = cfg.builder.credential.as_deref()
    {
        hgl_ai_config::expand(path)
    } else {
        cfg.token_file()
    };
    let Ok(path) = path else {
        return Vec::new();
    };
    let Ok(credential) = hgl_ai_bus::read_credential(&path) else {
        return Vec::new();
    };
    if credential
        .as_ref()
        .is_some_and(hgl_ai_bus::Credential::is_host_management)
    {
        return Vec::new();
    }
    let Ok(bus) = hgl_ai_bus::Bus::connect_configured(&cfg, credential).await else {
        return Vec::new();
    };
    let mut checks: Vec<_> = match hgl_ai_build::preflight::active_tool_gaps(&bus).await {
        Ok(gaps) => gaps
            .into_iter()
            .filter(|gap| !local || gap.builder == cfg.host)
            .map(|gap| {
                let fix = gap
                    .missing
                    .iter()
                    .map(|tool| tool.install.clone())
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join("; ");
                doctor::Check::fail(
                    format!("builder {} recipe {} tools", gap.builder, gap.repo),
                    format!(
                        "missing tools for active recipe {}",
                        hgl_ai_build::preflight::detail(&gap)
                    ),
                    fix,
                )
            })
            .collect(),
        Err(_) => vec![doctor::Check::warn(
            "builder recipe tools",
            "cannot compare active recipes with live builder tools",
            "check hub access and the active recipes, then rerun doctor",
        )],
    };
    let since = chrono::Utc::now() - chrono::Duration::days(1);
    match hgl_ai_build::store::admission_stats(&bus, |ended| ended >= since).await {
        Ok(stats) => checks.extend(host_memory_warning(stats.host_oom)),
        Err(_) => checks.push(doctor::Check::warn(
            "builder memory",
            "cannot read retained builder runs",
            "check hub access and rerun doctor",
        )),
    }
    checks
}

fn host_memory_warning(count: usize) -> Option<doctor::Check> {
    (count > 0).then(|| {
        doctor::Check::warn(
            "builder memory",
            format!("{count} retained builds stopped with host out of memory in the last 24 hours"),
            "inspect affected build summaries and adjust the builder reserve or job estimates",
        )
    })
}

/// Whether this account can fetch each repository it holds a read token for, asked as
/// the coordinator's pre-check asks (hgl-ai#3233). A seat holds no forge token.
async fn fetch_preflight(ctx: &Ctx) -> Vec<doctor::Check> {
    use hgl_ai_gh::Settings;

    let mut checks = Vec::new();
    let Ok(cfg) = ctx.load_config() else {
        return checks;
    };
    let Ok(settings) = Settings::from_config(&cfg) else {
        return checks;
    };
    for repo in &cfg.github.repos {
        let github = settings.github_serves(repo);
        let file = settings.role_credential_for(repo).token_file.or_else(|| {
            let fleet = cfg.github.token_file.as_ref().filter(|_| github)?;
            hgl_ai_config::expand(fleet).ok()
        });
        if !file.is_some_and(|file| file.exists()) {
            continue;
        }
        let gh = match github {
            true => super::gh::repo_gh(&cfg, &settings, repo, GhLaunch::Unattended).map(Some),
            false => Ok(None),
        };
        let fetched = match &gh {
            Ok(gh) => {
                let token = gh.as_ref().and_then(|gh| gh.git_read_token());
                hgl_ai_gh::precheck::check_fetch(&settings, repo, token)
                    .await
                    .map_err(|e| e.to_string())
            }
            Err(e) => Err(e.to_string()),
        };
        checks.push(fetch_check(repo, fetched));
    }
    checks
}

fn fetch_check(repo: &str, fetched: Result<(), String>) -> doctor::Check {
    let name = format!("git fetch {repo}");
    match fetched {
        Ok(()) => doctor::Check::ok(name, "the configured forge token can fetch"),
        Err(why) => doctor::Check::fail(
            name,
            format!(
                "this account cannot fetch: {}",
                hgl_ai_gh::precheck::redact(&why)
            ),
            "give the repository's token file a token with read access (docs/install.md#credentials)",
        ),
    }
}

/// Release preflight (hgl-ai#1198): for every configured GitHub repository whose
/// release configuration is on the hub, every variable and secret the tag
/// workflows read at main, naming each missing one and its owner step. Runs
/// wherever doctor does; the release host sees it with the release configuration.
async fn release_preflight(ctx: &Ctx) -> Vec<doctor::Check> {
    use hgl_ai_bus::Bus;
    use hgl_ai_gh::{Error, Settings, bump, release};

    let mut checks = Vec::new();
    let Ok(cfg) = ctx.load_config() else {
        return checks;
    };
    let Ok(settings) = Settings::from_config(&cfg) else {
        return checks;
    };
    let Ok(bus) = Bus::connect(&cfg).await else {
        return checks;
    };
    let Ok(gh) = super::gh::configured_gh(&cfg, GhLaunch::Unattended) else {
        return checks;
    };
    for repo in &cfg.github.repos {
        let Some(entry) = bus
            .build_get(&release::config_key(repo))
            .await
            .ok()
            .flatten()
        else {
            continue;
        };
        let text = String::from_utf8_lossy(&entry.value);
        let config = match release::Config::parse(repo, &text) {
            Ok(config) => config,
            Err(_) => {
                checks.push(doctor::Check::fail(
                    format!("release preflight {repo}"),
                    "the release.toml on the hub does not parse",
                    "re-import a valid release.toml",
                ));
                continue;
            }
        };
        for entry in config.entries() {
            let release::Entry::Sources(release) = entry else {
                continue;
            };
            if !matches!(release.trigger.kind, bump::TriggerKind::Tag) {
                continue;
            }
            let name = format!("release preflight {repo}");
            match bump::release_variables_at_main(&gh, &settings, repo, release).await {
                Ok(()) => checks.push(doctor::Check::ok(
                    name,
                    "the tag workflows' variables and secrets are set",
                )),
                // A repository another forge profile resolves has no GitHub tag workflows.
                Err(Error::Unsupported(_)) => {}
                Err(e) => checks.push(doctor::Check::fail(
                    name,
                    e.to_string(),
                    "follow the owner checklist in docs/install.md#tap-app-checklist",
                )),
            }
        }
    }
    checks
}

/// The tick, builds and the post-land hook can share working Forge profiles before
/// their main configuration is switched over (#1406).
pub(super) fn recipe_source_config() -> anyhow::Result<Option<Config>> {
    let Some(path) = std::env::var_os("HGL_AI_RECIPE_SOURCE_CONFIG") else {
        return Ok(None);
    };
    load_recipe_source(std::path::Path::new(&path))
}

/// The host's forge recipe source, read by `build recipe check` when
/// `HGL_AI_RECIPE_SOURCE_CONFIG` is unset (#1802).
const DEFAULT_RECIPE_SOURCE: &str = "/etc/hgl-ai/recipe-source.toml";

/// `HGL_AI_RECIPE_SOURCE_CONFIG` wins; unset, a readable `default` is the source; with
/// neither the check reads through the command's own configuration.
fn recipe_source_config_or_default(
    env: Option<std::ffi::OsString>,
    default: &std::path::Path,
) -> anyhow::Result<Option<Config>> {
    match env {
        Some(path) => load_recipe_source(std::path::Path::new(&path)),
        None if std::fs::read(default).is_ok() => load_recipe_source(default),
        None => Ok(None),
    }
}

fn load_recipe_source(path: &std::path::Path) -> anyhow::Result<Option<Config>> {
    let cfg = Config::load(path)?;
    anyhow::ensure!(
        cfg.forge.is_some(),
        "the recipe source configuration (HGL_AI_RECIPE_SOURCE_CONFIG) must name \
         [forge] profiles"
    );
    Ok(Some(cfg))
}

pub(super) fn recipe_source_client(
    cfg: &Config,
    repo: &str,
) -> anyhow::Result<(hgl_ai_gh::Settings, hgl_ai_gh::exec::GhCli)> {
    cfg.resolve_forge_repo(repo)?;
    let settings = hgl_ai_gh::Settings::from_config(cfg)?;
    let gh = super::gh::repo_gh(cfg, &settings, repo, GhLaunch::Unattended)?;
    Ok((settings, gh))
}

/// Recipes read through the forge port using the working repository's profile and token.
pub(crate) struct PortFiles(anyhow::Result<Option<Config>>);

impl PortFiles {
    pub(crate) fn new() -> Self {
        Self(recipe_source_config())
    }

    /// `build recipe check`: the host's recipe source is the default (#1802).
    pub(crate) fn for_recipe_check() -> Self {
        Self(recipe_source_config_or_default(
            std::env::var_os("HGL_AI_RECIPE_SOURCE_CONFIG"),
            std::path::Path::new(DEFAULT_RECIPE_SOURCE),
        ))
    }
}

impl doctor::ForgeFiles for PortFiles {
    fn main_file<'a>(
        &'a self,
        cfg: &'a Config,
        repo: &'a str,
        path: &'a str,
    ) -> doctor::MainFile<'a> {
        Box::pin(async move {
            let cfg = self
                .0
                .as_ref()
                .map_err(|_| "invalid recipe source configuration".to_string())?
                .as_ref()
                .unwrap_or(cfg);
            let (settings, gh) =
                recipe_source_client(cfg, repo).map_err(|_| "no forge client".to_string())?;
            let forge = forge::for_repo(&gh, &settings, repo)
                .map_err(|_| "no forge for the repository".to_string())?;
            let mut blob = main_file(&forge, repo, path).await?;
            let resolved = settings.resolved_repo(repo);
            let profile = hgl_ai_proto::redact::single_line(&resolved.profile_id, 80);
            blob.forge = Some(format!(
                "{} profile {profile:?}",
                resolved.provider.display_name()
            ));
            Ok(blob)
        })
    }
}

/// `path` on `main` of `repo`, pinned at its resolved `main` commit head.
/// The provider's error text stays out of doctor's and `build recipe check`'s output.
async fn main_file(forge: &impl Forge, repo: &str, path: &str) -> Result<doctor::MainBlob, String> {
    let head = forge
        .config_main_head(repo)
        .await
        .map_err(|_| "cannot read main head".to_string())?;
    let content = forge
        .file_at(repo, path, &head)
        .await
        .map(|file| file.map(|f| f.content))
        .map_err(|_| "cannot read the file".to_string())?;
    Ok(doctor::MainBlob {
        head,
        content,
        forge: None,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use hgl_ai_gh::forge::forgejo::ForgejoForge;
    use hgl_ai_gh::forge::http::{Boxed, Reply, Request, Transport};
    use hgl_ai_gh::forge::{Adapter, RoleCredential};

    use super::*;

    #[test]
    fn doctor_warns_only_when_a_host_oom_was_seen() {
        assert!(host_memory_warning(0).is_none());
        assert!(
            host_memory_warning(2)
                .unwrap()
                .detail
                .contains("2 retained builds stopped with host out of memory")
        );
    }

    /// Replies from a function; records each URL.
    struct Scripted {
        seen: Mutex<Vec<String>>,
        reply: fn(&str) -> Reply,
    }

    impl Transport for Scripted {
        fn send<'a>(&'a self, request: Request<'a>) -> Boxed<'a, hgl_ai_gh::Result<Reply>> {
            self.seen.lock().unwrap().push(request.url.to_string());
            let reply = (self.reply)(request.url);
            Box::pin(async move { Ok(reply) })
        }
    }

    const CONFIG: &str = r#"
host = "test"
[github]
repos = ["alpha"]
branch_prefix = ""
wrapper = "w"
[forge]
default_profile = "mirror"
[forge.profiles.mirror]
provider = "forgejo"
owner = "mirror-owner"
web_base = "https://forge.example.test/forge"
api_base = "https://forge.example.test/forge/api/v1"
clone_url = "https://forge.example.test/forge/{owner}/{repo}.git"
"#;

    /// The Forgejo provider for `alpha` over `reply`, with a read token in `dir`.
    fn forge_of(
        dir: &std::path::Path,
        reply: fn(&str) -> Reply,
    ) -> (Arc<Scripted>, Adapter<'static>) {
        use std::os::unix::fs::PermissionsExt as _;
        let token = dir.join("forge.token");
        std::fs::write(&token, "fixturetoken\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let cfg: Config = toml::from_str(CONFIG).unwrap();
        cfg.validate().unwrap();
        let transport = Arc::new(Scripted {
            seen: Mutex::new(Vec::new()),
            reply,
        });
        let forge = ForgejoForge::with_transport(
            transport.clone(),
            forge::ResolvedRepo::from_config(cfg.resolve_forge_repo("alpha").unwrap()),
            RoleCredential {
                token_file: Some(token),
                ..RoleCredential::default()
            },
        )
        .unwrap();
        (transport, Adapter::Forgejo(forge))
    }

    const MAIN_SHA: &str = "abcdef0123456789abcdef0123456789abcdef01";

    /// #1802: `build recipe check` reads the recipe source `HGL_AI_RECIPE_SOURCE_CONFIG`
    /// names, else the host's default file, else the command's own configuration.
    fn recipe_source_owner(
        env: Option<&str>,
        default: &str,
        dir: &std::path::Path,
    ) -> Option<String> {
        for (name, owner) in [
            ("default.toml", "default-owner"),
            ("explicit.toml", "explicit-owner"),
        ] {
            std::fs::write(dir.join(name), CONFIG.replace("mirror-owner", owner)).unwrap();
        }
        recipe_source_config_or_default(env.map(|n| dir.join(n).into()), &dir.join(default))
            .unwrap()
            .map(|c| c.forge.unwrap().profiles["mirror"].owner.clone())
    }

    #[test]
    fn recipe_check_env_set_wins_over_the_default_file() {
        let dir = tempfile::tempdir().unwrap();
        let got = recipe_source_owner(Some("explicit.toml"), "default.toml", dir.path());
        assert_eq!(got.as_deref(), Some("explicit-owner"));
    }

    #[test]
    fn recipe_check_env_unset_reads_the_default_file() {
        let dir = tempfile::tempdir().unwrap();
        let got = recipe_source_owner(None, "default.toml", dir.path());
        assert_eq!(got.as_deref(), Some("default-owner"));
    }

    #[test]
    fn recipe_check_env_unset_and_default_absent_has_no_source() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(recipe_source_owner(None, "absent.toml", dir.path()), None);
    }

    /// The owner's report on #839: doctor compared a recipe imported to the forge with
    /// GitHub's frozen main. A repository on a Forgejo profile is read from that forge's
    /// API, under its path prefix, as its configured owner, pinned at `main`'s commit head.
    #[tokio::test]
    async fn a_recipe_source_is_read_from_the_forge_its_profile_names() {
        let dir = tempfile::tempdir().unwrap();
        let (transport, forge) = forge_of(dir.path(), |url| {
            if url.ends_with("/branches/main") {
                Reply::new(
                    200,
                    r#"{"name":"main","commit":{"id":"abcdef0123456789abcdef0123456789abcdef01"}}"#,
                )
            } else {
                Reply::new(
                    200,
                    r#"{"type":"file","encoding":"base64","sha":"0123456789abcdef0123456789abcdef01234567","content":"cmVwbyA9ICdhbHBoYScK"}"#,
                )
            }
        });
        let file = main_file(&forge, "alpha", "recipes/alpha.toml").await;
        assert_eq!(
            file,
            Ok(doctor::MainBlob {
                head: MAIN_SHA.into(),
                content: Some(b"repo = 'alpha'\n".to_vec()),
                forge: None,
            })
        );
        assert_eq!(
            *transport.seen.lock().unwrap(),
            [
                "https://forge.example.test/forge/api/v1/repos/mirror-owner/alpha/branches/main",
                "https://forge.example.test/forge/api/v1/repos/mirror-owner/alpha/contents/recipes/alpha.toml?ref=abcdef0123456789abcdef0123456789abcdef01"
            ]
        );
    }

    #[tokio::test]
    async fn a_missing_file_is_none_and_a_failure_shows_no_reply() {
        let dir = tempfile::tempdir().unwrap();
        let (_, forge) = forge_of(dir.path(), |url| {
            if url.ends_with("/branches/main") {
                Reply::new(
                    200,
                    r#"{"name":"main","commit":{"id":"abcdef0123456789abcdef0123456789abcdef01"}}"#,
                )
            } else {
                Reply::new(404, "{}")
            }
        });
        assert_eq!(
            main_file(&forge, "alpha", "recipes/alpha.toml").await,
            Ok(doctor::MainBlob {
                head: MAIN_SHA.into(),
                content: None,
                forge: None,
            })
        );
        let (_, forge) = forge_of(dir.path(), |_| Reply::new(500, "secret-in-reply"));
        let err = main_file(&forge, "alpha", "recipes/alpha.toml")
            .await
            .unwrap_err();
        assert!(!err.contains("secret-in-reply"), "{err}");
    }

    #[test]
    fn a_successful_manual_repair_exits_successfully() {
        let checks = vec![
            doctor::Check {
                name: "forge protection one".into(),
                level: doctor::Level::Warn,
                detail: "before repair: merge access differs".into(),
                fix: None,
                identity: None,
            },
            doctor::Check::ok("forge fix", "put back: protection updated; recorded"),
            doctor::Check::ok("forge protection one", "protection matches [forge]"),
        ];
        assert_eq!(exit_code(&checks), EXIT_OK);
    }
}
