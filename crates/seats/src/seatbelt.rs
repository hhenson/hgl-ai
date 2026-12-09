//! Map a supervised turn's checkout and runtime login into the seat profile.
use std::io;
use std::path::{Path, PathBuf};

use hgl_ai_config::Config;
use hgl_ai_proto::Runtime;
use hgl_ai_seatbelt::{Launch, Mode, Network, Role, service_home};

#[cfg(feature = "test-util")]
type ProfileFactory = fn(&Path, &Path, &[PathBuf]) -> io::Result<Launch>;

pub struct LaunchOptions<'a> {
    required: bool,
    program: &'a Path,
    config_path: Option<&'a Path>,
    #[cfg(feature = "test-util")]
    test_profile: Option<(&'a Path, ProfileFactory)>,
}

impl<'a> LaunchOptions<'a> {
    pub fn new(required: bool, program: &'a Path, config_path: Option<&'a Path>) -> Self {
        Self {
            required,
            program,
            config_path,
            #[cfg(feature = "test-util")]
            test_profile: None,
        }
    }

    #[cfg(feature = "test-util")]
    #[doc(hidden)]
    pub fn with_test_profile(mut self, root: Option<&'a Path>, factory: ProfileFactory) -> Self {
        self.test_profile = root.map(|root| (root, factory));
        self
    }
}

pub(crate) fn profile_dirs(cfg: &Config) -> Vec<(String, PathBuf)> {
    cfg.profile
        .iter()
        .filter_map(|(name, profile)| {
            let path = if let Some(path) = &profile.config_dir {
                let path = hgl_ai_config::expand(path).ok()?;
                hgl_ai_config::provider::canonical_or_missing(&path).ok()?
            } else {
                let file = hgl_ai_config::expand(profile.env_file.as_deref()?).ok()?;
                hgl_ai_config::provider::state_path_hint(&file)?
            };
            Some((name.clone(), path))
        })
        .collect()
}

pub fn checked_login_dir(cfg: &Config, name: &str) -> Result<PathBuf, &'static str> {
    if !cfg!(target_os = "linux") {
        return Err("Claude login profiles require Linux");
    }
    let profile = cfg.profile.get(name).ok_or("unknown login profile")?;
    let path = profile.config_dir.as_deref().ok_or("not a login profile")?;
    let path = hgl_ai_config::expand(path).map_err(|_| "invalid login directory")?;
    let others = profile_dirs(cfg)
        .into_iter()
        .filter_map(|(n, p)| (n != name).then_some(p))
        .collect::<Vec<_>>();
    hgl_ai_config::provider::login_dir(&path, &others)
}

#[allow(clippy::too_many_arguments)]
pub fn seat(
    cfg: &Config,
    opts: &LaunchOptions<'_>,
    runtime: Runtime,
    work: &Path,
    writable: &[PathBuf],
    screen: bool,
    provider_state: Option<&Path>,
) -> io::Result<Option<Launch>> {
    if !hgl_ai_seatbelt::needs_profile(opts.required)? {
        return Ok(None);
    }
    let mut run = profile(cfg, opts, runtime, work, writable, screen, provider_state)?;
    run.grant_program(opts.program)?;
    if let Some(path) = &cfg.bridge.review_recipe_credential {
        let path = hgl_ai_config::expand(path).map_err(io::Error::other)?;
        run.deny_file(&path)?;
        let task = work.join("task.json");
        if task.is_file() {
            run.deny_file_write(&task)?;
        }
    }
    if runtime == Runtime::Claude {
        let selected = provider_state.map(Path::canonicalize).transpose()?;
        if selected.is_some() {
            let home = service_home()?;
            let native = std::env::var_os("CLAUDE_CONFIG_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".claude"));
            if native.exists() {
                run.deny_tree(&native)?;
            }
        }
        for (_, path) in profile_dirs(cfg) {
            if selected.as_ref() != Some(&path) && path.exists() {
                run.deny_tree(&path)?;
            }
        }
        for profile in cfg.profile.values() {
            for path in profile.env_file.iter().chain(&profile.oauth_token_file) {
                let path = hgl_ai_config::expand(path).map_err(io::Error::other)?;
                if path.exists() {
                    run.deny_file(&path)?;
                }
            }
        }
    }
    Ok(Some(run))
}

fn profile(
    cfg: &Config,
    opts: &LaunchOptions<'_>,
    runtime: Runtime,
    work: &Path,
    writable: &[PathBuf],
    screen: bool,
    provider_state: Option<&Path>,
) -> io::Result<Launch> {
    #[cfg(feature = "test-util")]
    if let Some((root, factory)) = opts.test_profile {
        return factory(work, root, writable);
    }
    let home = service_home()?;
    let (key, default) = match runtime {
        Runtime::Claude => ("CLAUDE_CONFIG_DIR", ".claude"),
        Runtime::Codex => ("CODEX_HOME", ".codex"),
        Runtime::Agy => ("", ".gemini"),
        Runtime::Kimi => ("KIMI_CODE_HOME", hgl_ai_config::KIMI_HOME),
    };
    let state = provider_state.map(Path::to_path_buf).unwrap_or_else(|| {
        (runtime != Runtime::Agy)
            .then(|| std::env::var_os(key))
            .flatten()
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(default))
    });
    std::fs::create_dir_all(&state)?;
    let cache = home.join(".cache/hgl-ai/seatbelt-seat");
    std::fs::create_dir_all(&cache)?;
    let mut run = Launch::new(
        Role::Seat,
        Network::seat(&cfg.hub)?,
        Mode::MultiUser,
        work,
        &cache,
        work,
        Some(&state),
    )?;
    if runtime == Runtime::Agy {
        run.set_env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1");
    } else {
        run.set_env(key, state.canonicalize()?);
    }
    run.toolchain(&home)?;
    run.set_env("CARGO_HOME", cache.join("cargo"));
    if screen {
        return Ok(run);
    }
    for path in writable.iter().skip(1) {
        run.grant(path, true)?;
    }
    let config = run.grant(
        opts.config_path
            .ok_or_else(|| io::Error::other("missing seat configuration path"))?,
        false,
    )?;
    // hgl-ai#843: `hgl-ai build` opens the configuration's directory for the shared
    // client-relabel lock and stats the journal beside the file. Grant the directory
    // handle and the entries' metadata; every file's data keeps its own grant.
    let config_dir = config
        .parent()
        .ok_or_else(|| io::Error::other("seat configuration has no parent directory"))?;
    run.grant_dir_open(config_dir)?;
    run.set_env("HGL_AI_CONFIG", config);
    let token = cfg.token_file().map_err(io::Error::other)?;
    let token = run.grant(&token, false)?;
    run.set_env("HGL_AI_HUB_CREDENTIAL", token);
    let gh = std::env::var_os("GH_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config/gh"));
    if gh.is_dir() {
        let gh = run.grant(&gh, false)?;
        run.set_env("GH_CONFIG_DIR", gh);
    }
    let git = home.join(".gitconfig");
    if git.is_file() {
        let git = run.grant(&git, false)?;
        run.set_env("GIT_CONFIG_GLOBAL", git);
    }
    let github_token = cfg
        .github
        .token_file
        .as_deref()
        .map(hgl_ai_config::expand)
        .transpose()
        .map_err(io::Error::other)?;
    let home_paths = std::iter::once(cfg.work_root().map_err(io::Error::other)?)
        .chain((runtime == Runtime::Agy).then_some(state));
    run.map_seat_home(&home, home_paths, github_token.as_deref())?;
    Ok(run)
}
