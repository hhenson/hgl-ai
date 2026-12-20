//! What a `Cargo.lock` needs that a Cargo home does not hold, from the home's contents
//! (hgl-ai#555): the builder's fetch phase verifies by it, and `doctor` reports it for
//! main's lockfile. Nothing here trusts a record of an earlier fetch.
//!
//! The Cargo home is a tree the fetch writes (hgl-ai#559 invariants A4): it is read only
//! through [`crate::cache::at`], handle by handle from the pinned home, never following a link,
//! with every byte count, listing and depth bounded. A lockfile is untrusted text: its
//! names, versions and revisions are validated before any becomes a name to open.
//! Nothing here removes or writes anything.

use std::ffi::CString;
use std::hash::Hash;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use rustc_stable_hash::StableSipHasher128;
use rustix::fs::FileType;
use url::Url;

use crate::cache::at;

/// The largest archive hashed.
const ARCHIVE_BYTES: u64 = 512 << 20;
/// The largest HEAD, ref file, `packed-refs` or manifest read.
const SMALL_BYTES: u64 = 1 << 20;
/// The largest git pack index read.
const PACK_INDEX_BYTES: u64 = 64 << 20;

/// The gaps of one lockfile in one Cargo home.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CargoGaps {
    /// `name version` of each locked package the home lacks: no archive with the
    /// lockfile's checksum, or no usable checkout of its locked commit.
    pub missing: Vec<String>,
    /// Relative paths under `cargo_home` of locked-registry `.crate` entries that exist
    /// for a missing registry package (corrupt, wrong checksum, or non-regular entry)
    /// to remove under the Fetch profile before retrying `cargo fetch` (hgl-ai#572).
    pub corrupt: Vec<PathBuf>,
}

impl CargoGaps {
    pub fn is_empty(&self) -> bool {
        self.missing.is_empty()
    }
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

#[derive(Hash)]
#[repr(isize)]
enum RegistryKind {
    Registry = 2,
    Sparse = 3,
}

// Cargo writes its public index as the source of our locked registry
// packages, even with the sparse transport. Read that protocol identifier
// from our own lock, never from a job-controlled source or host setting.
fn public_index() -> &'static Url {
    static INDEX: std::sync::OnceLock<Url> = std::sync::OnceLock::new();
    INDEX.get_or_init(|| {
        include_str!("../../Cargo.lock")
            .lines()
            .filter_map(|line| {
                line.strip_prefix("source = \"registry+")
                    .and_then(|v| v.strip_suffix('"'))
            })
            .filter(|url| url.ends_with("/crates.io-index"))
            .find_map(|url| Url::parse(url).ok())
            .expect("builder locks registry packages")
    })
}

fn registry_cache_name(source: &str) -> Result<String, String> {
    let (protocol, address) = source
        .split_once('+')
        .ok_or("Cargo.lock: an invalid registry source")?;
    let (kind, parsed) = match protocol {
        "registry" => (RegistryKind::Registry, Url::parse(address)),
        "sparse" => (RegistryKind::Sparse, Url::parse(source)),
        _ => return Err("Cargo.lock: an invalid registry source".into()),
    };
    let url = parsed.map_err(|_| "Cargo.lock: an invalid registry URL".to_string())?;
    let host = url
        .host_str()
        .ok_or("Cargo.lock: a registry URL without a host")?;
    let mut canonical = url.clone();
    if canonical.path().ends_with('/') {
        canonical.path_segments_mut().unwrap().pop_if_empty();
    }
    if canonical.host_str() == public_index().host_str() {
        canonical.set_path(&canonical.path().to_lowercase());
    }
    if protocol == "registry" && canonical.path().ends_with(".git") {
        let last = canonical.path_segments().unwrap().next_back().unwrap();
        let stem = last[..last.len() - 4].to_owned();
        canonical.path_segments_mut().unwrap().pop().push(&stem);
    }
    let mut hasher = StableSipHasher128::new();
    kind.hash(&mut hasher);
    canonical.as_str().hash(&mut hasher);
    let hash = std::hash::Hasher::finish(&hasher);
    Ok(format!("{host}-{}", hex::encode(hash.to_le_bytes())))
}

