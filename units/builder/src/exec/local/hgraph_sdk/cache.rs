//! The daemon owns markers. Installers only write into a private stage,
//! except for the configured dependency prefix during its first installation.
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use super::{Cancel, Local, Wait, read_file, release};
use crate::exec::HgraphInventory;
use crate::lock::FileLock;

const MARKER: &str = ".hgl-ai-complete";
const MIGRATED: &str = ".hgl-ai-migrated";
const PREFIX: &str = "hgraph-sdk-";
/// What an install put into its SDK: each file's path and size. An SDK of before this list
/// has none, and is served unchecked.
const FILES: &str = ".hgl-ai-files";
const FILES_LIMIT: u64 = 64 << 20;

fn mark(dir: &Path, value: &str) -> io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(value.as_bytes())?;
    file.persist(dir.join(MARKER))?;
    Ok(())
}

fn marked(dir: &Path, value: &str) -> bool {
    read_file(&dir.join(MARKER), 4096).is_ok_and(|s| s == value)
}

/// The size of each file and link below `dir`, by its path there. No link is followed. A
/// path that is not UTF-8 is an error: the list could not name it.
fn sizes(dir: &Path) -> io::Result<BTreeMap<String, u64>> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(next) = dirs.pop() {
        for entry in next.read_dir()? {
            let path = entry?.path();
            let meta = path.symlink_metadata()?;
            if meta.is_dir() {
                dirs.push(path);
            } else {
                let name = path.strip_prefix(dir).ok().and_then(Path::to_str);
                let name = name
                    .ok_or_else(|| io::Error::other(format!("the path {path:?} is not UTF-8")))?;
                found.insert(name.to_owned(), meta.len());
            }
        }
    }
    Ok(found)
}

/// Write the list of `dir`, which a check must be able to read again: at most `limit` bytes.
fn write_list(dir: &Path, limit: u64) -> io::Result<()> {
    let list = serde_json::to_vec(&sizes(dir)?)?;
    if list.len() as u64 > limit {
        return Err(io::Error::other("too many files"));
    }
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&list)?;
    file.persist(dir.join(FILES))?;
    Ok(())
}

/// How the SDK in `dir` differs from the list of its install.
fn damage(dir: &Path) -> Option<String> {
    let list = match read_file(&dir.join(FILES), FILES_LIMIT) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        list => list.and_then(|text| {
            serde_json::from_str::<BTreeMap<String, u64>>(&text).map_err(io::Error::from)
        }),
    };
    let list = match list {
        Ok(list) => list,
        Err(e) => return Some(format!("its file list: {e}")),
    };
    list.iter()
        .find_map(|(name, size)| match dir.join(name).symlink_metadata() {
            Ok(meta) if !meta.is_dir() && meta.len() == *size => None,
            Ok(meta) => Some(format!("{name} has {} bytes, not {size}", meta.len())),
            Err(e) => Some(format!("{name}: {e}")),
        })
}

/// Which directory is at `dir` now: another install puts another one there.
fn identity(dir: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    dir.symlink_metadata().ok().map(|m| (m.dev(), m.ino()))
}

