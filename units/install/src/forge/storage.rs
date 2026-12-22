//! Where Forgejo 15 keeps each kind of file. Follows its modules/setting/storage.go and the
//! callers of `getStorage`, in their order: a lookup there can set a default that a later one sees.

use super::ini::Ini;
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

/// The settings as Forgejo's INI library holds them while it loads.
struct Loading(BTreeMap<String, BTreeMap<String, String>>);

impl Loading {
    fn exists(&self, section: &str) -> bool {
        self.0.contains_key(section)
    }

    /// A value of the section itself, never empty.
    fn own(&self, section: &str, key: &str) -> Option<String> {
        self.0
            .get(section)?
            .get(key)
            .filter(|v| !v.is_empty())
            .cloned()
    }

    /// The section that a lookup finds the key in: itself or a parent by its dotted name.
    fn holder(&self, section: &str, key: &str) -> Option<String> {
        let mut name = section;
        loop {
            if self.0.get(name).is_some_and(|keys| keys.contains_key(key)) {
                return Some(name.to_owned());
            }
            name = name.rsplit_once('.')?.0;
        }
    }

    fn set(&mut self, section: &str, key: &str, value: &str) {
        let holder = self.holder(section, key);
        self.0
            .entry(holder.unwrap_or_else(|| section.to_owned()))
            .or_default()
            .insert(key.to_owned(), value.to_owned());
    }

    /// A value with inheritance. A lookup that finds none adds an empty key.
    fn key(&mut self, section: &str, key: &str) -> String {
        match self.holder(section, key) {
            Some(holder) => self.0[&holder][key].clone(),
            None => {
                self.set(section, key, "");
                String::new()
            }
        }
    }

    fn key_or(&mut self, section: &str, key: &str, default: &str) -> String {
        let found = self.key(section, key);
        if found.is_empty() {
            self.set(section, key, default);
            return default.to_owned();
        }
        found
    }

    /// The type and section of `[storage.{kind}]`. `None` without that section.
    fn typed(&mut self, kind: &str) -> Result<Option<Target>, Refused> {
        let section = format!("storage.{kind}");
        if !self.exists(&section) {
            return valid(kind).then_some(None).ok_or(Refused);
        }
        let mut of = self.key(&section, TYPE);
        if of.is_empty() {
            kind.clone_into(&mut of);
            self.set(&section, TYPE, kind);
        }
        if !valid(&of) {
            return Err(Refused);
        }
        Ok(Some(Target::new(section, Source::Type)))
    }

    fn default(&mut self) -> Target {
        self.key_or("storage", TYPE, "local");
        Target::new("storage".into(), Source::Default)
    }

    fn target(&mut self, name: &str, kind: &str, own: Option<&str>) -> Result<Target, Refused> {
        let mut kind = kind.to_owned();
        if let Some(own) = own
            && kind.is_empty()
        {
            kind = self.key(own, TYPE);
            if valid(&kind) && !self.exists(&format!("storage.{kind}")) {
                return Ok(Target::new(own.to_owned(), Source::Own));
            }
        }
        if !kind.is_empty()
            && let Some(target) = self.typed(&kind)?
        {
            return Ok(target);
        }
        let named = format!("storage.{name}");
        if !self.exists(&named) {
            return Ok(self.default());
        }
        let kind = self.key(&named, TYPE);
        if kind.is_empty() {
            if self.key(&named, "PATH").is_empty() {
                return Ok(self.default());
            }
            self.set(&named, TYPE, "local");
        } else if let Some(target) = self.typed(&kind)? {
            return Ok(target);
        }
        Ok(Target::new(named, Source::Name))
    }
}

const TYPE: &str = "STORAGE_TYPE";

fn valid(kind: &str) -> bool {
    matches!(kind, "local" | "minio")
}

/// Forgejo does not start with these settings.
struct Refused;

#[derive(PartialEq)]
enum Source {
    /// `[storage.TYPE]`
    Type,
    /// `[storage]`
    Default,
    /// `[storage.NAME]`
    Name,
    /// The section of the feature itself.
    Own,
}

struct Target {
    section: String,
    from: Source,
}

impl Target {
    fn new(section: String, from: Source) -> Self {
        Self { section, from }
    }
}