fn registry_cache_names(source: &str) -> Result<Vec<String>, String> {
    let mut names = vec![registry_cache_name(source)?];
    if source.strip_prefix("registry+") == Some(public_index().as_str()) {
        let registry = public_index()
            .path_segments()
            .unwrap()
            .next_back()
            .unwrap()
            .strip_suffix("-index")
            .unwrap();
        names.push(registry_cache_name(&format!(
            "sparse+https://index.{registry}/"
        ))?);
    }
    Ok(names)
}

use std::os::unix::ffi::OsStrExt as _;

fn small(dir: &OwnedFd, rel: &str) -> Option<String> {
    let path = Path::new(rel);
    let parent = at::open_dir(dir, path.parent()?).ok()?;
    let n = CString::new(path.file_name()?.as_bytes()).ok()?;
    String::from_utf8(at::read(&parent, &n, SMALL_BYTES)?).ok()
}

/// The commit a Cargo git checkout is at, from `.git/HEAD` (a commit, or a branch ref in
/// `refs/heads/` or `packed-refs`).
fn checkout_head(dir: &OwnedFd) -> Option<String> {
    let head = small(dir, ".git/HEAD")?;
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
    if let Some(s) = small(dir, &format!(".git/refs/heads/{branch}")) {
        return Some(s.trim().to_string());
    }
    small(dir, ".git/packed-refs")?.lines().find_map(|l| {
        let (sha, name) = l.split_once(' ')?;
        (name == r).then(|| sha.to_string())
    })
}

fn regular_file(dir: &OwnedFd, rel: &Path) -> bool {
    let Some(parent) = rel.parent() else {
        return false;
    };
    let Some(name) = rel.file_name() else {
        return false;
    };
    let Ok(parent) = at::open_dir(dir, parent) else {
        return false;
    };
    let Ok(name) = CString::new(name.as_bytes()) else {
        return false;
    };
    at::open_file(&parent, &name).is_some()
}

fn pack_index_contains(index: &[u8], rev: &[u8; 20]) -> bool {
    fn number(bytes: &[u8], at: usize) -> Option<usize> {
        Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize)
    }
    let (count, names, stride, skip, per_entry, trailer) =
        if index.starts_with(b"\xfftOc\x00\x00\x00\x02") {
            (number(index, 1028), 1032, 20, 0, 8, 40)
        } else {
            (number(index, 1020), 1024, 24, 4, 0, 40)
        };
    let Some(count) = count else {
        return false;
    };
    let Some(size) = count
        .checked_mul(stride + per_entry)
        .and_then(|n| n.checked_add(names + trailer))
    else {
        return false;
    };
    if index.len() < size {
        return false;
    }
    index[names..names + count * stride]
        .chunks_exact(stride)
        .map(|entry| &entry[skip..skip + 20])
        .collect::<Vec<_>>()
        .binary_search_by(|candidate| candidate.cmp(&rev.as_slice()))
        .is_ok()
}

fn has_commit(dir: &OwnedFd, rev: &str) -> bool {
    if regular_file(
        dir,
        &Path::new(".git/objects").join(&rev[..2]).join(&rev[2..]),
    ) {
        return true;
    }
    let Ok(pack) = at::open_dir(dir, Path::new(".git/objects/pack")) else {
        return false;
    };
    let Ok(entries) = at::list(&pack) else {
        return false;
    };
    let mut rev_bytes = [0u8; 20];
    if hex::decode_to_slice(rev, &mut rev_bytes).is_err() {
        return false;
    }
    entries.into_iter().any(|(name, kind)| {
        if kind != FileType::RegularFile || !name.as_bytes().ends_with(b".idx") {
            return false;
        }
        let mut pack_name = name.as_bytes().to_vec();
        pack_name.truncate(pack_name.len() - 4);
        pack_name.extend_from_slice(b".pack");
        let Ok(pack_name) = CString::new(pack_name) else {
            return false;
        };
        at::open_file(&pack, &pack_name).is_some()
            && at::read(&pack, &name, PACK_INDEX_BYTES)
                .is_some_and(|index| pack_index_contains(&index, &rev_bytes))
    })
}

fn target_file(dir: &OwnedFd, path: &str) -> bool {
    let path = Path::new(path);
    !path.as_os_str().is_empty()
        && !path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        && regular_file(dir, path)
}