fn absent(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn real_dir(dir: &Path) -> bool {
    dir.symlink_metadata().is_ok_and(|m| m.is_dir())
        && dir.canonicalize().is_ok_and(|resolved| resolved == dir)
}

// Resolve OS aliases in the existing ancestors, preserving missing components
// for first use. Never follow the final component of a configured prefix.
fn existing_ancestor(path: &Path) -> io::Result<&Path> {
    for ancestor in path.ancestors() {
        match ancestor.symlink_metadata() {
            Ok(_) => return Ok(ancestor),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("missing SDK parent"))
}

fn prefix(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return None;
    }
    let parent = existing_ancestor(path.parent()?).ok()?;
    Some(
        parent
            .canonicalize()
            .ok()?
            .join(path.strip_prefix(parent).ok()?),
    )
}

fn writable_dir_or_missing(path: &Path) -> io::Result<bool> {
    use rustix::fs::{Access, access};
    let dir = existing_ancestor(path)?;
    if !real_dir(dir) {
        return Err(io::Error::other("invalid SDK directory"));
    }
    access(dir, Access::EXEC_OK)?;
    match access(dir, Access::WRITE_OK) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::ACCESS | rustix::io::Errno::ROFS | rustix::io::Errno::PERM) => {
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

fn stamp(dir: &Path, tag: &str, deps: &Path) -> Option<String> {
    if !real_dir(dir) {
        return None;
    }
    let text = read_file(&dir.join("hgl-sdk.txt"), 4096).ok()?;
    let mut fields = BTreeMap::new();
    for line in text.lines() {
        let (k, v) = line.split_once('=')?;
        if fields.insert(k, v).is_some() {
            return None;
        }
    }
    let commit = *fields.get("commit")?;
    (fields.get("tag") == Some(&tag)
        && fields.get("arrow") == Some(&"off")
        && fields.get("dependencies") == Some(&deps.to_str()?)
        && !fields.contains_key("build-type")
        && !fields.contains_key("install-rpath")
        && crate::check_head(commit).is_ok())
    .then(|| commit.to_owned())
}

fn entries(root: &Path, prefix: &'static str) -> io::Result<impl Iterator<Item = String>> {
    Ok(root.read_dir()?.flatten().filter_map(move |e| {
        let name = e.file_name();
        let tag = name.to_str()?.strip_prefix(prefix)?;
        release(tag).then(|| tag.to_string())
    }))
}

/// What this process knows of the installations beside their markers.
#[derive(Clone, Default)]
pub struct Adoption {
    /// In-memory counterparts of the first-start markers for a read-only installation.
    legacy: Arc<OnceLock<Legacy>>,
    /// The SDKs that a check found damaged, each with its directory's identity.
    damaged: Arc<Mutex<BTreeMap<PathBuf, (u64, u64)>>>,
}

struct Legacy {
    root: PathBuf,
    deps: PathBuf,
    commits: BTreeMap<String, String>,
}

pub struct Cache {
    pub root: PathBuf,
    pub deps: PathBuf,
    adoption: Adoption,
}

enum Dependencies {
    Ready,
    Missing,
    Recover,
    Preserve,
}

impl Cache {
    pub fn configured(local: &Local) -> Option<Self> {
        let resolve = |name: &str| prefix(&crate::config::expand(local.sdk.get(name)?).ok()?);
        Some(Self {
            root: resolve("hgraph-sdks")?,
            deps: resolve("hgraph-deps")?,
            adoption: local.sdk_adoption.clone(),
        })
    }

    pub fn sdk(&self, tag: &str) -> PathBuf {
        self.root.join(format!("{PREFIX}{tag}"))
    }

    fn lock(&self, tag: &str) -> PathBuf {
        self.root.join(format!(".{PREFIX}{tag}.lock"))
    }

    fn stage_root(&self) -> io::Result<PathBuf> {
        let name = self
            .root
            .file_name()
            .ok_or_else(|| io::Error::other("no SDK root name"))?;
        Ok(self
            .root
            .with_file_name(format!(".{}.hgl-ai-staging", name.to_string_lossy())))
    }

    pub fn deps_ready(&self) -> bool {
        real_dir(&self.deps) && marked(&self.deps, &self.deps.to_string_lossy())
    }

    // The probe reads a snapshot. The writer repeats this decision under
    // the dependency lock before touching an unmarked prefix.
    fn dependencies(
        &self,
        record: impl FnOnce() -> io::Result<String>,
    ) -> io::Result<Dependencies> {
        if self.deps_ready() {
            return Ok(Dependencies::Ready);
        }
        match self.deps.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Dependencies::Missing),
            Err(e) => return Err(e),
            Ok(_) if real_dir(&self.deps) => (),
            _ => return Err(io::Error::other("invalid dependency prefix")),
        }
        if record()? == self.deps.to_string_lossy() {
            Ok(Dependencies::Recover)
        } else if self.deps.parent() == Some(&self.root) {
            Ok(Dependencies::Preserve)
        } else {
            Err(io::Error::other("unmarked external dependency prefix"))
        }
    }

    fn complete(&self, tag: &str) -> Option<String> {
        let dir = self.sdk(tag);
        let commit = stamp(&dir, tag, &self.deps)?;
        marked(&dir, &commit).then_some(commit)
    }

    /// Whether the installed SDK still has every file of its list. It reads the metadata
    /// of each, so only a start and a selection ask; a heartbeat uses what they found. One
    /// that is whole again is offered again.
    pub fn whole(&self, tag: &str) -> bool {
        let dir = self.sdk(tag);
        let at = identity(&dir);
        let why = damage(&dir);
        let damaged = self.adoption.damaged.lock();
        let mut damaged = damaged.unwrap_or_else(|e| e.into_inner());
        let Some(why) = why else {
            damaged.remove(&dir);
            return true;
        };
        tracing::warn!(tag, "the installed SDK is damaged: {why}");
        if let Some(at) = at {
            damaged.insert(dir, at);
        }
        false
    }

    fn known_damaged(&self, tag: &str) -> bool {
        let dir = self.sdk(tag);
        let damaged = self.adoption.damaged.lock();
        let damaged = damaged.unwrap_or_else(|e| e.into_inner());
        damaged
            .get(&dir)
            .is_some_and(|at| identity(&dir) == Some(*at))
    }

    pub fn inventory(&self) -> Option<BTreeMap<String, String>> {
        self.inspect().map(|sdk| sdk.commits)
    }

    pub fn inspect(&self) -> Option<HgraphInventory> {
        let can_provision = self.validate_layout().ok()?;
        if !can_provision && !self.existing_deps() {
            return None;
        }
        let commits = if !can_provision && self.unmanaged() {
            let adopted = self.adoption.legacy.get()?;
            if adopted.root != self.root || adopted.deps != self.deps {
                return None;
            }
            adopted
                .commits
                .iter()
                .filter(|(tag, _)| !self.known_damaged(tag))
                .filter(|(tag, sha)| self.legacy_stamp(tag).as_ref() == Some(*sha))
                .map(|(tag, sha)| (tag.clone(), sha.clone()))
                .collect()
        } else {
            self.managed_inventory()?
        };
        (can_provision || !commits.is_empty()).then_some(HgraphInventory {
            commits,
            can_provision,
        })
    }

    fn managed_inventory(&self) -> Option<BTreeMap<String, String>> {
        let deps = self
            .dependencies(|| match read_file(&self.lock("deps"), 4096) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
                result => result,
            })
            .ok()?;
        if !self.root.try_exists().ok()? || !matches!(deps, Dependencies::Ready) {
            return Some(BTreeMap::new());
        }
        Some(
            entries(&self.root, PREFIX)
                .ok()?
                .filter(|tag| !self.known_damaged(tag))
                .filter_map(|tag| self.complete(&tag).map(|commit| (tag, commit)))
                .collect(),
        )
    }

    // Never infer a successful install from a stamp after migration or an
    // interrupted writer. Even a dangling link counts as an existing record.
    fn unmanaged(&self) -> bool {
        absent(&self.root.join(MIGRATED))
            && absent(&self.lock("migration"))
            && absent(&self.lock("deps"))
            && absent(&self.deps.join(MARKER))
    }

    fn legacy_stamp(&self, tag: &str) -> Option<String> {
        let dir = self.sdk(tag);
        let sha = stamp(&dir, tag, &self.deps)?;
        (absent(&dir.join(MARKER)) && absent(&self.lock(tag))).then_some(sha)
    }

    /// Adopt what is installed, and look once for damage in it.
    pub fn startup(&self) -> io::Result<()> {
        let adopted = self.adopt();
        for tag in entries(&self.root, PREFIX).into_iter().flatten() {
            self.whole(&tag);
        }
        adopted
    }

    /// Only the startup migration may adopt existing stamps. Never adopt a
    /// later install that died between writing its stamp and publication.
    fn adopt(&self) -> io::Result<()> {
        if !self.validate_layout()? {
            if self.unmanaged() && self.existing_deps() {
                let commits: BTreeMap<_, _> = entries(&self.root, PREFIX)?
                    .filter_map(|tag| self.legacy_stamp(&tag).map(|sha| (tag, sha)))
                    .collect();
                if !commits.is_empty() {
                    let _ = self.adoption.legacy.set(Legacy {
                        root: self.root.clone(),
                        deps: self.deps.clone(),
                        commits,
                    });
                }
            }
            tracing::warn!(
                "SDK cache is read-only, provisioning disabled. Only complete installed tags can be served"
            );
            return Ok(());
        }
        self.prepare()?;
        let Some(_guard) = FileLock::try_lock(&self.lock("migration"))? else {
            return Ok(());
        };
        let migrated = self.root.join(MIGRATED);
        if !migrated.try_exists()? {
            let Some(deps) = FileLock::try_lock(&self.lock("deps"))? else {
                return Ok(());
            };
            if deps.read(4096)?.is_empty() && self.existing_deps() {
                mark(&self.deps, &self.deps.to_string_lossy())?;
                for tag in entries(&self.root, PREFIX)? {
                    let dir = self.sdk(&tag);
                    if let Some(commit) = stamp(&dir, &tag, &self.deps) {
                        mark(&dir, &commit)?;
                    }
                }
            }
            fs::File::create_new(migrated)?;
        }
        let staging = self.stage_root()?;
        for tag in entries(&staging, ".provision-")? {
            if let Some(_lock) = FileLock::try_lock(&self.lock(&tag))? {
                clean(&staging.join(format!(".provision-{tag}")))?;
            }
        }
        Ok(())
    }

    fn existing_deps(&self) -> bool {
        real_dir(&self.deps)
            && ["bin/cmake", "bin/ninja"]
                .iter()
                .all(|p| self.deps.join(p).is_file())
    }

    fn set_aside(&self, path: &Path) -> Result<(), String> {
        let staging = self.stage_root().map_err(|e| e.to_string())?;
        let backup = tempfile::Builder::new()
            .prefix("incomplete-")
            .tempdir_in(staging)
            .map_err(|e| e.to_string())?;
        fs::rename(
            path,
            backup
                .path()
                .join(path.file_name().ok_or("missing prefix name")?),
        )
        .map_err(|e| {
            use std::os::unix::fs::MetadataExt as _;
            let owner = path.symlink_metadata();
            let owner = owner.map_or("an unknown owner".into(), |m| format!("uid {}", m.uid()));
            // The name too: a path in a home is masked in a published reason.
            let name = path.file_name().unwrap_or_default().display();
            format!(
                "cannot set the incomplete prefix {name} aside: {e}. It belongs to {owner}: \
                 move it away, or give the builder's account the right to move it ({})",
                path.display()
            )
        })?;
        let _ = backup.keep();
        Ok(())
    }

    // Shared by the read-only probe and the writer. A missing prefix is
    // provisionable only when its closest existing ancestor is usable.
    pub(super) fn validate_layout(&self) -> io::Result<bool> {
        let staging = self.stage_root()?;
        if self.root.starts_with(&self.deps)
            || staging.starts_with(&self.deps)
            || self.deps.starts_with(&staging)
            || self
                .deps
                .strip_prefix(&self.root)
                .ok()
                .and_then(|p| p.iter().next())
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(PREFIX))
        {
            return Err(io::Error::other("invalid or overlapping SDK directories"));
        }
        let root = writable_dir_or_missing(&self.root)?;
        // Readers never enter the writer's private staging sibling. Reject
        // links and invalid layouts as before, but a denied search only
        // prevents writes.
        let stage = match writable_dir_or_missing(&staging) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => false,
            result => result?,
        };
        let deps = writable_dir_or_missing(&self.deps)?;
        // A live permission change must not let a writer set aside dependencies
        // adopted in memory. The next daemon start can migrate them on disk.
        Ok(root && stage && deps && (self.adoption.legacy.get().is_none() || self.deps_ready()))
    }

    fn require_writable(&self) -> io::Result<()> {
        if !self.validate_layout()? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "SDK cache is read-only, provisioning disabled",
            ));
        }
        Ok(())
    }

    fn prepare(&self) -> io::Result<()> {
        self.require_writable()?;
        fs::create_dir_all(&self.root)?;
        fs::create_dir_all(self.stage_root()?)?;
        self.require_writable()?;
        Ok(())
    }

    /// The dependency lock serializes only first creation. Once marked the
    /// prefix is read-only to every installer.
    pub fn install(
        &self,
        tag: &str,
        cancel: &Cancel,
        build: impl FnOnce(&Path, bool, &Wait) -> Result<String, String>,
    ) -> Result<(), String> {
        self.install_with_cleanup(tag, cancel, build, clean, |lock| lock.rewrite(&[]))
    }

    fn install_with_cleanup(
        &self,
        tag: &str,
        cancel: &Cancel,
        build: impl FnOnce(&Path, bool, &Wait) -> Result<String, String>,
        remove_deps: impl FnOnce(&Path) -> io::Result<()>,
        clear_record: impl FnOnce(&FileLock) -> io::Result<()>,
    ) -> Result<(), String> {
        self.prepare().map_err(|e| e.to_string())?;
        let wait = Wait::new(cancel);
        let _lock = wait.lock(&self.lock(tag))?;
        let stage = self
            .stage_root()
            .map_err(|e| e.to_string())?
            .join(format!(".provision-{tag}"));
        clean(&stage).map_err(|e| e.to_string())?;
        if self.deps_ready() && self.complete(tag).is_some() && self.whole(tag) {
            return Ok(());
        }
        let writer = if self.deps_ready() {
            None
        } else {
            let lock = wait.lock(&self.lock("deps"))?;
            let deps = self
                .dependencies(|| lock.read(4096))
                .map_err(|e| e.to_string())?;
            (!matches!(deps, Dependencies::Ready)).then_some((lock, deps))
        };
        let dest = self.sdk(tag);
        if dest.symlink_metadata().is_ok() {
            if !real_dir(&dest) || self.deps.starts_with(&dest) {
                return Err(format!("invalid SDK destination for {tag}"));
            }
            self.set_aside(&dest)?;
        }
        if let Some((lock, deps)) = &writer {
            let parent = self.deps.parent().ok_or("missing dependency parent")?;
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            if !real_dir(parent) {
                return Err("invalid dependency parent".into());
            }
            // Only discard a prefix we recorded as absent before launching a
            // previous writer. Never remove an unknown configured directory.
            let path = self.deps.to_string_lossy();
            if matches!(deps, Dependencies::Recover) {
                clean(&self.deps).map_err(|e| e.to_string())?;
            } else if matches!(deps, Dependencies::Preserve) {
                // A partial pre-migration prefix in our SDK directory. Keep
                // the old contents, and let the installer create a fresh one.
                self.set_aside(&self.deps)?;
            }
            match self.deps.symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                _ => return Err("unmarked or invalid dependency prefix".into()),
            }
            lock.rewrite(path.as_bytes()).map_err(|e| e.to_string())?;
        }
        let create = writer.is_some();
        fs::create_dir(&stage).map_err(|e| e.to_string())?;
        let result = (|| {
            let commit = build(&stage, create, &wait)?;
            if cancel.is_cancelled() {
                return Err("stopped".into());
            }
            let sdk = stage.join("sdk");
            if stamp(&sdk, tag, &self.deps).as_ref() != Some(&commit) {
                return Err(format!(
                    "{tag}: hgl-sdk.txt disagrees with tag, commit, arrow or dependencies"
                ));
            }
            if create {
                if !self.existing_deps() {
                    return Err("missing dependency tools".into());
                }
                mark(&self.deps, &self.deps.to_string_lossy()).map_err(|e| e.to_string())?;
            }
            write_list(&sdk, FILES_LIMIT)
                .map_err(|e| format!("listing the files of SDK {tag}: {e}"))?;
            mark(&sdk, &commit).map_err(|e| e.to_string())?;
            fs::rename(sdk, &dest).map_err(|e| format!("publishing SDK {tag}: {e}"))?;
            if !self.deps_ready() || self.complete(tag).as_ref() != Some(&commit) {
                return Err("published SDK is unmarked or outside its root".into());
            }
            Ok(())
        })();
        let stage_cleanup = clean(&stage);
        let writer_cleanup = writer.map_or(Ok(()), |(lock, _)| {
            // Keep the recovery record until the unmarked prefix is gone.
            if !self.deps_ready() {
                remove_deps(&self.deps).map_err(|e| ("removing SDK dependencies", e))?;
            }
            clear_record(&lock).map_err(|e| ("clearing the SDK recovery record", e))
        });
        if matches!(&result, Err(why) if why == crate::build::HOST_OOM) {
            if let Err((action, e)) = writer_cleanup {
                tracing::warn!(tag, "{action} after host OOM: {e}");
            }
            if let Err(e) = stage_cleanup {
                tracing::warn!(tag, "removing SDK staging directory after host OOM: {e}");
            }
            return result;
        }
        writer_cleanup.map_err(|(_, e)| e.to_string())?;
        result.and_then(|_| stage_cleanup.map_err(|e| e.to_string()))
    }
}

