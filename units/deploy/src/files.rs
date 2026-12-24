//! The files of a landed commit that a roll is judged by: a unit's `unit.toml` and the
//! release's `release.toml`. The record of the landing's artifact build has their text
//! (`doc.builder.build.v2`, `files`). Deploy keeps a copy, as that record can go while the
//! version is still installed. A version from before that field has only the staged archive.
use super::*;
use proof::{Plan, Proof};
use std::io::{ErrorKind, Write};
use std::path::Path;

/// Both directories have `<landing>/<unit>/<name>`.
#[derive(Clone, Copy)]
pub struct Files<'a> {
    /// What install staged. Deploy writes nothing there: each file in it was reviewed.
    pub archive: &'a Path,
    /// Deploy's own copies.
    pub taken: Option<&'a Path>,
    /// Whether to add to the copies. An operator's command only reads them.
    pub keep: bool,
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
        let copy = self.files.taken.map(|dir| dir.join(&place));
        let mut built = match &copy {
            Some(path) => read(path).context("cannot read deploy's copy of a manifest")?,
            None => None,
        };
        if built.is_none() {
            built = self.built_file(plan, unit, version, name).await?;
            if let (Some(text), Some(path), true) = (&built, &copy, self.files.keep) {
                keep(path, text)
                    .with_context(|| format!("cannot keep {name} of {unit} {version}"))?;
            }
        }
        let missing = || format!("missing manifest {unit} {version}: {name}");
        let staged = std::fs::read_to_string(self.files.archive.join(&place));
        match (built, staged) {
            (Some(built), Ok(staged)) => {
                ensure!(
                    built == staged,
                    "the staged {name} of {unit} {version} differs from the one of its build"
                );
                Ok(built)
            }
            (Some(built), Err(e)) if e.kind() == ErrorKind::NotFound => Ok(built),
            (_, staged) => staged.with_context(missing),
        }
    }

    /// The same from the record of a build at that landing. `None`: no record says.
    /// Whether that build passed or was replaced does not matter, as the text is the
    /// commit's.
    async fn built_file(
        &self,
        plan: &Plan,
        unit: &str,
        version: &str,
        name: &str,
    ) -> Result<Option<String>> {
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
            let files = d["files"].as_object().context("invalid files")?;
            if let Some(path) = files.keys().find(|path| !expected(unit, path)) {
                bail!("build {id} of {unit} has a file that is not its own: {path}");
            }
            // The map is complete, so the archive cannot stand in for it.
            let path = format!("units/{unit}/{name}");
            let text = files.get(&path).and_then(|text| text.as_str());
            let text =
                text.with_context(|| format!("build {id} says that {landing} has no {path}"))?;
            return Ok(Some(text.into()));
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