fn auto_bins(dir: &OwnedFd) -> bool {
    if regular_file(dir, Path::new("src/main.rs")) {
        return true;
    }
    let Ok(bin) = at::open_dir(dir, Path::new("src/bin")) else {
        return false;
    };
    at::list(&bin).is_ok_and(|entries| {
        entries.into_iter().any(|(name, kind)| {
            (kind == FileType::RegularFile && name.as_bytes().ends_with(b".rs"))
                || (kind == FileType::Directory
                    && at::open_dir(
                        &bin,
                        Path::new(std::ffi::OsStr::from_bytes(name.as_bytes())),
                    )
                    .is_ok_and(|d| regular_file(&d, Path::new("main.rs"))))
        })
    })
}

fn usable_manifest(dir: &OwnedFd, manifest: &toml::Table) -> bool {
    if let Some(lib) = manifest.get("lib").and_then(toml::Value::as_table) {
        if lib
            .get("path")
            .and_then(toml::Value::as_str)
            .is_some_and(|path| target_file(dir, path))
            || (!lib.contains_key("path") && regular_file(dir, Path::new("src/lib.rs")))
        {
            return true;
        }
    } else if manifest
        .get("package")
        .and_then(|p| p.get("autolib"))
        .and_then(toml::Value::as_bool)
        != Some(false)
        && regular_file(dir, Path::new("src/lib.rs"))
    {
        return true;
    }
    for section in ["bin", "example", "test", "bench"] {
        for target in manifest
            .get(section)
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_table)
        {
            if target
                .get("path")
                .and_then(toml::Value::as_str)
                .is_some_and(|path| target_file(dir, path))
            {
                return true;
            }
        }
    }
    manifest
        .get("package")
        .and_then(|p| p.get("autobins"))
        .and_then(toml::Value::as_bool)
        != Some(false)
        && auto_bins(dir)
}

/// Whether a checkout holds a manifest of package `name` and a regular source file for
/// one of its targets, at most six directories down.
fn has_package(dir: &OwnedFd, name: &str) -> bool {
    let mut todo = vec![(rustix::io::dup(dir).map_err(std::io::Error::from), 0usize)];
    let mut seen = 0usize;
    while let Some((d, depth)) = todo.pop() {
        let Ok(d) = d else { continue };
        let Ok(entries) = at::list(&d) else { continue };
        for (n, kind) in entries {
            seen += 1;
            if seen > at::ENTRIES {
                return false;
            }
            let file = n.as_bytes();
            if kind == FileType::Directory && depth < 6 && file != b".git" && file != b"target" {
                let sub = at::open_dir(&d, Path::new(std::ffi::OsStr::from_bytes(file)));
                todo.push((sub, depth + 1));
            } else if kind == FileType::RegularFile && file == b"Cargo.toml" {
                let usable = at::read(&d, &n, SMALL_BYTES)
                    .and_then(|b| String::from_utf8(b).ok())
                    .and_then(|t| t.parse::<toml::Table>().ok())
                    .is_some_and(|manifest| {
                        manifest
                            .get("package")
                            .and_then(|p| p.get("name"))
                            .and_then(toml::Value::as_str)
                            == Some(name)
                            && usable_manifest(&d, &manifest)
                    });
                if usable {
                    return true;
                }
            }
        }
    }
    false
}

