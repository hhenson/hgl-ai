//! Login profiles (hgl-ai#2453): `[profile.NAME] runtime = R, config_dir = DIR` keeps one
//! account of runtime R in its own private directory, so one host user holds several
//! accounts of a runtime. The bridge runs the seat's CLI with R's directory variable set
//! to DIR, and usage reads DIR as its own account row.
use std::collections::BTreeSet;
use std::path::PathBuf;

use hgl_ai_proto::Runtime;

use crate::Config;

/// The runtimes whose CLI keeps its login in a directory one variable names.
pub const RUNTIMES: [Runtime; 2] = [Runtime::Claude, Runtime::Codex];

/// Whether `runtime` takes a `config_dir` login profile.
pub fn supported(runtime: Runtime) -> bool {
    RUNTIMES.contains(&runtime)
}

/// The variable naming the runtime's login directory: `CLAUDE_CONFIG_DIR`, `CODEX_HOME`.
pub fn variable(runtime: Runtime) -> Option<&'static str> {
    supported(runtime)
        .then(|| crate::account_paths::runtime(runtime).variable.as_deref())
        .flatten()
}

/// Inherited variables that would override a login directory of `runtime`: an
/// interactive launch unsets them, as the bridge's login turns drop them.
pub fn overriding_credentials(runtime: Runtime) -> &'static [&'static str] {
    match runtime {
        Runtime::Claude => &[
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
        ],
        Runtime::Codex => &["OPENAI_API_KEY", "CODEX_API_KEY"],
        Runtime::Agy | Runtime::Kimi => &[],
    }
}

/// The command that signs the directory in from a remote terminal, and the one that
/// shows the result; `DIR` is shell-quoted by the caller.
pub fn sign_in(runtime: Runtime, quoted_dir: &str) -> Option<(String, String)> {
    match runtime {
        Runtime::Claude => {
            let prefix = format!(
                "env -u CLAUDE_CODE_OAUTH_TOKEN -u ANTHROPIC_API_KEY -u ANTHROPIC_AUTH_TOKEN CLAUDE_CONFIG_DIR={quoted_dir} claude auth"
            );
            Some((format!("{prefix} login"), format!("{prefix} status")))
        }
        Runtime::Codex => {
            let prefix = format!(
                "env -u OPENAI_API_KEY -u CODEX_API_KEY CODEX_HOME={quoted_dir} codex login"
            );
            Some((
                format!("{prefix} --device-auth"),
                format!("{prefix} status"),
            ))
        }
        Runtime::Agy | Runtime::Kimi => None,
    }
}

/// Every profile's state directory as far as it can be told, keyed by profile name:
/// a login profile's `config_dir`, or the `CLAUDE_CONFIG_DIR` an env file names. An
/// unresolvable hint from an unrelated profile is left out and blocks no seat.
pub fn profile_dirs(cfg: &Config) -> Vec<(String, PathBuf)> {
    profile_dirs_with(cfg, &|p| crate::expand(p).ok())
}

fn profile_dirs_with(
    cfg: &Config,
    expand: &dyn Fn(&str) -> Option<PathBuf>,
) -> Vec<(String, PathBuf)> {
    cfg.profile
        .iter()
        .filter_map(|(name, profile)| {
            let path = if let Some(path) = &profile.config_dir {
                crate::provider::canonical_or_missing(&expand(path)?).ok()?
            } else {
                crate::provider::state_path_hint(&expand(profile.env_file.as_deref()?)?)?
            };
            Some((name.clone(), path))
        })
        .collect()
}

/// The checked directory of login profile `name`: private to the bridge user, apart from
/// the runtime's native directory and from every other profile's.
pub fn checked_dir(cfg: &Config, name: &str) -> Result<(Runtime, PathBuf), &'static str> {
    checked_dir_with(cfg, name, &|p| crate::expand(p).ok())
}

