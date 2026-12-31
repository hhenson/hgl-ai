//! The files of a landed commit that a roll is judged by: a unit's `unit.toml` and the
//! release's `release.toml`. The record of the landing's artifact build has their text
//! (`doc.builder.build.v2`, `files`). Deploy keeps a copy, as that record can go while the
//! version is still installed. A version from before that field has only the staged archive.
use super::*;
use proof::{Plan, Proof};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// Both directories have `<landing>/<unit>/<name>`, and neither is in the other.
#[derive(Clone, Copy)]
pub struct Files<'a> {
    /// What install staged. Deploy writes nothing there: each file in it was reviewed.
    /// `None`: this host has no archive.
    pub archive: Option<&'a Path>,
    /// Deploy's own copies. Without a place for them nothing is taken from a record.
    pub taken: Option<&'a Path>,
    /// Whether to add to the copies. An operator's command only reads them.
    pub keep: bool,
}

impl Files<'_> {
    /// Where the copy of the file at `place` is. Looked at before each use, as a link can
    /// change: in the archive a copy would pass for a reviewed file, and a staged file
    /// for a copy.
    fn copy(&self, place: &Path) -> Result<Option<PathBuf>> {
        let Some(taken) = self.taken else {
            return Ok(None);
        };
        if let Some(archive) = self.archive {
            let mixed = within(taken, archive).and_then(|mixed| {
                Ok(mixed || within(archive, taken)? || within(&archive.join(place), taken)?)
            });
            ensure!(
                !mixed.context("cannot compare `taken` with `manifests`")?,
                "`taken` and `manifests` of [deploy] must be two directories, neither in the other"
            );
        }
        // Deploy makes no link here, hard or symbolic. So below `taken` nothing leads out.
        let mut below = PathBuf::new();
        for part in place {
            below.push(part);
            let at = taken.join(&below);
            // A file with a second name can be a staged one, of any landing.
            let link = match at.symlink_metadata() {
                Ok(m) => m.is_symlink() || m.is_file() && m.nlink() > 1,
                Err(e) if e.kind() == ErrorKind::NotFound => break,
                Err(e) => return Err(e).context("cannot look at deploy's copies"),
            };
            ensure!(!link, "a link in `taken` of [deploy]: {}", below.display());
            // A mount.
            if let Some(archive) = self.archive {
                let staged = id(&archive.join(&below)).context("cannot look at `manifests`")?;
                ensure!(
                    staged.is_none() || staged != id(&at)?,
                    "`taken` and `manifests` of [deploy] share {}",
                    below.display()
                );
            }
        }
        Ok(Some(taken.join(place)))
    }
}