/// Check every registry and git package of `lock` (a `Cargo.lock`'s text) against
/// `cargo_home`: a registry package needs its `.crate` with the locked checksum; a git
/// package a finished checkout (`.cargo-ok`) at its locked commit holding its manifest.
/// Path packages need nothing. A name, version or revision that could not be a
/// registry's is an error. `cargo_home`'s parent must be the supervisor's (the fetch
/// cache's root): the home itself is opened without following a link.
pub fn cargo_gaps(cargo_home: &Path, lock: &str) -> Result<CargoGaps, String> {
    let doc: toml::Table = lock
        .parse()
        .map_err(|e: toml::de::Error| format!("Cargo.lock: {}", e.message()))?;
    let packages = match doc.get("package") {
        None => return Ok(CargoGaps::default()),
        Some(toml::Value::Array(a)) => a,
        Some(_) => return Err("Cargo.lock: `package` is not an array".into()),
    };
    // Validate every package before anything is opened.
    let mut wanted = Vec::new();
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
        // The fetch profile reaches only 443: every source is HTTPS (r5, invariants B).
        let https = ["registry+https://", "sparse+https://", "git+https://"]
            .iter()
            .any(|t| source.starts_with(t));
        if !https {
            return Err("Cargo.lock: a source that is not HTTPS (registry, sparse or git)".into());
        }
        if let Some((_, rev)) = source.strip_prefix("git+").and_then(|s| s.rsplit_once('#'))
            && (rev.len() != 40 || !rev.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err("Cargo.lock: a git revision that is not a commit id".into());
        }
        let registries = (source.starts_with("registry+") || source.starts_with("sparse+"))
            .then(|| registry_cache_names(source))
            .transpose()?;
        wanted.push((name, version, source, field("checksum"), registries));
    }
    let home = at::open_pinned(cargo_home).ok();
    let checkouts: Vec<(String, OwnedFd)> = home
        .as_ref()
        .map(|h| {
            let Ok(top) = at::open_dir(h, Path::new("git/checkouts")) else {
                return Vec::new();
            };
            let mut out = Vec::new();
            for (n, t) in at::list(&top).unwrap_or_default() {
                if t != FileType::Directory {
                    continue;
                }
                let Ok(repo) =
                    at::open_dir(&top, Path::new(std::ffi::OsStr::from_bytes(n.as_bytes())))
                else {
                    continue;
                };
                for (short, t) in at::list(&repo).unwrap_or_default() {
                    if t != FileType::Directory {
                        continue;
                    }
                    let short_s = String::from_utf8_lossy(short.as_bytes()).into_owned();
                    if let Ok(d) = at::open_dir(
                        &repo,
                        Path::new(std::ffi::OsStr::from_bytes(short.as_bytes())),
                    ) {
                        out.push((short_s, d));
                    }
                }
            }
            out
        })
        .unwrap_or_default();
    let mut gaps = CargoGaps::default();
    for (name, version, source, checksum, registries) in wanted {
        let label = format!("{name} {version}");
        if let Some(registries) = registries {
            let file_name = format!("{name}-{version}.crate");
            let file = CString::new(file_name.as_str()).expect("validated");
            let mut bad_paths = Vec::new();
            let good = registries.iter().any(|registry| {
                let Some(home) = home.as_ref() else {
                    return false;
                };
                let reg_rel = Path::new("registry/cache").join(registry);
                let Ok(r) = at::open_dir(home, &reg_rel) else {
                    return false;
                };
                let ok = match checksum {
                    // An old lockfile without checksums: presence is all there is to check.
                    None => at::open_file(&r, &file).is_some(),
                    Some(want) => at::sha256(&r, &file, ARCHIVE_BYTES)
                        .is_some_and(|h| h.eq_ignore_ascii_case(want)),
                };
                if !ok
                    && let Ok(st) =
                        rustix::fs::statat(&r, &file, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
                    && FileType::from_raw_mode(st.st_mode) != FileType::Directory
                {
                    bad_paths.push(reg_rel.join(&file_name));
                }
                ok
            });
            if !good {
                gaps.missing.push(label);
                gaps.corrupt.extend(bad_paths);
            }
        } else if let Some((_, rev)) = source.strip_prefix("git+").and_then(|s| s.rsplit_once('#'))
        {
            let checked_out = checkouts.iter().any(|(short, d)| {
                short.len() >= 7
                    && rev.starts_with(short.as_str())
                    && at::open_file(d, c".cargo-ok").is_some()
                    && checkout_head(d).is_some_and(|h| h.eq_ignore_ascii_case(rev))
                    && has_commit(d, rev)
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
    use std::path::PathBuf;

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
        fs::create_dir_all(d.join(".git/objects").join(&rev[..2])).unwrap();
        fs::write(d.join(".cargo-ok"), "").unwrap();
        fs::write(d.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(d.join(".git/refs/heads/main"), format!("{rev}\n")).unwrap();
        fs::write(
            d.join(".git/objects").join(&rev[..2]).join(&rev[2..]),
            b"commit object",
        )
        .unwrap();
        fs::create_dir_all(d.join("gitdep/src")).unwrap();
        fs::write(
            d.join("gitdep/Cargo.toml"),
            "[package]\nname = \"gitdep\"\nversion = \"0.2.0\"\n",
        )
        .unwrap();
        fs::write(d.join("gitdep/src/lib.rs"), "").unwrap();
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
        assert_eq!(gaps.corrupt, [PathBuf::from(REG).join("itoa-1.0.19.crate")]);
        // Nothing is removed: the tampered copy is just not counted.
        assert_eq!(
            fs::read(reg.join("itoa-1.0.19.crate")).unwrap(),
            b"tampered"
        );
    }

    /// hgl-ai#573: even the locked bytes in another registry do not count. The locked
    /// registry's archive does, and the other registry is left alone.
    #[test]
    fn an_archive_only_in_another_registry_is_a_gap() {
        let home = tempfile::tempdir().unwrap();
        let ours = home.path().join(REG);
        let other = home
            .path()
            .join("registry/cache/mirror.example-0123456789abcdef");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("itoa-1.0.19.crate"), ITOA).unwrap();
        checkout(home.path(), REV);
        assert_eq!(
            cargo_gaps(home.path(), &lock(&checksum())).unwrap().missing,
            ["itoa 1.0.19"]
        );
        fs::create_dir_all(&ours).unwrap();
        fs::write(ours.join("itoa-1.0.19.crate"), ITOA).unwrap();
        assert!(
            cargo_gaps(home.path(), &lock(&checksum()))
                .unwrap()
                .is_empty()
        );
        assert_eq!(fs::read(other.join("itoa-1.0.19.crate")).unwrap(), ITOA);
        // Only the locked registry's damaged archive is reported; the other registry is
        // never named.
        fs::remove_file(ours.join("itoa-1.0.19.crate")).unwrap();
        fs::write(other.join("itoa-1.0.19.crate"), b"tampered").unwrap();
        assert!(
            cargo_gaps(home.path(), &lock(&checksum()))
                .unwrap()
                .corrupt
                .is_empty()
        );
    }

    #[test]
    fn registry_cache_names_match_cargo() {
        assert_eq!(
            registry_cache_name("registry+https://github.com/rust-lang/crates.io-index").unwrap(),
            "github.com-25cdd57fae9f0462"
        );
        assert_eq!(
            registry_cache_name("sparse+https://index.crates.io/").unwrap(),
            "index.crates.io-1949cf8c6b5b557f"
        );
        assert_eq!(
            registry_cache_name("sparse+https://my-crates.io").unwrap(),
            "my-crates.io-327cfdbd92dd81e1"
        );
    }

    /// hgl-ai#573: a HEAD and package name are not enough. The locked commit object and
    /// a regular target source must be present. Packed objects and explicit targets count.
    #[test]
    fn a_checkout_needs_the_locked_commit_and_a_target() {
        let home = tempfile::tempdir().unwrap();
        let reg = home.path().join(REG);
        fs::create_dir_all(&reg).unwrap();
        fs::write(reg.join("itoa-1.0.19.crate"), ITOA).unwrap();
        let d = checkout(home.path(), REV);
        let object = d.join(".git/objects").join(&REV[..2]).join(&REV[2..]);
        fs::remove_file(&object).unwrap();
        assert_eq!(
            cargo_gaps(home.path(), &lock(&checksum())).unwrap().missing,
            ["gitdep 0.2.0"]
        );
        fs::write(&object, b"commit object").unwrap();
        assert!(
            cargo_gaps(home.path(), &lock(&checksum()))
                .unwrap()
                .is_empty()
        );

        fs::remove_file(d.join("gitdep/src/lib.rs")).unwrap();
        assert_eq!(
            cargo_gaps(home.path(), &lock(&checksum())).unwrap().missing,
            ["gitdep 0.2.0"]
        );
        fs::write(d.join("gitdep/tool.rs"), "").unwrap();
        fs::write(
            d.join("gitdep/Cargo.toml"),
            "[package]\nname = \"gitdep\"\nversion = \"0.2.0\"\n[[bin]]\nname = \"gitdep\"\npath = \"tool.rs\"\n",
        )
        .unwrap();
        assert!(
            cargo_gaps(home.path(), &lock(&checksum()))
                .unwrap()
                .is_empty()
        );

        let pack = d.join(".git/objects/pack");
        fs::create_dir_all(&pack).unwrap();
        let mut index = b"\xfftOc\x00\x00\x00\x02".to_vec();
        for fanout in 0..256u32 {
            index.extend_from_slice(
                &u32::from(fanout >= u32::from(REV.as_bytes()[0])).to_be_bytes(),
            );
        }
        index.extend_from_slice(&hex::decode(REV).unwrap());
        index.extend_from_slice(&[0; 4 + 4 + 20 + 20]);
        fs::write(pack.join("pack-test.idx"), index).unwrap();
        fs::write(pack.join("pack-test.pack"), b"pack").unwrap();
        fs::remove_file(&object).unwrap();
        assert!(
            cargo_gaps(home.path(), &lock(&checksum()))
                .unwrap()
                .is_empty()
        );

        fs::remove_file(d.join("gitdep/tool.rs")).unwrap();
        fs::write(home.path().join("outside.rs"), "").unwrap();
        std::os::unix::fs::symlink(home.path().join("outside.rs"), d.join("gitdep/tool.rs"))
            .unwrap();
        assert_eq!(
            cargo_gaps(home.path(), &lock(&checksum())).unwrap().missing,
            ["gitdep 0.2.0"]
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

    /// hgl-ai#559 A4: a linked registry directory or archive is not read, and a FIFO
    /// in the home does not hang the check.
    #[test]
    fn links_and_fifos_in_the_registry_are_not_read() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(elsewhere.path().join("itoa-1.0.19.crate"), ITOA).unwrap();
        fs::create_dir_all(home.path().join("registry/cache")).unwrap();
        checkout(home.path(), REV);
        std::os::unix::fs::symlink(elsewhere.path(), home.path().join(REG)).unwrap();
        let gaps = cargo_gaps(home.path(), &lock(&checksum())).unwrap();
        assert_eq!(gaps.missing, ["itoa 1.0.19"]);
        fs::remove_file(home.path().join(REG)).unwrap();
        fs::create_dir_all(home.path().join(REG)).unwrap();
        std::os::unix::fs::symlink(
            elsewhere.path().join("itoa-1.0.19.crate"),
            home.path().join(REG).join("itoa-1.0.19.crate"),
        )
        .unwrap();
        assert_eq!(
            cargo_gaps(home.path(), &lock(&checksum())).unwrap().missing,
            ["itoa 1.0.19"]
        );
        fs::remove_file(home.path().join(REG).join("itoa-1.0.19.crate")).unwrap();
        let fifo = std::ffi::CString::new(
            home.path()
                .join(REG)
                .join("itoa-1.0.19.crate")
                .as_os_str()
                .as_encoded_bytes(),
        )
        .unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(
            cargo_gaps(home.path(), &lock(&checksum())).unwrap().missing,
            ["itoa 1.0.19"]
        );
        // A Cargo home that is itself a link is not read at all.
        let linked = home
            .path()
            .parent()
            .unwrap()
            .join(format!("linked-home-{}", std::process::id()));
        std::os::unix::fs::symlink(home.path(), &linked).unwrap();
        assert_eq!(
            cargo_gaps(&linked, &lock(&checksum()))
                .unwrap()
                .missing
                .len(),
            2
        );
        fs::remove_file(&linked).unwrap();
    }

    /// hgl-ai#559 r5 (6124071168) 4: the fetch reaches only 443, so every Cargo source
    /// is HTTPS; anything else is refused before a fetch is scheduled.
    #[test]
    fn a_source_that_is_not_https_is_an_error() {
        let home = tempfile::tempdir().unwrap();
        for source in [
            "registry+http://registry.example/index",
            "sparse+http://index.example/",
            "git+http://example.invalid/g#0123456789abcdef0123456789abcdef01234567",
            "git+ssh://git@example.invalid/g#0123456789abcdef0123456789abcdef01234567",
            "registry+file:///srv/registry",
        ] {
            let l =
                format!("[[package]]\nname = \"x\"\nversion = \"1.0.0\"\nsource = \"{source}\"\n");
            assert_eq!(
                cargo_gaps(home.path(), &l).unwrap_err(),
                "Cargo.lock: a source that is not HTTPS (registry, sparse or git)",
                "{source}"
            );
        }
        assert!(cargo_gaps(home.path(), &lock(&checksum())).is_ok());
    }

    #[test]
    fn a_lockfile_that_is_not_toml_is_an_error() {
        let home = tempfile::tempdir().unwrap();
        assert!(cargo_gaps(home.path(), "[[package]\nname=").is_err());
        assert!(cargo_gaps(home.path(), "version = 4\n").unwrap().is_empty());
    }
}
