//! Whether the Seatbelt builder's offline Cargo cache holds main's dependencies
//! (hgl-ai#555): the builder fetches each new `Cargo.lock` before its confined steps and
//! leaves a stamp in the cache; this compares main's lockfile, as the builder's clone of
//! each repository last fetched it, with the stamps.

use std::path::PathBuf;

use super::*;

/// The `dependency cache` check of a macOS builder account; `None` elsewhere (no
/// builder cache in this account's home, or no local builder).
pub(super) fn dependency_cache(sys: &dyn System, cfg: &Config) -> Option<Check> {
    const NAME: &str = "dependency cache";
    let env = sys.env();
    if env.os != crate::Os::MacOs || !cfg.builder.local {
        return None;
    }
    let cache = hgl_ai_seatbelt::builder_cache(&env.home);
    if !sys.exists(&cache) {
        return None;
    }
    let clones = env.expand(&cfg.paths.work_root).join("builder/clones");
    let mut repos: Vec<(String, PathBuf)> = std::fs::read_dir(&clones)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
                .collect()
        })
        .unwrap_or_default();
    repos.sort();
    let (mut fresh, mut stale) = (Vec::new(), Vec::new());
    for (repo, clone) in repos {
        let lock = sys.query(
            &Cmd::new("git")
                .arg("--git-dir")
                .arg(clone.display().to_string())
                .args(["show", "refs/remotes/origin/main:Cargo.lock"])
                .timeout(PROBE),
        );
        // No main, or no Cargo.lock on it: nothing for Cargo to fetch.
        let Some(lock) = lock.ok().filter(|o| o.ok()) else {
            continue;
        };
        let name = hgl_ai_proto::redact::single_line(&repo, 64);
        if sys.exists(&hgl_ai_seatbelt::fetch_stamp(
            &cache.join("cargo"),
            lock.stdout.as_bytes(),
        )) {
            fresh.push(name);
        } else {
            stale.push(name);
        }
    }
    Some(match (fresh.is_empty(), stale.is_empty()) {
        (true, true) => Check::ok(NAME, "no builder clone of a Cargo repository yet"),
        (_, true) => Check::ok(
            NAME,
            format!(
                "fetched for main's Cargo.lock: {} (as of the clones' last fetch)",
                fresh.join(", ")
            ),
        ),
        _ => Check::warn(
            NAME,
            format!("main's Cargo.lock not fetched yet: {}", stale.join(", ")),
            "none needed: the next build fetches it outside the step profile; a fetch \
             that fails reports the build not run",
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::Output;
    use crate::sys::fake::Fake;

    fn fixture(root: &Path) -> (Fake, Config, PathBuf) {
        let f = Fake::new(root, crate::Os::MacOs);
        let mut cfg = Config::new("mac");
        cfg.paths.work_root = f.env.home.join("work").display().to_string();
        let cache = hgl_ai_seatbelt::builder_cache(&f.env.home);
        std::fs::create_dir_all(cache.join("cargo")).unwrap();
        for repo in ["hgl-ai", "hgl-compiler", "docs-only"] {
            std::fs::create_dir_all(f.env.home.join("work/builder/clones").join(repo)).unwrap();
        }
        f.on(|c| {
            let dir = c.args.get(1).cloned().unwrap_or_default();
            if dir.ends_with("hgl-ai") {
                Output::success("version = 4\n# hgl-ai main\n")
            } else if dir.ends_with("hgl-compiler") {
                Output::success("version = 4\n# compiler main\n")
            } else {
                Output::failure(128, "fatal: path 'Cargo.lock' does not exist")
            }
        });
        (f, cfg, cache)
    }

    fn stamp(cache: &Path, lock: &str) {
        let s = hgl_ai_seatbelt::fetch_stamp(&cache.join("cargo"), lock.as_bytes());
        std::fs::create_dir_all(s.parent().unwrap()).unwrap();
        std::fs::write(s, "cargo\n").unwrap();
    }

    #[test]
    fn reports_a_clone_whose_main_lockfile_is_not_fetched() {
        let d = tempfile::tempdir().unwrap();
        let (f, cfg, cache) = fixture(d.path());
        stamp(&cache, "version = 4\n# hgl-ai main\n");
        let c = dependency_cache(&f, &cfg).unwrap();
        assert_eq!(c.level, Level::Warn, "{c:?}");
        assert_eq!(c.detail, "main's Cargo.lock not fetched yet: hgl-compiler");
        // The lockfile is read from main of the builder's own clone.
        assert!(
            f.queries().iter().any(|q| q.contains("--git-dir")
                && q.ends_with("show refs/remotes/origin/main:Cargo.lock"))
        );
        stamp(&cache, "version = 4\n# compiler main\n");
        let c = dependency_cache(&f, &cfg).unwrap();
        assert_eq!(c.level, Level::Ok, "{c:?}");
        assert!(c.detail.contains("hgl-ai, hgl-compiler"), "{c:?}");
    }

    #[test]
    fn only_a_macos_builder_account_reports_it() {
        let d = tempfile::tempdir().unwrap();
        let (f, mut cfg, cache) = fixture(d.path());
        cfg.builder.local = false;
        assert!(dependency_cache(&f, &cfg).is_none());
        cfg.builder.local = true;
        std::fs::remove_dir_all(cache).unwrap();
        assert!(dependency_cache(&f, &cfg).is_none());
        let linux = Fake::new(&d.path().join("linux"), crate::Os::Linux);
        assert!(dependency_cache(&linux, &cfg).is_none());
    }
}
