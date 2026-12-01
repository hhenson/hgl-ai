//! What a `Cargo.lock` needs that a Cargo home does not hold, from the home's contents
//! (hgl-ai#555): the builder's fetch phase repairs and fetches by it, and `doctor`
//! reports it for main's lockfile. Nothing here trusts a record of an earlier fetch.

use std::path::{Path, PathBuf};

/// The gaps of one lockfile in one Cargo home.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CargoGaps {
    /// `name version` of each locked package the home lacks (or holds only corrupt).
    pub missing: Vec<String>,
    /// Downloaded `.crate` files whose SHA-256 is not the lockfile's checksum.
    pub corrupt: Vec<PathBuf>,
}

impl CargoGaps {
    pub fn is_empty(&self) -> bool {
        self.missing.is_empty() && self.corrupt.is_empty()
    }
}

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

fn sha256(path: &Path) -> std::io::Result<String> {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    std::io::copy(&mut std::fs::File::open(path)?, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

/// Check every registry and git package of `lock` (a `Cargo.lock`'s text) against
/// `cargo_home`: a registry package needs its `.crate` with the locked checksum, a git
/// package a checkout of its locked commit. Path packages need nothing.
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
        let label = format!("{name} {version}");
        if source.starts_with("registry+") || source.starts_with("sparse+") {
            let file = format!("{name}-{version}.crate");
            let found: Vec<PathBuf> = registries
                .iter()
                .map(|r| r.join(&file))
                .filter(|f| f.is_file())
                .collect();
            let good = match field("checksum") {
                // An old lockfile without checksums: presence is all there is to check.
                None => !found.is_empty(),
                Some(want) => {
                    let mut good = false;
                    for f in &found {
                        if sha256(f).is_ok_and(|h| h.eq_ignore_ascii_case(want)) {
                            good = true;
                        } else {
                            gaps.corrupt.push(f.clone());
                        }
                    }
                    good
                }
            };
            if !good {
                gaps.missing.push(label);
            }
        } else if let Some(rev) = source.strip_prefix("git+").and_then(|s| s.rsplit_once('#')) {
            let rev = rev.1;
            let checked_out = checkouts.iter().any(|d| {
                d.file_name()
                    .map(|n| n.to_string_lossy())
                    .is_some_and(|n| n.len() >= 7 && rev.starts_with(n.as_ref()))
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

    fn lock(checksum: &str) -> String {
        format!(
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\n\
             [[package]]\nname = \"itoa\"\nversion = \"1.0.19\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
             checksum = \"{checksum}\"\n\n\
             [[package]]\nname = \"gitdep\"\nversion = \"0.2.0\"\n\
             source = \"git+https://example.invalid/g?branch=main#0123456789abcdef0123456789abcdef01234567\"\n"
        )
    }

    fn checksum() -> String {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(ITOA))
    }

    #[test]
    fn present_verified_dependencies_leave_no_gap() {
        let home = tempfile::tempdir().unwrap();
        let reg = home
            .path()
            .join("registry/cache/index.crates.io-1949cf8c6b5b557f");
        fs::create_dir_all(&reg).unwrap();
        fs::write(reg.join("itoa-1.0.19.crate"), ITOA).unwrap();
        fs::create_dir_all(home.path().join("git/checkouts/g-abc/0123456")).unwrap();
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
        let reg = home
            .path()
            .join("registry/cache/index.crates.io-1949cf8c6b5b557f");
        fs::create_dir_all(&reg).unwrap();
        fs::write(reg.join("itoa-1.0.19.crate"), b"tampered").unwrap();
        fs::create_dir_all(home.path().join("git/checkouts/g-abc/0123456")).unwrap();
        let gaps = cargo_gaps(home.path(), &lock(&checksum())).unwrap();
        assert_eq!(gaps.missing, ["itoa 1.0.19"]);
        assert_eq!(gaps.corrupt, [reg.join("itoa-1.0.19.crate")]);
    }

    #[test]
    fn a_lockfile_that_is_not_toml_is_an_error() {
        let home = tempfile::tempdir().unwrap();
        assert!(cargo_gaps(home.path(), "[[package]\nname=").is_err());
        assert!(cargo_gaps(home.path(), "version = 4\n").unwrap().is_empty());
    }
}
