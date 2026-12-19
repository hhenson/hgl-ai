//! The agent skill (docs/design.md §7): one `SKILL.md`, embedded in the binary,
//! copied into each installed agent CLI.

use std::path::PathBuf;

use hgl_ai_proto::Runtime;

use crate::env::Env;
use crate::service::{self, Service};
use crate::sys::System;
use crate::{Result, io_at};

/// `skill/SKILL.md` at build time.
pub const SKILL: &str = include_str!("../../../skill/SKILL.md");

/// The skill's directory for one CLI.
pub fn skill_dir(env: &Env, rt: Runtime) -> PathBuf {
    env.account_paths
        .runtime_home(&env.home, rt)
        .join(&hgl_ai_config::account_paths::runtime(rt).skills)
        .join("hgl-ai")
}

pub fn skill_path(env: &Env, rt: Runtime) -> PathBuf {
    skill_dir(env, rt).join("SKILL.md")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Missing,
    Current,
    Stale,
}

pub fn status(sys: &dyn System, rt: Runtime) -> Status {
    status_at(sys, &skill_path(sys.env(), rt))
}

/// Write the embedded skill for `rt`; returns its status before the write.
pub fn install(sys: &dyn System, rt: Runtime) -> Result<Status> {
    let before = status(sys, rt);
    if before != Status::Current {
        let p = skill_path(sys.env(), rt);
        sys.write(&p, SKILL.as_bytes(), 0o644).map_err(io_at(&p))?;
    }
    Ok(before)
}

/// Why a login profile gets no skill file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skipped {
    /// The login directory is not created yet: its sign-in comes first.
    NoDir,
    /// The directory fails the bridge's check: nothing is read or written there.
    Refused(&'static str),
}

/// A login profile's skill file and its status before the write, or why it has none.
pub type ProfileInstall = std::result::Result<(PathBuf, Status), Skipped>;

/// The skill file of login profile `name` (hgl-ai#2453): with `CODEX_HOME` or
/// `CLAUDE_CONFIG_DIR` set to the profile, the CLI reads its skills there, not from
/// the native directory. Under the directory the bridge's check accepts, so a
/// relative path never resolves under the installer's working directory.
fn profile_skill(
    env: &Env,
    cfg: &hgl_ai_config::Config,
    name: &str,
) -> std::result::Result<PathBuf, Skipped> {
    let profile = &cfg.profile[name];
    match hgl_ai_config::login::checked_dir_with(cfg, name, &|p| Some(env.expand(p))) {
        Ok((rt, dir)) => Ok(dir
            .join(&hgl_ai_config::account_paths::runtime(rt).skills)
            .join("hgl-ai")
            .join("SKILL.md")),
        Err(why) => {
            let raw = env.expand(profile.config_dir.as_deref().unwrap_or_default());
            let missing = hgl_ai_config::provider::plain_absolute(&raw)
                && std::fs::symlink_metadata(&raw)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            Err(if missing {
                Skipped::NoDir
            } else {
                Skipped::Refused(why)
            })
        }
    }
}

/// The skill file of each login profile a seat names: `(profile, runtime, file)`.
pub fn profile_skill_paths(
    env: &Env,
    cfg: &hgl_ai_config::Config,
) -> Vec<(String, Runtime, std::result::Result<PathBuf, Skipped>)> {
    hgl_ai_config::login::used(cfg)
        .into_iter()
        .map(|name| {
            (
                name.to_string(),
                cfg.profile[name].runtime,
                profile_skill(env, cfg, name),
            )
        })
        .collect()
}

/// The skill file's status at `path`.
pub fn status_at(sys: &dyn System, path: &std::path::Path) -> Status {
    match sys.read(path) {
        Ok(b) if b == SKILL.as_bytes() => Status::Current,
        Ok(_) => Status::Stale,
        Err(_) => Status::Missing,
    }
}

/// Write the skill into each login profile directory a seat names; a directory not
/// created yet or refused is skipped. Returns each profile's file and prior status.
pub fn install_profiles(
    sys: &dyn System,
    cfg: &hgl_ai_config::Config,
) -> Result<Vec<(String, ProfileInstall)>> {
    let mut out = Vec::new();
    for (name, _, file) in profile_skill_paths(sys.env(), cfg) {
        let file = match file {
            Ok(file) => file,
            Err(why) => {
                out.push((name, Err(why)));
                continue;
            }
        };
        let before = status_at(sys, &file);
        if before != Status::Current {
            sys.write(&file, SKILL.as_bytes(), 0o644)
                .map_err(io_at(&file))?;
        }
        out.push((name, Ok((file, before))));
    }
    Ok(out)
}

