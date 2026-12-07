//! Whether the Seatbelt builder's fetch cache holds main's Cargo dependencies
//! (hgl-ai#555): main's `Cargo.lock`, as the builder's clone of each repository last
//! fetched it, checked against the downloaded files themselves (checksums included).
//! A clone that cannot be inspected is reported, never taken for a healthy one.

use std::path::PathBuf;

use super::*;

/// One repository's state.
enum Repo {
    /// No main, or no `Cargo.lock` on it.
    NoCargo,
    Fresh,
    /// This many locked packages are missing or corrupt.
    Stale(usize),
    /// Why it could not be inspected.
    Unknown(String),
}

fn first_line(s: &str) -> String {
    hgl_ai_proto::redact::single_line(s.lines().next().unwrap_or("").trim(), 120)
}

fn git(sys: &dyn System, clone: &Path, args: &[&str]) -> Result<crate::sys::Output, String> {
    let o = sys
        .query(
            &Cmd::new("git")
                .arg("--git-dir")
                .arg(clone.display().to_string())
                .args(args.iter().copied())
                .timeout(PROBE),
        )
        .map_err(|e| format!("git: {}", first_line(&e.to_string())))?;
    if o.timed_out || o.code.is_none() {
        return Err("git timed out".into());
    }
    Ok(o)
}

fn inspect(sys: &dyn System, clone: &Path, cargo_home: &Path) -> Repo {
    const MAIN: &str = "refs/remotes/origin/main";
    let listed = match git(sys, clone, &["ls-tree", MAIN, "Cargo.lock"]) {
        Ok(o) => o,
        Err(e) => return Repo::Unknown(e),
    };
    if !listed.ok() {
        // A clone that has not fetched main yet has nothing to compare.
        if listed.stderr.contains("Not a valid object name") {
            return Repo::NoCargo;
        }
        return Repo::Unknown(format!("git ls-tree: {}", first_line(&listed.stderr)));
    }
    if listed.stdout.trim().is_empty() {
        return Repo::NoCargo;
    }
    let shown = match git(sys, clone, &["show", &format!("{MAIN}:Cargo.lock")]) {
        Ok(o) if o.ok() => o,
        Ok(o) => return Repo::Unknown(format!("git show: {}", first_line(&o.stderr))),
        Err(e) => return Repo::Unknown(e),
    };
    match hgl_ai_seatbelt::deps::cargo_gaps(cargo_home, &shown.stdout) {
        Ok(g) if g.missing.is_empty() => Repo::Fresh,
        Ok(g) => Repo::Stale(g.missing.len()),
        Err(e) => Repo::Unknown(first_line(&e)),
    }
}