fn clean(path: &Path) -> io::Result<()> {
    super::super::remove_dir(path).map_err(|e| io::Error::other(format!("{e:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::Executor;
    use std::os::unix::fs::symlink;

    const TAG: &str = "1.2.3";
    const SHA: &str = "abcdef0123456789abcdef0123456789abcdef01";

    fn fixture() -> (tempfile::TempDir, Cache) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("sdk");
        (
            tmp,
            Cache {
                deps: root.join("deps"),
                root,
                adoption: Default::default(),
            },
        )
    }
    fn tools(cache: &Cache) {
        fs::create_dir_all(cache.deps.join("bin")).unwrap();
        for name in ["bin/cmake", "bin/ninja"] {
            fs::write(cache.deps.join(name), "").unwrap();
        }
    }
    fn write(cache: &Cache, dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("hgl-sdk.txt"),
            format!(
                "tag={TAG}\ncommit={SHA}\narrow=off\ndependencies={}\n",
                cache.deps.display()
            ),
        )
        .unwrap();
    }

    #[test]
    fn resource_grants_and_commits_follow_the_same_verified_tags() {
        let (tmp, c) = fixture();
        tools(&c);
        write(&c, &c.sdk(TAG));
        let local = Local::new(
            tmp.path().into(),
            [
                ("hgraph-sdks".into(), c.root.display().to_string()),
                ("hgraph-deps".into(), c.deps.display().to_string()),
            ]
            .into(),
            Default::default(),
        );
        Cache::configured(&local).unwrap().startup().unwrap();
        fs::create_dir(c.sdk("9.9.9")).unwrap();
        let inputs = local.resource_sdks().unwrap();
        assert_eq!(inputs.commits, local.hgraph_inventory());
        assert_eq!(inputs.commits.as_ref().unwrap()[TAG], SHA);
        assert_eq!(inputs.readable, [c.deps.clone(), c.sdk(TAG)]);
        assert_eq!(inputs.prefixes["hgraph-sdks"], c.root.display().to_string());
        assert_eq!(inputs.prefixes["hgraph-deps"], c.deps.display().to_string());

        // A replacement at the same prefix and tag must change the key.
        let file = c.sdk(TAG).join("hgl-sdk.txt");
        let changed = "f".repeat(40);
        let stamp = fs::read_to_string(&file).unwrap().replace(SHA, &changed);
        fs::write(file, stamp).unwrap();
        let unverified = local.resource_sdks().unwrap();
        assert_eq!(unverified.readable, std::slice::from_ref(&c.deps));
        mark(&c.sdk(TAG), &changed).unwrap();
        let next = local.resource_sdks().unwrap();
        assert_eq!(inputs.readable, next.readable);
        assert_ne!(
            serde_json::to_vec(&inputs).unwrap(),
            serde_json::to_vec(&next).unwrap()
        );
    }

    #[test]
    fn probes_allow_aliased_parents_but_never_linked_prefixes() {
        let (tmp, c) = fixture();
        let alias = tmp.path().join("alias");
        let parent = c.root.parent().unwrap();
        symlink(parent, &alias).unwrap();
        let local = Local::new(
            tmp.path().into(),
            [
                (
                    "hgraph-sdks".into(),
                    alias.join("sdk").display().to_string(),
                ),
                (
                    "hgraph-deps".into(),
                    alias.join("sdk/deps").display().to_string(),
                ),
            ]
            .into(),
            Default::default(),
        );
        let resolved = Cache::configured(&local).unwrap();
        assert_eq!(resolved.root, c.root);
        assert_eq!(resolved.deps, c.deps);
        assert_eq!(local.sdk("hgraph-sdks").as_deref(), c.root.to_str());
        assert_eq!(local.sdk("hgraph-deps").as_deref(), c.deps.to_str());
        assert_eq!(local.hgraph_inventory(), Some(BTreeMap::new()));
        assert!(!c.root.exists(), "a probe created the missing root");
        let outside = parent.join("outside");
        fs::create_dir(&outside).unwrap();
        for path in [&c.root, &c.stage_root().unwrap(), &c.deps] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            symlink(&outside, path).unwrap();
            assert!(local.hgraph_inventory().is_none());
            assert!(c.prepare().is_err());
            fs::remove_file(path).unwrap();
        }
        tools(&c);
        write(&c, &c.sdk(TAG));
        resolved.startup().unwrap();
        assert_eq!(local.hgraph_inventory().unwrap()[TAG], SHA);
    }

    #[test]
    fn cannot_offer_a_broken_or_overlapping_cache() {
        let (_tmp, mut c) = fixture();
        fs::write(&c.root, "file").unwrap();
        assert!(c.inventory().is_none());
        fs::remove_file(&c.root).unwrap();
        fs::create_dir(&c.root).unwrap();
        let original = fs::metadata(&c.root).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&c.root, readonly).unwrap();
        let inventory = c.inventory();
        fs::set_permissions(&c.root, original).unwrap();
        assert!(inventory.is_none());
        for path in [
            c.root.clone(),
            c.root.parent().unwrap().into(),
            c.stage_root().unwrap().join("deps"),
            c.sdk(TAG).join("deps"),
        ] {
            c.deps = path;
            assert!(c.inventory().is_none());
            assert!(c.prepare().is_err());
        }
    }

    #[test]
    fn private_staging_disables_provisioning_but_keeps_marked_tags() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, c) = fixture();
        tools(&c);
        write(&c, &c.sdk(TAG));
        c.startup().unwrap();
        let staging = c.stage_root().unwrap();
        let original = staging.metadata().unwrap().permissions();
        // Match the builder's access to another account's 0700 staging directory.
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o000)).unwrap();
        let startup = c.startup();
        let probe = c.inspect();
        let prepare = c.prepare();
        fs::set_permissions(&staging, original).unwrap();
        startup.unwrap();
        let probe = probe.unwrap();
        assert_eq!(probe.commits[TAG], SHA);
        assert!(!probe.can_provision);
        assert_eq!(prepare.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(c.inspect().unwrap().can_provision);
    }

    #[test]
    fn a_prefix_that_cannot_be_set_aside_is_told_with_its_owner_and_the_way_out() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let (_tmp, c) = fixture();
        c.startup().unwrap();
        let sdk = c.sdk(TAG);
        write(&c, &sdk); // stamp without the builder marker
        // A move to another directory writes the moved one, which another login's refuses.
        let set = |mode| fs::set_permissions(&sdk, fs::Permissions::from_mode(mode)).unwrap();
        set(0o555);
        let result = c.install(TAG, &Cancel::default(), |_, _, _| panic!("in the way"));
        set(0o755);
        let why = result.unwrap_err();
        let uid = sdk.metadata().unwrap().uid();
        let name = format!("the incomplete prefix {PREFIX}{TAG} aside: Permission denied");
        let owner = format!("It belongs to uid {uid}: move it away, or give the builder's");
        for part in [name, owner, sdk.display().to_string()] {
            assert!(why.contains(&part), "{part}: {why}");
        }
        assert!(sdk.join("hgl-sdk.txt").is_file());
    }

    #[test]
    fn read_only_startup_adopts_only_whole_legacy_stamps_and_rechecks_them() {
        let (tmp, c) = fixture();
        tools(&c);
        let sdk = c.sdk(TAG);
        write(&c, &sdk);
        let (local, ws) = step_fixture(&tmp, &c);
        let cache = Cache::configured(&local).unwrap();
        let original = c.deps.metadata().unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&c.deps, readonly).unwrap();
        assert!(local.hgraph_inventory().is_none());
        cache.startup().unwrap();
        assert!(cache.unmanaged() && !cache.stage_root().unwrap().exists());
        assert_eq!(local.hgraph_inventory().unwrap()[TAG], SHA);
        let mut grants = vec![];
        local
            .grant_step_paths(&ws, None, |path, write| {
                assert!(!write);
                grants.push(path.to_owned());
                Ok(())
            })
            .unwrap();
        assert_eq!(grants, [c.deps.clone(), sdk.clone()]);
        let recipe =
            crate::Recipe::parse("repo = 'demo'\n[[step]]\nname = 'sdk'\nrun = 'true'").unwrap();
        let select = |tag| {
            fs::write(tmp.path().join("HGRAPH_TAG"), tag).unwrap();
            let (opts, cancel) = (Default::default(), Cancel::default());
            local.provision_hgraph_sdk(&ws, &recipe, &opts, None, &cancel, &mut |_| ())
        };
        assert_eq!(select(TAG).unwrap(), Some((TAG.into(), SHA.into())));
        assert!(select("2.3.4").unwrap_err().contains("read-only"));
        // A copy of an SDK can have its list and no marker. A selection and a start check it.
        let library = sdk.join("libhgraph.a");
        fs::write(&library, "archive").unwrap();
        write_list(&sdk, FILES_LIMIT).unwrap();
        assert_eq!(select(TAG).unwrap(), Some((TAG.into(), SHA.into())));
        fs::remove_file(&library).unwrap();
        assert_eq!(local.hgraph_inventory().unwrap()[TAG], SHA);
        let refused = crate::request::missing_tag_reason(TAG);
        assert_eq!(select(TAG).unwrap_err(), refused);
        assert!(local.hgraph_inventory().is_none());
        let next = Cache {
            root: c.root.clone(),
            deps: c.deps.clone(),
            adoption: Default::default(),
        };
        next.startup().unwrap();
        assert!(next.inventory().is_none());
        fs::write(&library, "archive").unwrap();
        assert_eq!(select(TAG).unwrap(), Some((TAG.into(), SHA.into())));
        assert_eq!(local.hgraph_inventory().unwrap()[TAG], SHA);
        assert!(cache.prepare().is_err());
        let file = sdk.join("hgl-sdk.txt");
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replace(SHA, &"b".repeat(40))).unwrap();
        assert!(local.hgraph_inventory().is_none());
        fs::write(file, text).unwrap();
        fs::remove_file(c.deps.join("bin/ninja")).unwrap();
        assert!(local.hgraph_inventory().is_none());
        tools(&c);
        fs::set_permissions(&c.deps, original).unwrap();
        assert_eq!(select(TAG).unwrap(), Some((TAG.into(), SHA.into())));
        assert!(cache.prepare().is_err());
        fs::write(c.root.join(MIGRATED), "").unwrap();
        assert!(local.hgraph_inventory().is_none());
    }

    fn step_fixture(tmp: &tempfile::TempDir, c: &Cache) -> (Local, crate::exec::Workspace) {
        let local = Local::new(
            tmp.path().into(),
            [
                ("hgraph-sdks".into(), c.root.display().to_string()),
                ("hgraph-deps".into(), c.deps.display().to_string()),
            ]
            .into(),
            Default::default(),
        );
        let ws = crate::exec::Workspace {
            src: tmp.path().display().to_string(),
            build: String::new(),
            tmp: String::new(),
            job: Some(tmp.path().join("job").display().to_string()),
            clone: None,
            base_sha: None,
            slot: false,
        };
        (local, ws)
    }

    /// hgl-ai#7522: a compiler cache keys on the path of an unpacked source, so it may not
    /// depend on whether this build also made the SDK from that source.
    #[test]
    fn a_source_of_the_sdk_leaves_its_path_to_the_steps() {
        let (tmp, c) = fixture();
        tools(&c);
        write(&c, &c.sdk(TAG));
        c.startup().unwrap();
        fs::write(tmp.path().join("HGRAPH_TAG"), TAG).unwrap();
        let (local, mut ws) = step_fixture(&tmp, &c);
        ws.build = tmp.path().join("build").display().to_string();
        let digest = "a".repeat(64);
        let claim = |build: &str| {
            let base = Path::new(build).join("hgl-ai-sources");
            let claim = crate::exec::source::claim(&base, &digest, &Cancel::default()).unwrap();
            let mut source_ws = ws.clone();
            source_ws.build = build.into();
            local.keep_sources(&source_ws, vec![claim.hold], None);
            claim.dir
        };
        let other = tmp.path().join("other").display().to_string();
        let (of_sdk, of_other) = (claim(&ws.build), claim(&other));
        let recipe =
            crate::Recipe::parse("repo = 'demo'\n[[step]]\nname = 'sdk'\nrun = 'true'").unwrap();
        let (opts, cancel) = (Default::default(), Cancel::default());
        local
            .provision_hgraph_sdk(&ws, &recipe, &opts, None, &cancel, &mut |_| ())
            .unwrap();
        assert_eq!(claim(&ws.build), of_sdk);
        assert_ne!(claim(&other), of_other, "another build keeps its claim");
    }

    #[test]
    fn step_grants_exclude_unmarked_siblings_and_the_cache_root() {
        let (tmp, c) = fixture();
        tools(&c);
        write(&c, &c.sdk(TAG));
        c.startup().unwrap();
        fs::create_dir(c.sdk("2.3.4")).unwrap();
        let (local, ws) = step_fixture(&tmp, &c);
        let grants = || {
            let mut paths = vec![];
            local
                .grant_step_paths(&ws, None, |path, write| {
                    assert!(!write);
                    paths.push(path.to_owned());
                    Ok(())
                })
                .unwrap();
            paths
        };
        assert_eq!(grants(), [c.deps.clone(), c.sdk(TAG)]);
        fs::remove_file(c.sdk(TAG).join(MARKER)).unwrap();
        assert_eq!(grants(), std::slice::from_ref(&c.deps));
        fs::remove_file(c.deps.join(MARKER)).unwrap();
        assert!(grants().is_empty());
    }

    #[test]
    fn adopts_whole_stamps_once_and_rechecks_at_use() {
        let (_tmp, c) = fixture();
        tools(&c);
        let dir = c.sdk(TAG);
        write(&c, &dir);
        let file = dir.join("hgl-sdk.txt");
        let text = fs::read_to_string(&file).unwrap();
        assert!(c.inventory().unwrap().is_empty());
        c.startup().unwrap();
        assert_eq!(c.inventory().unwrap()[TAG], SHA);
        for invalid in [
            text.replace(TAG, "1.2.4"),
            text.replace(SHA, "x"),
            text.replace(SHA, &"f".repeat(40)),
            text.replace("off", "on"),
            text.replace("dependencies=", "dependencies=wrong"),
            format!("{text}tag={TAG}\n"),
            format!("{text}build-type=debug\n"),
        ] {
            fs::write(&file, invalid).unwrap();
            assert!(c.inventory().unwrap().is_empty());
        }
        write(&c, &dir);
        fs::remove_file(dir.join(MARKER)).unwrap();
        c.startup().unwrap();
        assert!(c.inventory().unwrap().is_empty());
        let moved = c.stage_root().unwrap().join("elsewhere");
        fs::rename(&dir, &moved).unwrap();
        mark(&moved, SHA).unwrap();
        symlink(moved, &dir).unwrap();
        assert!(c.inventory().unwrap().is_empty());
        assert!(
            c.install(TAG, &Cancel::default(), |_, _, _| panic!(
                "linked destination"
            ))
            .is_err()
        );
    }

    #[test]
    fn interrupted_prefix_and_sdk_are_rebuilt_outside_the_granted_tree() {
        let (_tmp, c) = fixture();
        c.startup().unwrap();
        let stage = c.stage_root().unwrap().join(format!(".provision-{TAG}"));
        fs::create_dir(&stage).unwrap();
        let guard = FileLock::lock(&c.lock(TAG)).unwrap();
        c.startup().unwrap();
        assert!(stage.exists());
        drop(guard);
        c.startup().unwrap();
        assert!(!stage.exists());
        write(&c, &c.sdk(TAG)); // stamp without the builder marker
        FileLock::lock(&c.lock("deps"))
            .unwrap()
            .rewrite(c.deps.to_string_lossy().as_bytes())
            .unwrap();
        tools(&c);
        c.install(TAG, &Cancel::default(), |path, create, _| {
            assert!(create && !c.deps.exists() && !c.sdk(TAG).exists());
            assert!(!path.starts_with(&c.root));
            assert!(FileLock::try_lock(&c.lock(TAG)).unwrap().is_none());
            tools(&c);
            write(&c, &path.join("sdk"));
            assert!(c.inventory().unwrap().is_empty());
            Ok(SHA.into())
        })
        .unwrap();
        assert_eq!(c.inventory().unwrap()[TAG], SHA);
        assert!(!stage.exists());
        c.install(TAG, &Cancel::default(), |_, _, _| panic!("warm"))
            .unwrap();
    }

    /// hgl-ai#2185: a start and a selection check the list of an install.
    #[test]
    fn a_damaged_sdk_is_not_served_and_is_installed_again() {
        use std::os::unix::fs::PermissionsExt;
        let (tmp, c) = fixture();
        let install = |c: &Cache| {
            c.install(TAG, &Cancel::default(), |stage, _, _| {
                tools(c);
                let sdk = stage.join("sdk");
                write(c, &sdk);
                fs::create_dir(sdk.join("lib")).unwrap();
                fs::write(sdk.join("lib/libhgraph.a"), "archive").unwrap();
                symlink("libhgraph.a", sdk.join("lib/link")).unwrap();
                Ok(SHA.into())
            })
            .unwrap();
        };
        let warm = || {
            c.install(TAG, &Cancel::default(), |_, _, _| panic!("warm"))
                .unwrap()
        };
        let served = |c: &Cache| c.inventory().unwrap().contains_key(TAG);
        install(&c);
        c.startup().unwrap();
        warm();
        let file = c.sdk(TAG).join("lib/libhgraph.a");
        let damages: [&dyn Fn(); 3] = [
            &|| fs::write(&file, "arch").unwrap(),
            &|| fs::remove_file(&file).unwrap(),
            &|| fs::write(c.sdk(TAG).join(FILES), "{").unwrap(),
        ];
        for damage in damages {
            damage();
            assert!(served(&c), "a heartbeat does not read the files");
            c.startup().unwrap();
            assert!(!served(&c));
            // The next build installs it again, and then it is served without a start.
            install(&c);
            assert!(served(&c));
            assert_eq!(fs::read_to_string(&file).unwrap(), "archive");
            warm();
        }

        // A selection finds what was damaged since the start. A lane that cannot install
        // refuses the tag, and offers it no more.
        let (local, ws) = step_fixture(&tmp, &c);
        let recipe =
            crate::Recipe::parse("repo = 'demo'\n[[step]]\nname = 'sdk'\nrun = 'true'").unwrap();
        fs::write(tmp.path().join("HGRAPH_TAG"), TAG).unwrap();
        let select = || {
            let (opts, cancel) = (Default::default(), Cancel::default());
            local.provision_hgraph_sdk(&ws, &recipe, &opts, None, &cancel, &mut |_| ())
        };
        let staging = c.stage_root().unwrap();
        let original = staging.metadata().unwrap().permissions();
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o000)).unwrap();
        let whole = select();
        fs::write(&file, "arch").unwrap();
        let damaged = select();
        let offered = local.hgraph_inventory();
        // Repaired in place: the next selection sees it, without a start.
        fs::write(&file, "archive").unwrap();
        let repaired = select();
        let again = local.hgraph_inventory();
        fs::set_permissions(&staging, original).unwrap();
        assert_eq!(repaired.unwrap(), Some((TAG.into(), SHA.into())));
        assert!(again.unwrap().contains_key(TAG));
        assert_eq!(whole.unwrap(), Some((TAG.into(), SHA.into())));
        assert_eq!(
            damaged.unwrap_err(),
            crate::request::missing_tag_reason(TAG)
        );
        assert!(offered.is_none_or(|tags| tags.is_empty()));

        // So does an install that finds nothing to do.
        fs::write(&file, "arch").unwrap();
        assert!(!c.whole(TAG) && !served(&c));
        fs::write(&file, "archive").unwrap();
        warm();
        assert!(served(&c));

        // An install of before the list is served as it is.
        fs::write(&file, "arch").unwrap();
        fs::remove_file(c.sdk(TAG).join(FILES)).unwrap();
        let next = Cache {
            root: c.root.clone(),
            deps: c.deps.clone(),
            adoption: Default::default(),
        };
        next.startup().unwrap();
        assert!(served(&next));
    }

    #[test]
    fn a_list_that_no_check_could_use_is_not_written() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("file"), "").unwrap();
        let list = r#"{"file":0}"#;
        assert!(write_list(tmp.path(), list.len() as u64 - 1).is_err());
        assert!(!tmp.path().join(FILES).exists());
        write_list(tmp.path(), list.len() as u64).unwrap();
        assert_eq!(fs::read_to_string(tmp.path().join(FILES)).unwrap(), list);
        assert_eq!(damage(tmp.path()), None);
        // Apple's file system refuses such a name itself.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let name = std::ffi::OsStr::from_bytes(b"\xff");
            fs::create_dir(tmp.path().join(name)).unwrap();
            fs::write(tmp.path().join(name).join("inner"), "").unwrap();
            let why = sizes(tmp.path()).unwrap_err().to_string();
            assert!(why.contains("not UTF-8"), "{why}");
        }
    }

    #[test]
    fn installer_host_oom_reaches_admission_stats_before_any_step_runs() {
        use crate::build::{BuildStatus, HOST_OOM};
        use crate::driver::{self, Meta};
        use crate::exec::StepRun;

        let (tmp, cache) = fixture();
        let local = Local::new(tmp.path().into(), BTreeMap::new(), Default::default());
        let meta = Meta {
            builder_job: true,
            ..Default::default()
        };
        let run = driver::start(&meta, &local, tmp.path(), BuildStatus::Running);
        let result = cache.install(TAG, &Cancel::default(), |_, create, _| {
            assert!(create);
            let cache = &cache;
            let (tx, rx) = std::sync::mpsc::sync_channel(0);
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    tools(cache);
                    tx.send(StepRun {
                        exit: Some(137),
                        error: Some(HOST_OOM.into()),
                        ..Default::default()
                    })
                    .unwrap();
                });
                super::super::installer_result(TAG, SHA.into(), rx.recv().unwrap())
            })
        });
        let run = driver::sdk_not_run(run, result.unwrap_err());
        assert_eq!(run.status, BuildStatus::NotRun);
        assert_eq!(run.reason.as_deref(), Some(HOST_OOM));
        assert!(!cache.sdk(TAG).exists() && !cache.deps.exists());
    }

    #[test]
    fn installer_host_oom_survives_dependency_cleanup_and_record_errors() {
        use crate::build::HOST_OOM;

        for fail_removal in [false, true] {
            let (_tmp, cache) = fixture();
            let mut clear_attempted = false;
            let result = cache.install_with_cleanup(
                TAG,
                &Cancel::default(),
                |_, create, _| {
                    assert!(create);
                    tools(&cache);
                    Err(HOST_OOM.into())
                },
                |path| {
                    if fail_removal {
                        Err(io::Error::other("cannot remove dependencies"))
                    } else {
                        clean(path)
                    }
                },
                |_| {
                    clear_attempted = true;
                    Err(io::Error::other("cannot clear recovery record"))
                },
            );
            assert_eq!(clear_attempted, !fail_removal);
            assert_eq!(cache.deps.exists(), fail_removal);
            assert_eq!(
                fs::read_to_string(cache.lock("deps")).unwrap(),
                cache.deps.to_string_lossy()
            );
            assert_eq!(result.unwrap_err(), HOST_OOM);
        }
    }

    #[test]
    fn never_publishes_failed_or_mismatched_builds() {
        for error in [true, false] {
            let (_tmp, c) = fixture();
            let result = c.install(TAG, &Cancel::default(), |stage, _, _| {
                tools(&c);
                write(&c, &stage.join("sdk"));
                if error {
                    Err("failed".into())
                } else {
                    Ok("b".repeat(40))
                }
            });
            assert!(result.is_err());
            assert!(!c.sdk(TAG).exists() && !c.deps.exists());
        }
        for bad in ["../x", "1.2", "1.2.3\n", "1.2.x", "1.2.3.4", "1..3"] {
            assert!(!release(bad));
        }
    }

    #[test]
    fn an_unmarked_external_prefix_requires_a_matching_recovery_record() {
        let (tmp, mut c) = fixture();
        c.deps = c.root.with_file_name("external");
        fs::create_dir(&c.deps).unwrap();
        c.startup().unwrap();
        assert!(c.inventory().is_none());
        let failure = c.install(TAG, &Cancel::default(), |_, _, _| panic!("unknown prefix"));
        assert!(failure.unwrap_err().contains("unmarked external"));
        let lock = FileLock::lock(&c.lock("deps")).unwrap();
        lock.rewrite(tmp.path().to_string_lossy().as_bytes())
            .unwrap();
        assert!(c.inventory().is_none());
        lock.rewrite(c.deps.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(c.inventory(), Some(BTreeMap::new()));
        drop(lock);
        c.install(TAG, &Cancel::default(), |stage, create, _| {
            assert!(create && !c.deps.exists());
            tools(&c);
            write(&c, &stage.join("sdk"));
            Ok(SHA.into())
        })
        .unwrap();
        assert_eq!(c.inventory().unwrap()[TAG], SHA);
    }

    crate::integration_items!("src_exec_local_hgraph_sdk_cache_tests.rs");
}
