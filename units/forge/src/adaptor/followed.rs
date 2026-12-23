//! The repositories that v3 follows and does not serve (page 8, the pilot): another lander
//! lands there, so no event's record is written. The line `followed` of the landing
//! settings (`file.lander.landing.v1`) says so. Nothing else in that file is read here.
use hgl_ai_kit::{Check, settings};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const NAME: &str = "followed";

/// `[github]` of the landing settings.
#[derive(Deserialize)]
struct Github {
    gate: BTreeMap<String, Gate>,
}

#[derive(Deserialize)]
struct Gate {
    #[serde(default)]
    followed: bool,
}

type Names = Arc<BTreeSet<String>>;

/// Read again at each use. A file that cannot be read leaves the last good names in force.
#[derive(Default)]
pub(super) struct Followed {
    /// Whether `landing_settings` is set. Without it every repository is served.
    set: bool,
    file: Option<PathBuf>,
    last: Mutex<(Names, Option<String>)>,
}

impl Followed {
    /// The first read has no last good names to keep, so its error is the caller's: a
    /// start that guessed could write where another fleet reads.
    pub fn open(file: Option<&str>) -> crate::Result<Self> {
        let Some(file) = file else {
            return Ok(Self::default());
        };
        let wrong = |why: String| crate::invalid(format!("landing_settings of [forge]: {why}"));
        let file = settings::expand(file).map_err(|e| wrong(e.to_string()))?;
        if !file.is_absolute() {
            return Err(wrong("not an absolute path".into()));
        }
        let names = read(&file).map_err(wrong)?;
        Ok(Self {
            set: true,
            file: Some(file),
            last: Mutex::new((names, None)),
        })
    }

    /// As a file with these lines that does not change.
    #[cfg(test)]
    pub fn of(repos: &[&str]) -> Self {
        let names = repos.iter().map(|repo| (*repo).to_owned()).collect();
        Self {
            set: true,
            file: None,
            last: Mutex::new((Arc::new(names), None)),
        }
    }

    fn now(&self) -> (Names, Option<String>) {
        let mut last = self.last.lock().unwrap();
        if let Some(file) = &self.file {
            match read(file) {
                Ok(names) => *last = (names, None),
                Err(why) => {
                    if last.1.as_ref() != Some(&why) {
                        tracing::warn!(%why, "the last good `followed` lines stay in force");
                    }
                    last.1 = Some(why);
                }
            }
        }
        last.clone()
    }

    pub fn has(&self, repo: &str) -> bool {
        self.now().0.contains(repo)
    }

    pub fn check(&self) -> Check {
        if !self.set {
            return Check::warn(
                NAME,
                "landing_settings is not set: every repository counts as served",
                "set landing_settings in [forge] to the root-owned landing settings, and start the adaptor again",
            );
        }
        let (names, wrong) = self.now();
        let names = names.iter().map(String::as_str).collect::<Vec<_>>();
        let names = match names[..] {
            [] => "none".to_owned(),
            _ => names.join(", "),
        };
        match wrong {
            None => Check::ok(NAME, names),
            Some(why) => Check::warn(
                NAME,
                format!("{names}, as last read: {why}"),
                "correct the landing settings, or let the adaptor read them",
            ),
        }
    }
}

fn read(file: &std::path::Path) -> Result<Names, String> {
    let github: Github = settings::load_from(file, "github").map_err(|e| {
        // Only the first line: the rest of a parse error quotes the file.
        let why = e.to_string();
        why.lines().next().unwrap_or_default().to_owned()
    })?;
    let followed = github.gate.into_iter().filter(|(_, gate)| gate.followed);
    Ok(Arc::new(followed.map(|(repo, _)| repo).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::Level;
    use serde_json::Value;

    fn example(text: &str) -> String {
        toml::to_string(&serde_json::from_str::<Value>(text).unwrap()).unwrap()
    }

    macro_rules! contract {
        ($name:literal) => {
            example(include_str!(concat!(
                "../../../../contracts/lander/file.lander.landing.v1.examples/",
                $name,
                ".json"
            )))
        };
    }

    #[test]
    fn the_line_is_read_again_and_a_bad_file_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("landing.toml");
        let name = path.to_str();
        assert!(Followed::open(name).is_err());
        std::fs::write(&path, contract!("bad/followed-text")).unwrap();
        assert!(Followed::open(name).is_err());
        std::fs::write(&path, contract!("ok/followed-beside-served")).unwrap();
        let followed = Followed::open(name).unwrap();
        let both = || (followed.has("hgl-ai"), followed.has("hgl_std"));
        assert_eq!(both(), (true, false));
        assert_eq!(followed.check().level, Level::Ok);
        assert_eq!(followed.check().detail, "hgl-ai");
        for bad in [contract!("bad/followed-text"), String::new(), "[".into()] {
            std::fs::write(&path, bad).unwrap();
            assert_eq!(both(), (true, false));
            let check = followed.check();
            assert_eq!(check.level, Level::Warn);
            assert!(check.detail.starts_with("hgl-ai, as last read: "));
        }
        // The owner takes the line out. An absent one means served.
        std::fs::write(&path, contract!("ok/tiers-and-bar")).unwrap();
        assert_eq!(both(), (false, false));
        assert_eq!(followed.check().detail, "none");
    }

    #[test]
    fn without_the_setting_every_repository_is_served_and_health_says_so() {
        let followed = Followed::open(None).unwrap();
        assert!(!followed.has("hgl-ai"));
        assert_eq!(followed.check().level, Level::Warn);
        assert!(Followed::open(Some("landing.toml")).is_err());
    }
}