/// The `dependency cache` check of a macOS builder account; `None` elsewhere (no
/// step cache in this account's home, or no local builder).
pub(super) fn dependency_cache(sys: &dyn System, cfg: &Config) -> Option<Check> {
    const NAME: &str = "dependency cache";
    let env = sys.env();
    if env.os != crate::Os::MacOs || !cfg.builder.local {
        return None;
    }
    let builder = env.expand(&cfg.paths.work_root).join("builder");
    // A builder lane's current generation of roots (docs/build.md BUILD-19), else the
    // account's caches and `clones/` from before them.
    let generation = std::fs::read_to_string(builder.join("generation"))
        .ok()
        .and_then(|n| n.trim().parse::<u64>().ok());
    let (step_cache, cargo_home, clones) = match generation {
        Some(n) => (
            builder.join(format!("stepcache.{n}")),
            builder.join(format!("fetch.{n}/cargo")),
            builder.join(format!("clone.{n}")),
        ),
        None => (
            hgl_ai_seatbelt::builder_cache(&env.home),
            hgl_ai_seatbelt::fetch_cache(&env.home).join("cargo"),
            builder.join("clones"),
        ),
    };
    if !sys.exists(&step_cache) {
        return None;
    }
    let mut repos: Vec<(String, PathBuf)> = Vec::new();
    let mut unknown = Vec::new();
    match std::fs::read_dir(&clones) {
        Ok(rd) => {
            for e in rd {
                match e {
                    Ok(e) if e.file_type().is_ok_and(|t| t.is_dir()) => {
                        repos.push((e.file_name().to_string_lossy().into_owned(), e.path()))
                    }
                    Ok(_) => {}
                    Err(e) => unknown.push(format!("clones ({})", first_line(&e.to_string()))),
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => unknown.push(format!("clones ({})", first_line(&e.to_string()))),
    }
    repos.sort();
    let (mut fresh, mut stale) = (Vec::new(), Vec::new());
    for (repo, clone) in repos {
        let name = hgl_ai_proto::redact::single_line(&repo, 64);
        match inspect(sys, &clone, &cargo_home) {
            Repo::NoCargo => {}
            Repo::Fresh => fresh.push(name),
            Repo::Stale(n) => stale.push(format!("{name} ({n} missing)")),
            Repo::Unknown(why) => unknown.push(format!("{name} ({why})")),
        }
    }
    let mut problems = Vec::new();
    if !stale.is_empty() {
        problems.push(format!(
            "main's Cargo.lock not fetched yet: {}",
            stale.join(", ")
        ));
    }
    if !unknown.is_empty() {
        problems.push(format!("could not inspect: {}", unknown.join(", ")));
    }
    Some(if !problems.is_empty() {
        Check::warn(
            NAME,
            problems.join("; "),
            "the next build fetches what is missing outside the step profile (a fetch that \
             fails reports the build not run); check an uninspectable clone with \
             `git --git-dir <clone> ls-tree refs/remotes/origin/main`",
        )
    } else if fresh.is_empty() {
        Check::ok(NAME, "no builder clone of a Cargo repository yet")
    } else {
        Check::ok(
            NAME,
            format!(
                "main's Cargo.lock fetched and verified: {} (as of the clones' last fetch)",
                fresh.join(", ")
            ),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::Output;
    use crate::sys::fake::Fake;

    const CRATE: &[u8] = b"pretend crate";

    fn lock(dep: &str) -> String {
        use sha2::Digest as _;
        format!(
            "version = 4\n\n[[package]]\nname = \"{dep}\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{}\"\n",
            hex::encode(sha2::Sha256::digest(CRATE))
        )
    }

    /// `hgl-ai` and `hgl-compiler` have a Cargo.lock on main; `docs-only` has none,
    /// `fresh-clone` no main yet, and `slow` times out.
    fn fixture(root: &Path) -> (Fake, Config, PathBuf) {
        let f = Fake::new(root, crate::Os::MacOs);
        let mut cfg = Config::new("mac");
        cfg.paths.work_root = f.env.home.join("work").display().to_string();
        std::fs::create_dir_all(hgl_ai_seatbelt::builder_cache(&f.env.home)).unwrap();
        let cargo = hgl_ai_seatbelt::fetch_cache(&f.env.home).join("cargo");
        for repo in ["hgl-ai", "hgl-compiler", "docs-only", "fresh-clone"] {
            std::fs::create_dir_all(f.env.home.join("work/builder/clones").join(repo)).unwrap();
        }
        f.on(|c| {
            let dir = c.args.get(1).cloned().unwrap_or_default();
            let sub = c.args.get(2).map(String::as_str).unwrap_or("");
            let repo = dir.rsplit('/').next().unwrap_or("").to_string();
            match (repo.as_str(), sub) {
                ("slow", _) => Output {
                    code: None,
                    timed_out: true,
                    ..Output::default()
                },
                ("fresh-clone", _) => Output::failure(
                    128,
                    "fatal: Not a valid object name refs/remotes/origin/main",
                ),
                ("docs-only", "ls-tree") => Output::success(""),
                (_, "ls-tree") => Output::success("100644 blob abc\tCargo.lock\n"),
                ("hgl-ai", "show") => Output::success(lock("itoa")),
                ("hgl-compiler", "show") => Output::success(lock("ryu")),
                _ => Output::failure(1, "unexpected"),
            }
        });
        (f, cfg, cargo)
    }

    fn fetched(cargo: &Path, name: &str) {
        let reg = cargo.join("registry/cache/index.crates.io-1949cf8c6b5b557f");
        std::fs::create_dir_all(&reg).unwrap();
        std::fs::write(reg.join(format!("{name}-1.0.0.crate")), CRATE).unwrap();
    }

    #[test]
    fn reports_a_clone_whose_main_lockfile_is_not_fetched() {
        let d = tempfile::tempdir().unwrap();
        let (f, cfg, cargo) = fixture(d.path());
        fetched(&cargo, "itoa");
        let c = dependency_cache(&f, &cfg).unwrap();
        assert_eq!(c.level, Level::Warn, "{c:?}");
        assert_eq!(
            c.detail,
            "main's Cargo.lock not fetched yet: hgl-compiler (1 missing)"
        );
        // The lockfile is read from main of the builder's own clone.
        assert!(
            f.queries().iter().any(|q| q.contains("--git-dir")
                && q.ends_with("show refs/remotes/origin/main:Cargo.lock"))
        );
        fetched(&cargo, "ryu");
        let c = dependency_cache(&f, &cfg).unwrap();
        assert_eq!(c.level, Level::Ok, "{c:?}");
        assert!(c.detail.contains("hgl-ai, hgl-compiler"), "{c:?}");
    }

    /// BUILD-19: a lane's current generation of roots: its clones and its fetch cache,
    /// not the account's.
    #[test]
    fn a_lane_generation_is_read_in_place_of_the_accounts_caches() {
        let d = tempfile::tempdir().unwrap();
        let (f, cfg, account) = fixture(d.path());
        fetched(&account, "itoa");
        fetched(&account, "ryu");
        let builder = f.env.home.join("work/builder");
        std::fs::write(builder.join("generation"), "3\n").unwrap();
        // No step cache of generation 3 yet: nothing to check.
        assert!(dependency_cache(&f, &cfg).is_none());
        std::fs::create_dir_all(builder.join("stepcache.3")).unwrap();
        std::fs::create_dir_all(builder.join("clone.3/hgl-ai")).unwrap();
        let c = dependency_cache(&f, &cfg).unwrap();
        assert_eq!(
            c.detail, "main's Cargo.lock not fetched yet: hgl-ai (1 missing)",
            "{c:?}"
        );
        fetched(&builder.join("fetch.3/cargo"), "itoa");
        assert_eq!(dependency_cache(&f, &cfg).unwrap().level, Level::Ok);
    }

    /// hgl-ai#559 review (r5 2): the downloads themselves, not a record of a fetch.
    #[test]
    fn removed_or_corrupt_downloads_are_stale() {
        let d = tempfile::tempdir().unwrap();
        let (f, cfg, cargo) = fixture(d.path());
        fetched(&cargo, "itoa");
        fetched(&cargo, "ryu");
        assert_eq!(dependency_cache(&f, &cfg).unwrap().level, Level::Ok);
        let reg = cargo.join("registry/cache/index.crates.io-1949cf8c6b5b557f");
        std::fs::write(reg.join("ryu-1.0.0.crate"), b"tampered").unwrap();
        std::fs::remove_file(reg.join("itoa-1.0.0.crate")).unwrap();
        let c = dependency_cache(&f, &cfg).unwrap();
        assert_eq!(c.level, Level::Warn, "{c:?}");
        assert!(
            c.detail
                .contains("hgl-ai (1 missing), hgl-compiler (1 missing)"),
            "{c:?}"
        );
    }

    /// hgl-ai#559 review (r5 5): a clone that cannot be inspected is a warning that
    /// names it, never an OK with nothing to report.
    #[test]
    fn an_uninspectable_clone_is_a_warning_that_names_it() {
        let d = tempfile::tempdir().unwrap();
        let (f, cfg, cargo) = fixture(d.path());
        for repo in ["hgl-ai", "hgl-compiler"] {
            std::fs::remove_dir_all(f.env.home.join("work/builder/clones").join(repo)).unwrap();
        }
        std::fs::create_dir_all(f.env.home.join("work/builder/clones/slow")).unwrap();
        let c = dependency_cache(&f, &cfg).unwrap();
        assert_eq!(c.level, Level::Warn, "{c:?}");
        assert_eq!(c.detail, "could not inspect: slow (git timed out)");
        // No clone with a Cargo.lock, and none that failed: OK, saying so.
        std::fs::remove_dir_all(f.env.home.join("work/builder/clones/slow")).unwrap();
        let c = dependency_cache(&f, &cfg).unwrap();
        assert_eq!(c.level, Level::Ok, "{c:?}");
        assert_eq!(c.detail, "no builder clone of a Cargo repository yet");
        let _ = cargo;
    }

    /// hgl-ai#559 r5 round 2 (6): an empty directory named for the locked commit is not
    /// a checkout.
    #[test]
    fn an_empty_git_checkout_is_stale() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), crate::Os::MacOs);
        let mut cfg = Config::new("mac");
        cfg.paths.work_root = f.env.home.join("work").display().to_string();
        std::fs::create_dir_all(hgl_ai_seatbelt::builder_cache(&f.env.home)).unwrap();
        std::fs::create_dir_all(f.env.home.join("work/builder/clones/gitdeps")).unwrap();
        let rev = "0123456789abcdef0123456789abcdef01234567";
        f.on(move |c| match c.args.get(2).map(String::as_str) {
            Some("ls-tree") => Output::success("100644 blob abc\tCargo.lock\n"),
            _ => Output::success(format!(
                "version = 4\n\n[[package]]\nname = \"g\"\nversion = \"0.1.0\"\nsource = \"git+https://example.invalid/g#{rev}\"\n"
            )),
        });
        let checkout = hgl_ai_seatbelt::fetch_cache(&f.env.home)
            .join("cargo/git/checkouts/g-abc")
            .join(&rev[..7]);
        std::fs::create_dir_all(&checkout).unwrap();
        let c = dependency_cache(&f, &cfg).unwrap();
        assert_eq!(c.level, Level::Warn, "{c:?}");
        assert_eq!(
            c.detail,
            "main's Cargo.lock not fetched yet: gitdeps (1 missing)"
        );
        std::fs::create_dir_all(checkout.join(".git/objects").join(&rev[..2])).unwrap();
        std::fs::write(checkout.join(".cargo-ok"), "").unwrap();
        std::fs::write(checkout.join(".git/HEAD"), format!("{rev}\n")).unwrap();
        // Marker and HEAD alone are not a checkout: the commit and a usable package too.
        assert_eq!(dependency_cache(&f, &cfg).unwrap().level, Level::Warn);
        std::fs::write(
            checkout
                .join(".git/objects")
                .join(&rev[..2])
                .join(&rev[2..]),
            b"commit object",
        )
        .unwrap();
        assert_eq!(dependency_cache(&f, &cfg).unwrap().level, Level::Warn);
        std::fs::create_dir_all(checkout.join("src")).unwrap();
        std::fs::write(
            checkout.join("Cargo.toml"),
            "[package]\nname = \"g\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        assert_eq!(dependency_cache(&f, &cfg).unwrap().level, Level::Warn);
        std::fs::write(checkout.join("src/lib.rs"), "").unwrap();
        assert_eq!(dependency_cache(&f, &cfg).unwrap().level, Level::Ok);
    }

    #[test]
    fn only_a_macos_builder_account_reports_it() {
        let d = tempfile::tempdir().unwrap();
        let (f, mut cfg, _) = fixture(d.path());
        cfg.builder.local = false;
        assert!(dependency_cache(&f, &cfg).is_none());
        cfg.builder.local = true;
        std::fs::remove_dir_all(hgl_ai_seatbelt::builder_cache(&f.env.home)).unwrap();
        assert!(dependency_cache(&f, &cfg).is_none());
        let linux = Fake::new(&d.path().join("linux"), crate::Os::Linux);
        assert!(dependency_cache(&linux, &cfg).is_none());
    }
}
