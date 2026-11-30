//! Map a supervised turn's checkout and runtime login into the seat profile.
use std::io;
use std::path::{Path, PathBuf};

use hgl_ai_config::Config;
use hgl_ai_proto::Runtime;
use hgl_ai_seatbelt::{Launch, Mode, Network, Role, service_home};

pub(crate) fn seat(
    cfg: &Config,
    config_path: &Path,
    runtime: Runtime,
    work: &Path,
    clone: Option<&PathBuf>,
    screen: bool,
) -> io::Result<Launch> {
    let home = service_home()?;
    let (key, default) = match runtime {
        Runtime::Claude => ("CLAUDE_CONFIG_DIR", ".claude"),
        Runtime::Codex => ("CODEX_HOME", ".codex"),
        Runtime::Agy => ("", ".gemini"),
    };
    let state = (runtime != Runtime::Agy)
        .then(|| std::env::var_os(key))
        .flatten()
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(default));
    std::fs::create_dir_all(&state)?;
    let port = cfg
        .hub
        .url
        .parse::<async_nats::ServerAddr>()
        .map_err(|_| io::Error::other("invalid seat hub address"))?
        .port();
    let cache = home.join(".cache/hgl-ai/seatbelt-seat");
    std::fs::create_dir_all(&cache)?;
    let mut run = Launch::new(
        Role::Seat,
        Network::Seat(port),
        Mode::MultiUser,
        work,
        &cache,
        work,
        Some(&state),
    )?;
    if runtime == Runtime::Agy {
        run.link_home(".gemini", &state)?;
    } else {
        run.set_env(key, state.canonicalize()?);
    }
    run.toolchain(&home)?;
    run.set_env("CARGO_HOME", cache.join("cargo"));
    if screen {
        return Ok(run);
    }
    if let Some(path) = clone {
        run.grant(path, true)?;
    }
    let config = run.grant(config_path, false)?;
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
    // Resolve ~ paths in the installed fleet configuration from the temporary HOME.
    // The links confer no file access beyond the profile's explicit grants.
    let mut linked = std::collections::BTreeSet::new();
    for path in [cfg.work_root(), cfg.data_dir()].into_iter().flatten() {
        if let Ok(rel) = path.strip_prefix(&home)
            && let Some(first) = rel.components().next()
            && linked.insert(first.as_os_str().to_owned())
        {
            let first = Path::new(first.as_os_str());
            run.link_home(first, &home.join(first))?;
        }
    }
    Ok(run)
}