/// [`checked_dir`] with the caller's `~` expansion: the installer expands against
/// its own environment, the same home in service.
pub fn checked_dir_with(
    cfg: &Config,
    name: &str,
    expand: &dyn Fn(&str) -> Option<PathBuf>,
) -> Result<(Runtime, PathBuf), &'static str> {
    if !cfg!(target_os = "linux") {
        return Err("login profiles require Linux");
    }
    let profile = cfg.profile.get(name).ok_or("unknown login profile")?;
    let path = profile.config_dir.as_deref().ok_or("not a login profile")?;
    if !supported(profile.runtime) {
        return Err("the profile's runtime takes no login directory");
    }
    let path = expand(path).ok_or("invalid login directory")?;
    let others = profile_dirs_with(cfg, expand)
        .into_iter()
        .filter_map(|(n, p)| (n != name).then_some(p))
        .collect::<Vec<_>>();
    crate::provider::login_dir(profile.runtime, &path, &others).map(|dir| (profile.runtime, dir))
}

/// The login profiles a seat of this host names, as its binding or a fallback.
pub fn used(cfg: &Config) -> BTreeSet<&str> {
    cfg.seats
        .iter()
        .flat_map(|s| std::iter::once(&s.binding).chain(&s.fallback))
        .filter_map(|b| b.profile.as_deref())
        .filter(|name| {
            cfg.profile
                .get(*name)
                .is_some_and(|p| p.config_dir.is_some())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_and_codex_name_their_login_variable_and_sign_in() {
        assert_eq!(variable(Runtime::Claude), Some("CLAUDE_CONFIG_DIR"));
        assert_eq!(variable(Runtime::Codex), Some("CODEX_HOME"));
        assert_eq!(variable(Runtime::Agy), None);
        assert_eq!(variable(Runtime::Kimi), None);
        let (login, status) = sign_in(Runtime::Codex, "'/state/codex-b'").unwrap();
        assert_eq!(
            login,
            "env -u OPENAI_API_KEY -u CODEX_API_KEY CODEX_HOME='/state/codex-b' codex login --device-auth"
        );
        assert_eq!(
            status,
            "env -u OPENAI_API_KEY -u CODEX_API_KEY CODEX_HOME='/state/codex-b' codex login status"
        );
        assert!(sign_in(Runtime::Agy, "'/state'").is_none());
    }

    /// Two profiles naming one directory, relative or absolute, are both refused.
    #[cfg(target_os = "linux")]
    #[test]
    fn profiles_sharing_a_directory_are_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("codex-b");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = |a: &str, b: &str| -> Config {
            toml::from_str(&format!(
                "host = \"test\"\n[profile.a]\nruntime = \"codex\"\nconfig_dir = \"{a}\"\n[profile.b]\nruntime = \"codex\"\nconfig_dir = \"{b}\"\n"
            ))
            .unwrap()
        };
        let shown = dir.display().to_string();
        let alone = config(&shown, &d.path().join("other").display().to_string());
        assert_eq!(checked_dir(&alone, "a"), Ok((Runtime::Codex, dir.clone())));
        let same = config(&shown, &shown);
        for name in ["a", "b"] {
            assert_eq!(
                checked_dir(&same, name),
                Err("login directories must be separate")
            );
        }
        let relative = config("logins/codex-b", "logins/codex-b");
        for name in ["a", "b"] {
            assert_eq!(
                checked_dir(&relative, name),
                Err("login directory must be an absolute path without `..`")
            );
        }
        let dotted = format!("{}/../codex-b", dir.display());
        assert!(checked_dir(&config(&dotted, &shown), "a").is_err());
    }

    #[test]
    fn used_names_only_login_profiles_a_seat_binds() {
        let cfg: Config = toml::from_str(
            r#"
host = "test"
[profile.codex-b]
runtime = "codex"
config_dir = "/state/codex-b"
[profile.codex-c]
runtime = "codex"
config_dir = "/state/codex-c"
[profile.deepseek]
runtime = "claude"
family = "deepseek"
env_file = "/state/deepseek.env"
[[seat]]
name = "w1"
role = "implementor"
runtime = "codex"
profile = "codex-b"
model = "gpt-test"
[[seat.fallback]]
runtime = "claude"
profile = "deepseek"
model = "deepseek-test"
"#,
        )
        .unwrap();
        assert_eq!(used(&cfg).into_iter().collect::<Vec<_>>(), ["codex-b"]);
    }
}