/// Remove the skill from every login profile's checked directory, keeping the login;
/// returns the directories removed.
pub fn remove_profiles(sys: &dyn System, cfg: &hgl_ai_config::Config) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for (name, profile) in &cfg.profile {
        if profile.config_dir.is_none() {
            continue;
        }
        let Some(dir) = profile_skill(sys.env(), cfg, name)
            .ok()
            .and_then(|f| f.parent().map(PathBuf::from))
        else {
            continue;
        };
        if sys.exists(&dir) {
            sys.remove_dir_all(&dir).map_err(io_at(&dir))?;
            out.push(dir);
        }
    }
    Ok(out)
}

/// Remove the skill's directory for `rt`; returns whether there was one.
pub fn remove(sys: &dyn System, rt: Runtime) -> Result<bool> {
    let d = skill_dir(sys.env(), rt);
    let had = sys.exists(&d);
    sys.remove_dir_all(&d).map_err(io_at(&d))?;
    Ok(had)
}

/// Where this user's agent CLIs may be, in search order (hgl-ai#1201): the `PATH` the
/// installed bridge service records (what turns run with), the CLIs' native install
/// directories (Claude's local install, Kimi's `bin`), the user's local `bin`, then the caller's own `PATH`. A plain `sudo -u NAME`
/// resets `PATH`, and a native install is often on none, so `PATH` alone misses them.
/// `client install` and `doctor` both look here.
pub fn search_path(sys: &dyn System) -> String {
    let env = sys.env();
    let recorded = service::recorded_path(sys, Service::Bridge).unwrap_or_default();
    let native = [
        hgl_ai_config::AccountPaths::default()
            .runtime_home(&env.home, Runtime::Claude)
            .join("local"),
        hgl_ai_config::AccountPaths::default()
            .runtime_home(&env.home, Runtime::Kimi)
            .join("bin"),
        env.home.join(".local/bin"),
    ]
    .map(|d| d.display().to_string());
    let mut dirs: Vec<&str> = Vec::new();
    for d in std::iter::once(recorded.as_str())
        .chain(native.iter().map(String::as_str))
        .chain(std::iter::once(env.path_var.as_str()))
        .flat_map(|p| p.split(':'))
    {
        if !d.is_empty() && !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs.join(":")
}

/// `rt`'s CLI, wherever [`search_path`] finds it.
pub fn discover(sys: &dyn System, rt: Runtime) -> Option<PathBuf> {
    sys.which_on(&search_path(sys), rt.as_str())
}

/// The agent CLIs [`discover`] finds.
pub fn installed_clis(sys: &dyn System) -> Vec<(Runtime, PathBuf)> {
    Runtime::ALL
        .iter()
        .filter_map(|&rt| discover(sys, rt).map(|p| (rt, p)))
        .collect()
}

pub(crate) fn runtime_bin(sys: &dyn System, path: Option<&str>, rt: Runtime) -> Option<PathBuf> {
    if rt == Runtime::Kimi {
        let native = hgl_ai_config::AccountPaths::default()
            .runtime_home(&sys.env().home, rt)
            .join("bin");
        if let Some(bin) = native
            .to_str()
            .and_then(|dir| sys.which_on(dir, rt.as_str()))
        {
            return Some(bin);
        }
    }
    match path {
        Some(path) => sys.which_on(path, rt.as_str()),
        None => sys.which(rt.as_str()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Os;
    use crate::sys::fake::Fake;

    #[test]
    fn front_matter() {
        assert!(SKILL.starts_with("---\nname: hgl-ai\ndescription: "));
        assert!(SKILL.contains("$HGL_AI_SEAT"));
    }

    #[test]
    fn every_runtime_gets_both_proto19_templates() {
        use hgl_ai_proto::{BatchReviewReceipt, ReviewReceipt, check_head};

        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        for &runtime in Runtime::ALL {
            install(&f, runtime).unwrap();
            let skill = std::fs::read_to_string(skill_path(&f.env, runtime)).unwrap();
            let reviewer = skill.split_once("**Reviewer.**").unwrap().1;
            let mut templates = reviewer
                .split("```json\n")
                .skip(1)
                .map(|block| block.split_once("\n```").unwrap().0);
            let review: ReviewReceipt = serde_json::from_str(templates.next().unwrap()).unwrap();
            check_head(&review.head).unwrap();
            check_head(&review.main).unwrap();
            let batch: BatchReviewReceipt =
                serde_json::from_str(templates.next().unwrap()).unwrap();
            check_head(&batch.tip).unwrap();
            check_head(&batch.main).unwrap();
            check_head(&batch.members[0].head).unwrap();
            let family = hgl_ai_config::native_family(runtime);
            assert!(reviewer.lines().any(|line| {
                line.to_ascii_lowercase()
                    .starts_with(&format!("| {runtime} | `{family}` | "))
            }));
            assert!(reviewer.contains("--body-file \"$HGL_AI_TASK_DIR/receipt.json\""));
        }
    }

    #[test]
    fn skill_install_and_saved_login_use_the_same_runtime_root() {
        let d = tempfile::tempdir().unwrap();
        let mut f = Fake::new(d.path(), Os::Linux);
        let state = d.path().join("role-codex");
        let var = |key: &str| (key == "CODEX_HOME").then(|| state.clone().into_os_string());
        f.env.account_paths = hgl_ai_config::AccountPaths::capture(var);
        let probe = hgl_ai_usage::auth::ProbeCredentials::new(Some(&f.env.home), var);
        install(&f, Runtime::Codex).unwrap();
        assert!(state.join("skills/hgl-ai/SKILL.md").is_file());
        assert!(!probe.present(Runtime::Codex));
        f.write(
            &state.join("auth.json"),
            br#"{"tokens":{"access_token":"fixture"}}"#,
            0o600,
        )
        .unwrap();
        assert!(probe.present(Runtime::Codex));
        assert_eq!(status(&f, Runtime::Codex), Status::Current);
        let bridge = crate::service::Spec::hgl_ai(Service::Bridge, &f, d.path());
        assert!(
            bridge
                .env
                .contains(&("CODEX_HOME".into(), state.display().to_string()))
        );
    }

    #[test]
    fn paths_per_cli() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        let h = &f.env.home;
        assert_eq!(
            skill_path(&f.env, Runtime::Claude),
            h.join(".claude/skills/hgl-ai/SKILL.md")
        );
        assert_eq!(
            skill_path(&f.env, Runtime::Codex),
            h.join(".codex/skills/hgl-ai/SKILL.md")
        );
        assert_eq!(
            skill_path(&f.env, Runtime::Agy),
            h.join(".gemini/config/skills/hgl-ai/SKILL.md")
        );
        assert_eq!(
            skill_path(&f.env, Runtime::Kimi),
            h.join(".kimi-code/skills/hgl-ai/SKILL.md")
        );
    }

    #[test]
    fn kimi_native_install_is_discovered_without_path() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        let bin = f.env.home.join(".kimi-code/bin");
        f.tool_at("kimi", &bin);
        assert_eq!(installed_clis(&f), [(Runtime::Kimi, bin.join("kimi"))]);
    }

    #[test]
    fn install_status_remove() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        assert_eq!(status(&f, Runtime::Codex), Status::Missing);
        assert_eq!(install(&f, Runtime::Codex).unwrap(), Status::Missing);
        assert_eq!(status(&f, Runtime::Codex), Status::Current);
        std::fs::write(skill_path(&f.env, Runtime::Codex), "old").unwrap();
        assert_eq!(status(&f, Runtime::Codex), Status::Stale);
        assert_eq!(install(&f, Runtime::Codex).unwrap(), Status::Stale);
        assert_eq!(
            std::fs::read_to_string(skill_path(&f.env, Runtime::Codex)).unwrap(),
            SKILL
        );
        assert!(remove(&f, Runtime::Codex).unwrap());
        assert!(!skill_dir(&f.env, Runtime::Codex).exists());
        assert!(
            f.env.home.join(".codex/skills").exists(),
            "only our directory goes"
        );
        assert!(!remove(&f, Runtime::Codex).unwrap());
    }

    #[test]
    fn finds_clis() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        f.tool("codex");
        f.tool("agy");
        let found: Vec<Runtime> = installed_clis(&f).into_iter().map(|(r, _)| r).collect();
        assert_eq!(found, [Runtime::Codex, Runtime::Agy]);
    }
}