pub(super) struct Directory {
    /// The setting that decides the place, without a name that the operator chose. `None` when
    /// the place follows from Forgejo's defaults alone.
    pub setting: Option<String>,
    /// `None` when Forgejo refuses the settings or the place cannot be told from them.
    pub path: Option<PathBuf>,
}

/// An absolute path without `.` and doubled slashes. `None` for one that needs more than that.
pub(super) fn plain(path: PathBuf) -> Option<PathBuf> {
    (path.is_absolute() && !path.components().any(|c| c == Component::ParentDir))
        .then(|| path.components().collect())
}

struct Feature {
    name: &'static str,
    /// The section with the feature's own settings, and an older key that fills its `PATH`.
    section: Option<&'static str>,
    older: Option<(&'static str, &'static str)>,
    /// The key of `[picture]` that names the storage type.
    kind: Option<&'static str>,
    used: bool,
}

/// The local directory of each storage in use, and each storage whose type Forgejo refuses, for
/// a `work` path that is absolute.
pub(super) fn directories(ini: &Ini, work: &str) -> Vec<Directory> {
    let on = |section| ini.boolean(section, "ENABLED") != Some(false);
    let feature = |name, section, used| Feature {
        name,
        section,
        older: None,
        kind: None,
        used,
    };
    let features = [
        feature("attachments", Some("attachment"), on("attachment")),
        Feature {
            older: Some(("server", "LFS_CONTENT_PATH")),
            ..feature(
                "lfs",
                Some("lfs"),
                ini.boolean("server", "LFS_START_SERVER") == Some(true),
            )
        },
        feature("repo-archive", Some("repo-archive"), true),
        Feature {
            older: Some(("picture", "AVATAR_UPLOAD_PATH")),
            kind: Some("AVATAR_STORAGE_TYPE"),
            ..feature("avatars", Some("avatar"), true)
        },
        Feature {
            older: Some(("picture", "REPOSITORY_AVATAR_UPLOAD_PATH")),
            kind: Some("REPOSITORY_AVATAR_STORAGE_TYPE"),
            ..feature("repo-avatars", Some("repo-avatar"), true)
        },
        feature("packages", Some("packages"), on("packages")),
        feature("actions_log", None, on("actions")),
        feature(
            "actions_artifacts",
            Some("actions.artifacts"),
            on("actions"),
        ),
    ];
    let mut loading = Loading(ini.sections());
    let data = Path::new(work).join(
        loading
            .own("server", "APP_DATA_PATH")
            .unwrap_or_else(|| "data".into()),
    );
    let mut out = Vec::new();
    for feature in features {
        // Forgejo resolves a storage that is off too, and stops at a type that it refuses.
        match directory(&mut loading, ini, &data, &feature) {
            Ok(found) => out.extend(found.filter(|_| feature.used)),
            Err(Refused) => out.push(Directory {
                setting: Some(format!("{} {TYPE}", feature.name)),
                path: None,
            }),
        }
    }
    out
}