/// What a path leads to, whatever its name. `None`: nothing is there.
fn id(path: &Path) -> std::io::Result<Option<(u64, u64)>> {
    match path.metadata() {
        Ok(m) => Ok(Some((m.dev(), m.ino()))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The path with its links followed, as far as it exists. A link to nothing is refused:
/// what it names can come later.
fn resolved(path: &Path) -> std::io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    for at in path.ancestors() {
        let real = match at.canonicalize() {
            Ok(real) => real,
            Err(e) if e.kind() == ErrorKind::NotFound && !at.is_symlink() => continue,
            Err(e) if e.kind() == ErrorKind::NotFound => break,
            Err(e) => return Err(e),
        };
        // To join nothing would end the path of a file with a slash.
        if at == path {
            return Ok(real);
        }
        let rest = path.strip_prefix(at).expect("one of its ancestors");
        if rest.components().all(|c| matches!(c, Component::Normal(_))) {
            return Ok(real.join(rest));
        }
        break;
    }
    Err(ErrorKind::InvalidInput.into())
}

/// Whether `inner` is `outer` or in it, by name or by another name of the same directory.
fn within(inner: &Path, outer: &Path) -> std::io::Result<bool> {
    let (inner, outer) = (resolved(inner)?, resolved(outer)?);
    if inner.starts_with(&outer) {
        return Ok(true);
    }
    let Some(outer) = id(&outer)? else {
        return Ok(false);
    };
    for at in inner.ancestors() {
        if id(at)? == Some(outer) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Check that `taken` and `archive` are separate directories, neither inside the other
/// (by canonical path or device/inode).
pub(crate) fn check_separate(taken: &Path, archive: &Path) -> Result<()> {
    let ctx = "cannot compare `taken` with `manifests`";
    let mixed = within(taken, archive).context(ctx)? || within(archive, taken).context(ctx)?;
    ensure!(
        !mixed,
        "`taken` and `manifests` of [deploy] must be two directories, neither in the other"
    );
    Ok(())
}

fn denied(e: &anyhow::Error) -> bool {
    let mut causes = e.chain().filter_map(|e| e.downcast_ref::<std::io::Error>());
    causes.any(|e| e.kind() == ErrorKind::PermissionDenied)
}

fn read(path: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

// The service and an agent can share the directory, so a copy appears whole.
fn keep(path: &Path, text: &str) -> std::io::Result<()> {
    let dir = path.parent().expect("a file below the copies");
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

/// Whether the record of a build of `unit` can have this path in `files`.
fn expected(unit: &str, path: &str) -> bool {
    match path.split('/').collect::<Vec<_>>()[..] {
        ["contracts", owner, "hub.toml"] => !owner.is_empty(),
        ["units", of, "unit.toml"] => of == unit,
        ["units", "release", "release.toml"] => unit == "release",
        _ => false,
    }
}

/// Nobody has the file. Any other error of `landed_file` says nothing about that.
pub(crate) fn absent(e: &anyhow::Error) -> bool {
    let kind = |e: &std::io::Error| e.kind() == ErrorKind::NotFound;
    e.chain().any(|e| e.downcast_ref().is_some_and(kind))
}

impl Proof<'_> {
    /// The text of a unit's file at the landing of this version.
    pub(crate) async fn landed_file(
        &self,
        plan: &Plan,
        unit: &str,
        version: &str,
        name: &str,
    ) -> Result<String> {
        let landing = plan.head(unit, version);
        ensure!(
            [version, landing].into_iter().all(hgl_ai_kit::hub::is_head)
                && hgl_ai_kit::hub::is_id(unit),
            "invalid manifest name"
        );
        let place = Path::new(landing).join(unit).join(name);
        let copy = self.files.copy(&place).and_then(|path| match path {
            Some(path) => read(&path).context("cannot read deploy's copy of a manifest"),
            None => Ok(None),
        });
        // The copies are private to the service's login. An operator's command under
        // another one goes by the live record.
        let (copy, unread) = match copy {
            Err(e) if !self.files.keep && denied(&e) => (None, Some(e)),
            copy => (copy?, None),
        };
        let built = match copy {
            Some(text) => Some(text),
            None => self.built_file(plan, unit, version, name).await?,
        };
        let staged = match self.files.archive {
            Some(dir) => read(&dir.join(&place))
                .with_context(|| format!("cannot read the staged {name} of {unit} {version}"))?,
            None => None,
        };
        match (built, staged) {
            (Some(built), Some(staged)) => {
                ensure!(
                    built == staged,
                    "the staged {name} of {unit} {version} differs from the one of its build"
                );
                Ok(built)
            }
            (Some(text), None) | (None, Some(text)) => Ok(text),
            (None, None) => {
                let none = || anyhow::Error::from(std::io::Error::from(ErrorKind::NotFound));
                let why = unread.unwrap_or_else(none);
                Err(why.context(format!("missing manifest {unit} {version}: {name}")))
            }
        }
    }

    /// The same from the record of a build at that landing, kept before it is used.
    /// `None`: no record says.
    async fn built_file(
        &self,
        plan: &Plan,
        unit: &str,
        version: &str,
        name: &str,
    ) -> Result<Option<String>> {
        let Some((id, mut files)) = self.built_files(plan, unit, version).await? else {
            return Ok(None);
        };
        let landing = plan.head(unit, version);
        // The map is complete, so the archive cannot stand in for it.
        let path = format!("units/{unit}/{name}");
        let text = files
            .remove(&path)
            .with_context(|| format!("build {id} says that {landing} has no {path}"))?;
        if self.files.keep {
            let place = Path::new(landing).join(unit).join(name);
            let copy = self.files.copy(&place)?.context("no `taken` for a copy")?;
            keep(&copy, &text)
                .with_context(|| format!("cannot keep {name} of {unit} {version}"))?;
        }
        Ok(Some(text))
    }

    /// All files in the record of a build at the landing of this version, with that build.
    /// `None`: no record says.
    /// Whether that build passed or was replaced does not matter, as the text is the
    /// commit's.
    pub(crate) async fn built_files(
        &self,
        plan: &Plan,
        unit: &str,
        version: &str,
    ) -> Result<Option<(String, Map<String, String>)>> {
        let landing = plan.head(unit, version);
        let builds = plan.builds.iter();
        let mut builds: Vec<_> = builds
            .filter(|(_, a)| a.unit == unit && a.version == version)
            .collect();
        builds.sort_unstable_by_key(|(_, a)| std::cmp::Reverse(a.seq));
        for (id, _) in builds {
            let key = format!("doc.builder.build.{id}");
            let Some(doc) = self.hub.doc_get(&key).await? else {
                continue;
            };
            let d = doc.value;
            let ours = d["id"] == *id
                && d["repo"] == self.repo
                && d["purpose"] == "artifact"
                && d["unit"] == unit
                && d["head"] == landing
                && d["base_sha"] == landing;
            if !ours || d["files"].is_null() {
                continue;
            }
            self.schemas.check("doc.builder.build.v2", &d)?;
            let files: Map<String, String> =
                serde_json::from_value(d["files"].clone()).context("invalid files")?;
            if let Some(path) = files.keys().find(|path| !expected(unit, path)) {
                bail!("build {id} of {unit} has a file that is not its own: {path}");
            }
            return Ok(Some((id.clone(), files)));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_has_only_the_files_of_its_own_unit() {
        for path in ["contracts/common/hub.toml", "units/builder/unit.toml"] {
            assert!(expected("builder", path), "{path}");
        }
        assert!(expected("release", "units/release/release.toml"));
        for path in [
            "contracts/hub.toml",
            "contracts//hub.toml",
            "contracts/a/b/hub.toml",
            "contracts/common/alive.v1.schema.json",
            "units/tester/unit.toml",
            "units/builder/release.toml",
            "units/release/release.toml",
            "/units/builder/unit.toml",
            "../units/builder/unit.toml",
        ] {
            assert!(!expected("builder", path), "{path}");
        }
    }

    #[test]
    fn the_copies_and_the_archive_are_two_places() {
        let dir = tempfile::tempdir().unwrap();
        let at = |path: &str| dir.path().join(path);
        std::fs::create_dir_all(at("archive/inner")).unwrap();
        std::os::unix::fs::symlink(at("archive"), at("alias")).unwrap();
        let apart = |archive: &str, taken: &str| {
            let (archive, taken) = (at(archive), at(taken));
            let files = Files {
                archive: Some(&archive),
                taken: Some(&taken),
                keep: true,
            };
            files.copy(Path::new("landing/builder/unit.toml")).is_ok()
        };
        for (archive, taken) in [
            ("archive", "archive"),
            ("archive", "archive/new/deep"),
            ("archive", "alias"),
            ("archive", "alias/new"),
            ("archive", "gone/../archive"),
            ("alias/inner", "archive"),
            ("later", "later"),
            ("later/inner", "later"),
        ] {
            assert!(!apart(archive, taken), "{archive} {taken}");
        }
        for (archive, taken) in [
            ("archive", "archive-taken"),
            ("alias", "taken/deep"),
            ("later", "taken"),
        ] {
            assert!(apart(archive, taken), "{archive} {taken}");
        }
    }

    // Two roots that are apart, joined below them from either side.
    #[test]
    fn no_landing_unit_or_file_of_the_copies_is_one_of_the_archive() {
        use std::os::unix::fs::symlink;
        let place = Path::new("landing/builder/unit.toml");
        for level in place.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            for (from, to) in [("taken", "archive"), ("archive", "taken")] {
                for there in [true, false] {
                    let dir = tempfile::tempdir().unwrap();
                    let at = |root: &str| dir.path().join(root);
                    let (archive, taken) = (at("archive"), at("taken"));
                    let files = Files {
                        archive: Some(&archive),
                        taken: Some(&taken),
                        keep: true,
                    };
                    let (link, target) = (at(from).join(level), at(to).join(level));
                    for path in [&link, &target] {
                        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    }
                    assert!(files.copy(place).is_ok());
                    if there {
                        keep(&at(to).join(place), "").unwrap();
                    }
                    symlink(&target, &link).unwrap();
                    let case = format!("{from} {} {there}", level.display());
                    assert!(files.copy(place).is_err(), "{case}");
                }
            }
        }
    }

    #[test]
    fn a_hard_link_to_a_staged_file_is_no_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (archive, taken) = (dir.path().join("archive"), dir.path().join("taken"));
        let place = Path::new("landing/builder/unit.toml");
        let files = Files {
            archive: Some(&archive),
            taken: Some(&taken),
            keep: true,
        };
        for root in [&archive, &taken] {
            keep(&root.join(place), "").unwrap();
        }
        assert_eq!(files.copy(place).unwrap(), Some(taken.join(place)));
        // Of the same landing, and of one that has no staged file.
        let other = Path::new("other/builder/unit.toml");
        keep(&taken.join(other), "").unwrap();
        assert_eq!(files.copy(other).unwrap(), Some(taken.join(other)));
        for linked in [place, other] {
            std::fs::remove_file(taken.join(linked)).unwrap();
            std::fs::hard_link(archive.join(place), taken.join(linked)).unwrap();
            let e = files.copy(linked).unwrap_err().to_string();
            assert!(e.contains("a link in `taken`"), "{e}");
            std::fs::remove_file(taken.join(linked)).unwrap();
        }
        assert!(!archive.join(other).exists());
    }

    #[test]
    fn a_host_without_an_archive_has_a_place_for_the_copies() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let text = "[deploy]\nrepo = 'hgl-ai'\nhost = 'demo'\nhub = ''\ncredential = ''\n";
        std::fs::write(&file, text).unwrap();
        let options = Options::load(&file).unwrap();
        let files = options.files();
        // Never the directory that the process runs in.
        assert_eq!(files.archive, None);
        assert_eq!(files.taken, Some(&*dir.path().join("manifests-taken")));
    }

    #[tokio::test(start_paused = true)]
    async fn a_file_of_a_record_is_kept_or_not_used_and_an_operator_needs_no_copy() {
        use std::os::unix::fs::PermissionsExt;
        let example =
            "../../contracts/builder/doc.builder.build.v2.examples/ok/artifact-files.json";
        let d: Value = serde_json::from_str(&std::fs::read_to_string(example).unwrap()).unwrap();
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let (id, version, landing) = (string(&d["id"]), string(&d["version"]), string(&d["head"]));
        let builder = hub.connect("builder");
        let key = format!("doc.builder.build.{id}");
        builder.doc_create(&key, d.clone()).await.unwrap();
        let mut p = Plan::default();
        p.heads.insert(
            "tester".into(),
            Map::from([(version.into(), landing.into())]),
        );
        let artifact = json!({"unit":"tester","version":version,"platform":"linux-x86_64",
            "without":[],"passed":true,"evidence":"","seq":1});
        p.builds
            .insert(id.into(), serde_json::from_value(artifact).unwrap());
        let hub = hub.connect("deploy");
        let schemas = Schemas::built().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let taken = dir.path().join("taken");
        let proof = |taken, keep| Proof {
            hub: &hub,
            schemas: &schemas,
            repo: "hgl-ai",
            files: Files {
                archive: None,
                taken,
                keep,
            },
        };
        let text = string(&d["files"]["units/tester/unit.toml"]);

        let nowhere = proof(None, true);
        let e = nowhere
            .landed_file(&p, "tester", version, "unit.toml")
            .await;
        assert!(e.unwrap_err().to_string().contains("no `taken`"));
        let service = proof(Some(taken.as_path()), true);
        let got = service
            .landed_file(&p, "tester", version, "unit.toml")
            .await;
        assert_eq!(got.unwrap(), text);

        // A login that cannot read the copies. Root still can, with the same answer.
        let closed = |mode| std::fs::set_permissions(&taken, PermissionsExt::from_mode(mode));
        closed(0o000).unwrap();
        let operator = proof(Some(taken.as_path()), false);
        let got = operator
            .landed_file(&p, "tester", version, "unit.toml")
            .await;
        closed(0o700).unwrap();
        assert_eq!(got.unwrap(), text);
    }

    #[test]
    fn a_copy_is_whole_and_leaves_nothing_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("landing/builder/unit.toml");
        assert_eq!(read(&path).unwrap(), None);
        for text in ["one", "two"] {
            keep(&path, text).unwrap();
            assert_eq!(read(&path).unwrap().as_deref(), Some(text));
        }
        let beside = std::fs::read_dir(path.parent().unwrap()).unwrap();
        assert_eq!(beside.count(), 1);
    }
}
