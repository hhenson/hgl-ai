//! What a `Cargo.lock` needs that a Cargo home does not hold, from the home's contents
//! (hgl-ai#555): the builder's fetch phase repairs and fetches by it, and `doctor`
//! reports it for main's lockfile. Nothing here trusts a record of an earlier fetch.
//!
//! Confinement: a lockfile is untrusted text. Its names, versions and revisions are
//! validated before any becomes part of a path, and every file read or offered for
//! removal is a regular file reached through real directories of the Cargo home, never
//! a link (see [`is_archive`]). Nothing here or in its callers removes a download: a
//! copy that does not match is simply not counted.

use std::path::{Path, PathBuf};

/// The gaps of one lockfile in one Cargo home.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CargoGaps {
    /// `name version` of each locked package the home lacks: no archive with the
    /// lockfile's checksum, or no usable checkout of its locked commit.
    pub missing: Vec<String>,
}

impl CargoGaps {
    pub fn is_empty(&self) -> bool {
        self.missing.is_empty()
    }
}

/// The real (not linked) subdirectories of `dir`.
fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

fn is_real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

fn is_real_file(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
}

fn sha256(path: &Path) -> std::io::Result<String> {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    std::io::copy(&mut std::fs::File::open(path)?, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

/// A package name as a registry can publish one.
fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A semver version: no separator, no leading dot.
fn valid_version(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

/// Whether `path` is one downloaded archive of `cargo_home`, safe to read:
/// `<cargo_home>/registry/cache/<registry>/<name>-<version>.crate`, its every directory
/// a real one (no link anywhere below `cargo_home`), the file itself regular.
fn is_archive(cargo_home: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(cargo_home.join("registry/cache")) else {
        return false;
    };
    let parts: Vec<_> = rel.components().collect();
    let [
        std::path::Component::Normal(registry),
        std::path::Component::Normal(file),
    ] = parts.as_slice()
    else {
        return false;
    };
    let (Some(registry), Some(file)) = (registry.to_str(), file.to_str()) else {
        return false;
    };
    let Some(stem) = file.strip_suffix(".crate") else {
        return false;
    };
    // `<name>-<version>`: some split must give a valid name and version.
    let named = stem
        .match_indices('-')
        .any(|(i, _)| valid_name(&stem[..i]) && valid_version(&stem[i + 1..]));
    named
        && valid_name(registry.replace('.', "-").as_str())
        && [
            cargo_home.join("registry"),
            cargo_home.join("registry/cache"),
            cargo_home.join("registry/cache").join(registry),
        ]
        .iter()
        .all(|d| is_real_dir(d))
        && is_real_file(path)
}

/// The commit a Cargo git checkout is at, from `.git/HEAD` (a commit, or a branch ref
/// in `refs/heads/` or `packed-refs`), read without following a link.
fn checkout_head(dir: &Path) -> Option<String> {
    use std::io::Read as _;
    let read = |p: &Path| -> Option<String> {
        if !is_real_file(p) {
            return None;
        }
        let mut s = String::new();
        std::fs::File::open(p)
            .ok()?
            .take(1 << 20)
            .read_to_string(&mut s)
            .ok()?;
        Some(s)
    };
    let git = dir.join(".git");
    if !is_real_dir(&git) {
        return None;
    }
    let head = read(&git.join("HEAD"))?;
    let head = head.trim();
    let Some(r) = head.strip_prefix("ref: ") else {
        return Some(head.to_string());
    };
    let branch = r.strip_prefix("refs/heads/")?;
    if branch.is_empty()
        || branch
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
        || !branch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'/'))
    {
        return None;
    }
    if let Some(s) = read(&git.join("refs/heads").join(branch)) {
        return Some(s.trim().to_string());
    }
    read(&git.join("packed-refs"))?.lines().find_map(|l| {
        let (sha, name) = l.split_once(' ')?;
        (name == r).then(|| sha.to_string())
    })
}

/// Whether a checkout holds the manifest of package `name`: a regular `Cargo.toml`
/// whose `[package] name` is it, at most six directories down, links not followed.
fn has_package(dir: &Path, name: &str) -> bool {
    use std::io::Read as _;
    let mut todo = vec![(dir.to_path_buf(), 0usize)];
    let mut seen = 0usize;
    while let Some((d, depth)) = todo.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            seen += 1;
            if seen > 20_000 {
                return false;
            }
            let Ok(kind) = e.file_type() else { continue };
            let file = e.file_name();
            if kind.is_dir() && depth < 6 && file != ".git" && file != "target" {
                todo.push((e.path(), depth + 1));
            } else if kind.is_file() && file == "Cargo.toml" {
                let mut text = String::new();
                let read = std::fs::File::open(e.path())
                    .and_then(|f| f.take(1 << 20).read_to_string(&mut text));
                let declared = read.is_ok()
                    && text
                        .parse::<toml::Table>()
                        .ok()
                        .and_then(|t| t.get("package")?.get("name")?.as_str().map(str::to_owned))
                        .is_some_and(|n| n == name);
                if declared {
                    return true;
                }
            }
        }
    }
    false
}