/// `getStorage` and `getStorageForLocal`. `None` for a storage that is not local.
fn directory(
    loading: &mut Loading,
    ini: &Ini,
    data: &Path,
    feature: &Feature,
) -> Result<Option<Directory>, Refused> {
    let name = feature.name;
    if let (Some(section), Some((from, key))) = (feature.section, feature.older)
        && let Some(older) = loading.own(from, key)
    {
        loading.key_or(section, "PATH", &older);
    }
    // Forgejo adds the section of a feature whose type it reads from `[picture]`.
    if let (Some(section), Some(_)) = (feature.section, feature.kind) {
        loading.0.entry(section.to_owned()).or_default();
    }
    let own = feature.section.filter(|s| loading.exists(s));
    let kind = feature
        .kind
        .and_then(|key| loading.own("picture", key))
        .unwrap_or_default();
    let Target { section, from } = loading.target(name, &kind, own)?;
    match loading.key(&section, TYPE).as_str() {
        "local" => {}
        "minio" => return Ok(None),
        _ => return Err(Refused),
    }
    let label = |section: &str| match feature.older {
        _ if section.starts_with("storage") => "[storage] PATH".to_owned(),
        Some((from, key)) if ini.get(section, "PATH").is_none_or(str::is_empty) => {
            format!("[{from}] {key}")
        }
        _ => format!("[{section}] PATH"),
    };
    let base = loading.own(&section, "PATH");
    let mut setting = base.as_ref().map(|_| label(&section));
    let mut path = match &base {
        None => data.join(name),
        Some(base) if from == Source::Default => data.join(base).join(name),
        Some(base) => data.join(base),
    };
    let named = format!("storage.{name}");
    let replaces = match (&from, own) {
        (Source::Own, _) => None,
        (_, Some(own)) => Some(own),
        (Source::Name, None) => None,
        (_, None) => Some(named.as_str()),
    };
    if let Some(section) = replaces
        && let Some(own) = loading.own(section, "PATH")
    {
        setting = Some(label(section));
        // Forgejo refuses a path that is still relative here.
        path = base
            .map_or_else(|| data.to_owned(), PathBuf::from)
            .join(own);
    }
    Ok(Some(Directory {
        setting,
        path: plain(path),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    type Changed = &'static [(&'static str, Option<&'static str>)];

    /// Settings, and the directories below the work path that differ from the defaults. `None`
    /// where Forgejo refuses the settings.
    #[rustfmt::skip]
    pub(super) const CASES: &[(&str, Changed)] = &[
        ("", &[]),
        ("[server]\nAPP_DATA_PATH = area", &[
            ("attachments", Some("area/attachments")), ("lfs", Some("area/lfs")),
            ("repo-archive", Some("area/repo-archive")), ("avatars", Some("area/avatars")),
            ("repo-avatars", Some("area/repo-avatars")), ("packages", Some("area/packages")),
            ("actions_log", Some("area/actions_log")),
            ("actions_artifacts", Some("area/actions_artifacts")),
        ]),
        ("[storage]\nPATH = all", &[
            ("attachments", Some("data/all/attachments")), ("lfs", Some("data/all/lfs")),
            ("repo-archive", Some("data/all/repo-archive")), ("avatars", Some("data/all/avatars")),
            ("repo-avatars", Some("data/all/repo-avatars")), ("packages", Some("data/all/packages")),
            ("actions_log", Some("data/all/actions_log")),
            ("actions_artifacts", Some("data/all/actions_artifacts")),
        ]),
        ("[attachment]\nPATH = own", &[("attachments", Some("data/own"))]),
        ("[attachment]\nPATH = ./own//deep/", &[("attachments", Some("data/own/deep"))]),
        ("[server]\nLFS_CONTENT_PATH = old", &[("lfs", Some("data/old"))]),
        ("[server]\nLFS_CONTENT_PATH = old\n[lfs]\nPATH = new", &[("lfs", Some("data/new"))]),
        ("[server]\nLFS_CONTENT_PATH = old\n[lfs]\nPATH =", &[("lfs", Some("data/old"))]),
        ("[picture]\nAVATAR_UPLOAD_PATH = a\nREPOSITORY_AVATAR_UPLOAD_PATH = b", &[
            ("avatars", Some("data/a")), ("repo-avatars", Some("data/b")),
        ]),
        ("[picture]\nAVATAR_UPLOAD_PATH = a\n[avatar]\nPATH = c", &[("avatars", Some("data/c"))]),
        ("[storage.packages]\nPATH = p", &[("packages", Some("data/p"))]),
        ("[storage.packages]\nPATH = p\n[packages]\nENABLED = true", &[("packages", Some("data/p"))]),
        // A relative path of the feature starts at the path of its storage section.
        ("[storage.attachments]\nPATH = WORK/s\n[attachment]\nPATH = own", &[
            ("attachments", Some("s/own")),
        ]),
        ("[storage.attachments]\nPATH = s\n[attachment]\nPATH = own", &[("attachments", None)]),
        ("[storage.avatars]\nPATH = x", &[("avatars", Some("data/x"))]),
        ("[storage.avatars]\nPATH = x\n[storage.local]", &[]),
        ("[storage.repo-archive]\nPATH = x\n[storage.local]\nPATH = WORK/l", &[
            ("repo-archive", Some("l/x")),
        ]),
        ("[storage.fast]\nSTORAGE_TYPE = local\nPATH = f\n[attachment]\nSTORAGE_TYPE = fast", &[
            ("attachments", Some("data/f")),
        ]),
        ("[storage.fast]\nSTORAGE_TYPE = local\nPATH = f", &[]),
        ("[storage.fast]\nPATH = f\n[attachment]\nSTORAGE_TYPE = fast", &[("attachments", None)]),
        ("[attachment]\nSTORAGE_TYPE = absent", &[("attachments", None)]),
        ("[storage.fast]\nSTORAGE_TYPE = local\nPATH = WORK/f\n[picture]\nAVATAR_STORAGE_TYPE = fast\nAVATAR_UPLOAD_PATH = a", &[
            ("avatars", Some("f/a")),
        ]),
        ("[attachment]\nSTORAGE_TYPE = local", &[]),
        ("[storage.local]\nPATH = l\n[attachment]\nSTORAGE_TYPE = local", &[
            ("attachments", Some("data/l")),
        ]),
        // The dotted parent lends its path and its type to a named section.
        ("[storage]\nPATH = WORK/all\n[storage.actions_log]", &[
            ("attachments", Some("all/attachments")), ("lfs", Some("all/lfs")),
            ("repo-archive", Some("all/repo-archive")), ("avatars", Some("all/avatars")),
            ("repo-avatars", Some("all/repo-avatars")), ("packages", Some("all/packages")),
            ("actions_log", Some("data/actions_log")),
            ("actions_artifacts", Some("all/actions_artifacts")),
        ]),
        ("[actions]\nSTORAGE_TYPE = local\n[actions.artifacts]\nPATH = art", &[
            ("actions_artifacts", Some("data/art")),
        ]),
    ];

    /// Settings with a feature off, and the setting that Forgejo refuses.
    #[rustfmt::skip]
    pub(super) const OFF: &[(&str, Option<&str>)] = &[
        ("[server]\nLFS_START_SERVER = false\n[lfs]\nSTORAGE_TYPE = absent", Some("lfs STORAGE_TYPE")),
        ("[actions]\nENABLED = false\n[actions.artifacts]\nSTORAGE_TYPE = absent", Some("actions_artifacts STORAGE_TYPE")),
        ("[actions]\nENABLED = false\n[storage.actions_log]\nSTORAGE_TYPE = absent", Some("actions_log STORAGE_TYPE")),
        ("[attachment]\nENABLED = false\nSTORAGE_TYPE = absent", Some("attachments STORAGE_TYPE")),
        ("[packages]\nENABLED = false\nSTORAGE_TYPE = absent", Some("packages STORAGE_TYPE")),
        ("[server]\nLFS_START_SERVER = false\n[lfs]\nPATH = x", None),
        ("[server]\nLFS_START_SERVER = false\n[storage.lfs]\nPATH = s\n[lfs]\nPATH = own", None),
        ("[actions]\nENABLED = false\n[actions.artifacts]\nSTORAGE_TYPE = minio", None),
    ];

    const NAMES: [&str; 8] = [
        "attachments",
        "lfs",
        "repo-archive",
        "avatars",
        "repo-avatars",
        "packages",
        "actions_log",
        "actions_artifacts",
    ];

    #[test]
    fn each_storage_is_where_forgejo_puts_it() {
        for (text, changed) in CASES {
            let text = format!(
                "[server]\nLFS_START_SERVER = true\n{}",
                text.replace("WORK", "/work")
            );
            let ini = Ini::parse(&text).unwrap();
            let expected = NAMES.map(|name| match changed.iter().find(|(n, _)| *n == name) {
                Some((_, path)) => path.map(|path| Path::new("/work").join(path)),
                None => Some(Path::new("/work/data").join(name)),
            });
            let found: Vec<_> = directories(&ini, "/work")
                .into_iter()
                .map(|d| d.path)
                .collect();
            assert_eq!(found, expected, "{text}");
        }
    }

    #[test]
    fn only_local_storage_in_use_with_an_explicit_place_is_named() {
        let named = |text: &str| -> Vec<String> {
            let found = directories(&Ini::parse(text).unwrap(), "/work");
            found.into_iter().filter_map(|d| d.setting).collect()
        };
        assert!(named("").is_empty());
        let off = "[lfs]\nPATH = x\n[attachment]\nENABLED = false\nPATH = x\n[packages]\nENABLED = false\nPATH = x\n[actions]\nENABLED = false\n[actions.artifacts]\nPATH = x";
        assert!(named(off).is_empty());
        for (text, refused) in OFF {
            assert_eq!(named(text), Vec::from_iter(*refused), "{text}");
        }
        let remote = "[storage]\nSTORAGE_TYPE = minio\nPATH = x\n[attachment]\nPATH = x";
        assert!(named(remote).is_empty());
        assert_eq!(named("[storage]\nSTORAGE_TYPE = private-marker\n").len(), 8);
        for (text, name) in [
            ("[storage.packages]\nPATH = x", "[storage] PATH"),
            ("[packages]\nPATH = x", "[packages] PATH"),
            ("[avatar]\nPATH = x", "[avatar] PATH"),
            (
                "[picture]\nAVATAR_UPLOAD_PATH = x",
                "[picture] AVATAR_UPLOAD_PATH",
            ),
            (
                "[storage.private-marker]\nSTORAGE_TYPE = local\nPATH = x\n[packages]\nSTORAGE_TYPE = private-marker",
                "[storage] PATH",
            ),
            (
                "[packages]\nSTORAGE_TYPE = private-marker",
                "packages STORAGE_TYPE",
            ),
        ] {
            assert_eq!(named(text), [name], "{text}");
        }
    }
}

// Compare with Forgejo itself where version 15 is installed. Its storage check opens only the
// scratch directory.
#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use std::{fs, io::ErrorKind, process::Command};

    fn forgejo(work: &Path, args: &[&str]) -> std::io::Result<(bool, String)> {
        let out = Command::new("forgejo")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", work)
            .current_dir(work)
            .args(args)
            .output()?;
        Ok((
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ))
    }

    #[test]
    fn storage_and_secret_files_match_the_installed_forgejo() -> anyhow::Result<()> {
        let temp = hgl_ai_kit::testing::hub_process::OwnedDir::new("forge-storage")?;
        let work = temp.path().canonicalize()?;
        match forgejo(&work, &["--version"]) {
            Ok((true, version)) if version.contains("forgejo version 15.") => {}
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => {
                eprintln!("Forgejo 15 unavailable, native comparison skipped");
                return Ok(());
            }
        }
        let user = Command::new("id").arg("-un").output()?;
        let file = work.join("app.ini");
        let base = format!(
            "RUN_USER = {}\nWORK_PATH = {}\n[server]\nLFS_START_SERVER = true\nLFS_JWT_SECRET = AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n[database]\nDB_TYPE = sqlite3\n[security]\nINSTALL_LOCK = true\nINTERNAL_TOKEN = b\n[oauth2]\nENABLED = false\n",
            String::from_utf8(user.stdout)?.trim(),
            work.display()
        );
        let run = |settings: &str| -> anyhow::Result<(bool, String)> {
            fs::write(&file, format!("{base}{settings}\n"))?;
            let config = file.to_str().unwrap();
            Ok(forgejo(
                &work,
                &[
                    "--config",
                    config,
                    "doctor",
                    "check",
                    "--run",
                    "storages",
                    "--log-file",
                    "-",
                ],
            )?)
        };
        for (text, _) in tests::CASES {
            let text = text.replace("WORK", work.to_str().unwrap());
            let (ok, log) = run(&format!("[security]\nSECRET_KEY = a\n{text}"))?;
            let whole = fs::read_to_string(&file)?;
            let found = directories(&Ini::parse(&whole)?, work.to_str().unwrap());
            let Some(mut paths) = found
                .into_iter()
                .map(|d| d.path)
                .collect::<Option<Vec<_>>>()
            else {
                assert!(!ok || log.contains("[E]"), "{text}\n{log}");
                continue;
            };
            let mut native: Vec<_> = log
                .lines()
                .filter_map(|l| {
                    Some(PathBuf::from(
                        l.split_once("Creating new Local Storage at ")?.1,
                    ))
                })
                .collect();
            paths.sort();
            native.sort();
            assert_eq!(paths, native, "{text}\n{log}");
        }
        for (text, refused) in tests::OFF {
            let (ok, log) = run(&format!("[security]\nSECRET_KEY = a\n{text}"))?;
            let failed = !ok || log.contains("[E]");
            assert_eq!(failed, refused.is_some(), "{text}\n{log}");
        }
        // The escape is part of the file name.
        fs::write(work.join("one two"), "secret")?;
        let uri = format!("file:{}/one%20two", work.display());
        let settings = format!("[security]\nSECRET_KEY_URI = {uri}");
        assert!(!run(&settings)?.0);
        let whole = fs::read_to_string(&file)?;
        let ini = Ini::parse(&whole)?;
        fs::write(
            ini.secret_file("security", "SECRET_KEY").unwrap()?,
            "secret",
        )?;
        let (ok, log) = run(&settings)?;
        assert!(ok, "{log}");
        Ok(())
    }
}