/// Check every registry and git package of `lock` (a `Cargo.lock`'s text) against
/// `cargo_home`: a registry package needs its `.crate` with the locked checksum; a git
/// package a finished checkout (`.cargo-ok`) at its locked commit. Path packages need
/// nothing. A name, version or revision that could not be a registry's is an error.
pub fn cargo_gaps(cargo_home: &Path, lock: &str) -> Result<CargoGaps, String> {
    let doc: toml::Table = lock
        .parse()
        .map_err(|e: toml::de::Error| format!("Cargo.lock: {}", e.message()))?;
    let packages = match doc.get("package") {
        None => return Ok(CargoGaps::default()),
        Some(toml::Value::Array(a)) => a,
        Some(_) => return Err("Cargo.lock: `package` is not an array".into()),
    };
    let registries = subdirs(&cargo_home.join("registry/cache"));
    let checkouts: Vec<PathBuf> = subdirs(&cargo_home.join("git/checkouts"))
        .iter()
        .flat_map(|d| subdirs(d))
        .collect();
    let mut gaps = CargoGaps::default();
    for p in packages {
        let field = |k: &str| p.get(k).and_then(toml::Value::as_str);
        let (Some(name), Some(version)) = (field("name"), field("version")) else {
            return Err("Cargo.lock: a package without a name or version".into());
        };
        let Some(source) = field("source") else {
            continue;
        };
        if !valid_name(name) || !valid_version(version) {
            return Err("Cargo.lock: a package name or version no registry allows".into());
        }
        let label = format!("{name} {version}");
        if source.starts_with("registry+") || source.starts_with("sparse+") {
            let file = format!("{name}-{version}.crate");
            let found: Vec<PathBuf> = registries
                .iter()
                .map(|r| r.join(&file))
                .filter(|f| is_archive(cargo_home, f))
                .collect();
            // Another registry may publish other bytes under the same name and version:
            // a copy counts only with the locked checksum, and none is ever removed.
            let good = match field("checksum") {
                // An old lockfile without checksums: presence is all there is to check.
                None => !found.is_empty(),
                Some(want) => found
                    .iter()
                    .any(|f| sha256(f).is_ok_and(|h| h.eq_ignore_ascii_case(want))),
            };
            if !good {
                gaps.missing.push(label);
            }
        } else if let Some((_, rev)) = source.strip_prefix("git+").and_then(|s| s.rsplit_once('#'))
        {
            if rev.len() != 40 || !rev.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("Cargo.lock: a git revision that is not a commit id".into());
            }
            let checked_out = checkouts.iter().any(|d| {
                d.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.len() >= 7 && rev.starts_with(n))
                    && is_real_file(&d.join(".cargo-ok"))
                    && checkout_head(d).is_some_and(|h| h.eq_ignore_ascii_case(rev))
                    && has_package(d, name)
            });
            if !checked_out {
                gaps.missing.push(label);
            }
        }
    }
    Ok(gaps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const ITOA: &[u8] = b"pretend crate bytes";
    const REV: &str = "0123456789abcdef0123456789abcdef01234567";
    const REG: &str = "registry/cache/index.crates.io-1949cf8c6b5b557f";

    fn lock(checksum: &str) -> String {
        format!(
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\n\
             [[package]]\nname = \"itoa\"\nversion = \"1.0.19\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
             checksum = \"{checksum}\"\n\n\
             [[package]]\nname = \"gitdep\"\nversion = \"0.2.0\"\n\
             source = \"git+https://example.invalid/g?branch=main#{REV}\"\n"
        )
    }

    fn checksum() -> String {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(ITOA))
    }

    /// A finished Cargo checkout of `rev` on branch `main`, as `cargo fetch` leaves it.
    fn checkout(home: &Path, rev: &str) -> PathBuf {
        let d = home.join("git/checkouts/g-abc").join(&rev[..7]);
        fs::create_dir_all(d.join(".git/refs/heads")).unwrap();
        fs::write(d.join(".cargo-ok"), "").unwrap();
        fs::write(d.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(d.join(".git/refs/heads/main"), format!("{rev}\n")).unwrap();
        fs::create_dir_all(d.join("gitdep")).unwrap();
        fs::write(
            d.join("gitdep/Cargo.toml"),
            "[package]\nname = \"gitdep\"\nversion = \"0.2.0\"\n",
        )
        .unwrap();
        d
    }

    #[test]
    fn present_verified_dependencies_leave_no_gap() {
        let home = tempfile::tempdir().unwrap();
        let reg = home.path().join(REG);
        fs::create_dir_all(&reg).unwrap();
        fs::write(reg.join("itoa-1.0.19.crate"), ITOA).unwrap();
        checkout(home.path(), REV);
        assert!(
            cargo_gaps(home.path(), &lock(&checksum()))
                .unwrap()
                .is_empty()
        );
    }

    /// hgl-ai#559 review: removing the data, not a record of it, is what counts.
    #[test]
    fn removed_or_corrupt_data_is_a_gap() {
        let home = tempfile::tempdir().unwrap();
        let gaps = cargo_gaps(home.path(), &lock(&checksum())).unwrap();
        assert_eq!(gaps.missing, ["itoa 1.0.19", "gitdep 0.2.0"]);
        let reg = home.path().join(REG);
        fs::create_dir_all(&reg).unwrap();
        fs::write(reg.join("itoa-1.0.19.crate"), b"tampered").unwrap();
        checkout(home.path(), REV);
        let gaps = cargo_gaps(home.path(), &lock(&checksum())).unwrap();
        assert_eq!(gaps.missing, ["itoa 1.0.19"]);
        // Nothing is removed: the tampered copy is just not counted.
        assert_eq!(
            fs::read(reg.join("itoa-1.0.19.crate")).unwrap(),
            b"tampered"
        );
    }

    /// hgl-ai#559 r5 round 3 (6): two registries may publish other bytes under one name
    /// and version. The one with the locked checksum counts; the other is left alone.
    #[test]
    fn another_registrys_archive_is_neither_counted_against_nor_removed() {
        let home = tempfile::tempdir().unwrap();
        let ours = home.path().join(REG);
        let other = home
            .path()
            .join("registry/cache/mirror.example-0123456789abcdef");
        for (dir, bytes) in [(&ours, ITOA), (&other, b"other registry bytes".as_slice())] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("itoa-1.0.19.crate"), bytes).unwrap();
        }
        checkout(home.path(), REV);
        assert!(
            cargo_gaps(home.path(), &lock(&checksum()))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            fs::read(other.join("itoa-1.0.19.crate")).unwrap(),
            b"other registry bytes"
        );
    }

    /// hgl-ai#559 r5 round 3 (7): a marker and a HEAD are not a checkout; the package's
    /// manifest must be there.
    #[test]
    fn a_checkout_without_the_package_manifest_is_a_gap() {
        let home = tempfile::tempdir().unwrap();
        let reg = home.path().join(REG);
        fs::create_dir_all(&reg).unwrap();
        fs::write(reg.join("itoa-1.0.19.crate"), ITOA).unwrap();
        let d = checkout(home.path(), REV);
        assert!(
            cargo_gaps(home.path(), &lock(&checksum()))
                .unwrap()
                .is_empty()
        );
        fs::write(d.join("gitdep/Cargo.toml"), "[package]\nname = \"other\"\n").unwrap();
        assert_eq!(
            cargo_gaps(home.path(), &lock(&checksum())).unwrap().missing,
            ["gitdep 0.2.0"]
        );
        fs::remove_dir_all(d.join("gitdep")).unwrap();
        assert_eq!(
            cargo_gaps(home.path(), &lock(&checksum())).unwrap().missing,
            ["gitdep 0.2.0"]
        );
    }

    /// hgl-ai#559 r5 round 2 (6): a directory named for the commit is not a checkout.
    #[test]
    fn an_empty_or_other_git_checkout_is_a_gap() {
        let home = tempfile::tempdir().unwrap();
        let reg = home.path().join(REG);
        fs::create_dir_all(&reg).unwrap();
        fs::write(reg.join("itoa-1.0.19.crate"), ITOA).unwrap();
        let empty = home.path().join("git/checkouts/g-abc").join(&REV[..7]);
        fs::create_dir_all(&empty).unwrap();
        let gaps = cargo_gaps(home.path(), &lock(&checksum())).unwrap();
        assert_eq!(gaps.missing, ["gitdep 0.2.0"]);
        // Unfinished (no .cargo-ok), or at another commit with the same short id.
        let d = checkout(home.path(), REV);
        fs::remove_file(d.join(".cargo-ok")).unwrap();
        assert_eq!(
            cargo_gaps(home.path(), &lock(&checksum())).unwrap().missing,
            ["gitdep 0.2.0"]
        );
        fs::write(d.join(".cargo-ok"), "").unwrap();
        fs::write(
            d.join(".git/refs/heads/main"),
            "0123456ffffffffffffffffffffffffffffffff\n",
        )
        .unwrap();
        assert_eq!(
            cargo_gaps(home.path(), &lock(&checksum())).unwrap().missing,
            ["gitdep 0.2.0"]
        );
        // A detached HEAD at the commit, and a packed branch, both count.
        fs::write(d.join(".git/HEAD"), format!("{REV}\n")).unwrap();
        assert!(
            cargo_gaps(home.path(), &lock(&checksum()))
                .unwrap()
                .is_empty()
        );
        fs::write(d.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::remove_file(d.join(".git/refs/heads/main")).unwrap();
        fs::write(
            d.join(".git/packed-refs"),
            format!("# pack-refs\n{REV} refs/heads/main\n"),
        )
        .unwrap();
        assert!(
            cargo_gaps(home.path(), &lock(&checksum()))
                .unwrap()
                .is_empty()
        );
        // A ref that climbs out of .git is never read.
        fs::write(d.join(".git/HEAD"), "ref: refs/heads/../../../../outside\n").unwrap();
        assert_eq!(
            cargo_gaps(home.path(), &lock(&checksum())).unwrap().missing,
            ["gitdep 0.2.0"]
        );
    }

    /// hgl-ai#559 r5 round 2 (1): lockfile strings never become a path out of the
    /// registry directory.
    #[test]
    fn a_name_or_version_that_climbs_out_is_an_error() {
        let home = tempfile::tempdir().unwrap();
        let outside = home.path().join("victim.crate");
        fs::write(&outside, b"keep").unwrap();
        for (name, version) in [
            ("../../../../victim", "1.0.0"),
            ("itoa", "1.0.0/../../../../../victim"),
            ("a/b", "1.0.0"),
            ("", "1.0.0"),
            ("itoa", ".."),
        ] {
            let l = format!(
                "[[package]]\nname = {name:?}\nversion = {version:?}\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"00\"\n"
            );
            assert!(cargo_gaps(home.path(), &l).is_err(), "{name} {version}");
        }
        let bad_rev = lock(&checksum()).replace(REV, "../../x");
        assert!(cargo_gaps(home.path(), &bad_rev).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"keep");
    }

    /// Only a regular archive reached through the home's real directories is read: a
    /// linked registry directory or archive is not.
    #[test]
    fn links_in_the_registry_are_not_read() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(elsewhere.path().join("itoa-1.0.19.crate"), b"victim").unwrap();
        fs::create_dir_all(home.path().join("registry/cache")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), home.path().join(REG)).unwrap();
        let gaps = cargo_gaps(home.path(), &lock(&checksum())).unwrap();
        assert_eq!(gaps.missing[0], "itoa 1.0.19", "{gaps:?}");
        assert!(!is_archive(
            home.path(),
            &home.path().join(REG).join("itoa-1.0.19.crate")
        ));
        fs::remove_file(home.path().join(REG)).unwrap();
        fs::create_dir_all(home.path().join(REG)).unwrap();
        std::os::unix::fs::symlink(
            elsewhere.path().join("itoa-1.0.19.crate"),
            home.path().join(REG).join("itoa-1.0.19.crate"),
        )
        .unwrap();
        let gaps = cargo_gaps(home.path(), &lock(&checksum())).unwrap();
        assert_eq!(gaps.missing[0], "itoa 1.0.19", "{gaps:?}");
        let file = home.path().join(REG).join("itoa-1.0.19.crate");
        assert!(!is_archive(home.path(), &file));
        fs::remove_file(&file).unwrap();
        fs::write(&file, b"x").unwrap();
        assert!(is_archive(home.path(), &file));
        for bad in [
            home.path().join(REG).join("../itoa-1.0.19.crate"),
            home.path().join("registry/cache/itoa-1.0.19.crate"),
            home.path().join(REG).join("x/itoa-1.0.19.crate"),
            home.path().join(REG).join("notes.txt"),
            elsewhere.path().join("itoa-1.0.19.crate"),
        ] {
            assert!(!is_archive(home.path(), &bad), "{}", bad.display());
        }
        assert_eq!(
            fs::read(elsewhere.path().join("itoa-1.0.19.crate")).unwrap(),
            b"victim"
        );
    }

    #[test]
    fn a_lockfile_that_is_not_toml_is_an_error() {
        let home = tempfile::tempdir().unwrap();
        assert!(cargo_gaps(home.path(), "[[package]\nname=").is_err());
        assert!(cargo_gaps(home.path(), "version = 4\n").unwrap().is_empty());
    }
}
