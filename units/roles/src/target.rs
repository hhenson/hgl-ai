//! The unit and the platform that a Ready build is for (hgl-ai#2676). The platforms come
//! from the unit's `unit.toml`, read as data: nothing of a recipe runs here.
use crate::{Trees, job::matches};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{io::Read, path::Path};

/// A `unit.toml` is a page of text.
const MAX: u64 = 1 << 16;

/// What the worker chose. The platform waits for the head that the round end pushed.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub unit: String,
    os: Option<String>,
}

/// One entry of `platforms`, such as `linux-x86_64`.
#[derive(Clone, Debug, PartialEq)]
pub struct Platform {
    os: String,
    cpu: String,
}

impl Platform {
    /// This host's. The role runs on the host of its binding.
    pub fn local() -> Self {
        Self {
            os: std::env::consts::OS.into(),
            cpu: match std::env::consts::ARCH {
                "aarch64" => "arm64",
                arch => arch,
            }
            .into(),
        }
    }

    fn parse(text: &str) -> Result<Self> {
        ensure!(
            matches(text, r"^(linux|macos|windows)-(x86_64|arm64)$"),
            "its unit.toml lists an unknown platform"
        );
        let (os, cpu) = text.split_once('-').unwrap();
        Ok(Self {
            os: os.into(),
            cpu: cpu.into(),
        })
    }

    /// The processor as `req.builder.run` names it.
    fn arch(&self) -> &str {
        match self.cpu.as_str() {
            "arm64" => "aarch64",
            cpu => cpu,
        }
    }
}

impl std::fmt::Display for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", self.os, self.cpu)
    }
}

/// The local platform where the unit has it, else the first one listed. An OS that was
/// asked for limits both.
fn select(text: &str, os: Option<&str>, local: &Platform) -> Result<Platform> {
    #[derive(serde::Deserialize)]
    struct Unit {
        platforms: Vec<String>,
    }
    // The parser's own error quotes the file.
    let unit: Unit = toml::from_str(text)
        .ok()
        .context("its unit.toml lists no platforms")?;
    let listed = unit
        .platforms
        .iter()
        .map(|p| Platform::parse(p))
        .collect::<Result<Vec<_>>>()?;
    let mut fit = listed
        .iter()
        .filter(|p| os.is_none_or(|os| p.os == os))
        .peekable();
    let Some(first) = fit.peek().copied() else {
        let all: Vec<_> = listed.iter().map(ToString::to_string).collect();
        bail!(
            "it has no {} platform, only: {}",
            os.unwrap_or("build"),
            all.join(", ")
        );
    };
    Ok(fit.find(|p| *p == local).unwrap_or(first).clone())
}

impl Choice {
    pub fn new(unit: Option<String>, os: Option<String>, repo: &str) -> Result<Self> {
        let unit = unit.unwrap_or_else(|| repo.to_owned());
        ensure!(
            matches(&unit, r"^[a-z][a-z0-9-]{0,31}$"),
            "name the build unit with --unit"
        );
        ensure!(
            matches!(os.as_deref(), None | Some("linux" | "macos" | "windows")),
            "--platform is linux, macos or windows"
        );
        Ok(Self { unit, os })
    }

    /// The fields of the request, from the unit's `unit.toml` where it has one. A
    /// repository's own build has none, and names a platform only where asked.
    fn build(&self, text: Option<&str>, repo: &str, local: &Platform) -> Result<Value> {
        let unit = &self.unit;
        let mut body = json!({"unit":unit});
        match text {
            Some(text) => {
                let target = select(text, self.os.as_deref(), local)
                    .with_context(|| format!("no Ready build of {unit}"))
                    .map_err(|e| anyhow::anyhow!("{e:#}"))?;
                body["platform"] = json!(target.os);
                body["arch"] = json!(target.arch());
            }
            None => {
                ensure!(
                    unit == repo,
                    "no Ready build of {unit}: there is no units/{unit}/unit.toml"
                );
                if let Some(os) = &self.os {
                    body["platform"] = json!(os);
                }
            }
        }
        Ok(body)
    }

    /// What the checkout would give now, so that the model can correct its choice.
    pub fn check(&self, trees: &Trees, repo: &str) -> Result<Value> {
        let text = in_checkout(&trees.checkout, &self.unit)?;
        self.build(text.as_deref(), repo, &Platform::local())
    }

    /// The build at `head`, whatever the checkout holds by now.
    pub fn at(&self, trees: &Trees, head: &str, repo: &str) -> Result<Value> {
        let text = in_commit(trees, head, &self.unit)?;
        self.build(text.as_deref(), repo, &Platform::local())
    }
}

/// The model can write the checkout: never follow a link or wait on a FIFO.
fn in_checkout(checkout: &Path, unit: &str) -> Result<Option<String>> {
    use rustix::{
        fs::{Mode, OFlags, open, openat},
        io::Errno,
    };
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mut at = open(checkout, flags | OFlags::DIRECTORY, Mode::empty())?;
    for (name, kind) in [
        ("units", OFlags::DIRECTORY),
        (unit, OFlags::DIRECTORY),
        ("unit.toml", OFlags::empty()),
    ] {
        at = match openat(&at, name, flags | kind, Mode::empty()) {
            Ok(next) => next,
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => bail!("cannot read units/{unit}/unit.toml: {e}"),
        };
    }
    let file = std::fs::File::from(at);
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX,
        "units/{unit}/unit.toml is not a plain small file"
    );
    let mut text = String::new();
    file.take(MAX).read_to_string(&mut text)?;
    Ok(Some(text))
}

fn in_commit(trees: &Trees, head: &str, unit: &str) -> Result<Option<String>> {
    let path = format!("units/{unit}/unit.toml");
    let row = trees
        .git
        .run(&trees.checkout, ["ls-tree", "-l", head, "--", &path])?;
    let fields: Vec<_> = row.split_whitespace().collect();
    let [mode, _, blob, size, _] = fields[..] else {
        ensure!(fields.is_empty(), "cannot read {path} at {head}");
        return Ok(None);
    };
    ensure!(
        mode.starts_with("100") && size.parse::<u64>().is_ok_and(|n| n <= MAX),
        "{path} is not a plain small file"
    );
    Ok(Some(
        trees.git.run(&trees.checkout, ["cat-file", "blob", blob])?,
    ))
}

/// How this worker asks for its Ready build, for the prompt.
pub enum Ask {
    /// The repository has no units.
    Plain,
    /// The unit is the worker's to name.
    Units(Platform),
    /// The one unit that the task's branch has changed, and its platform.
    Unit(String, Platform),
}

impl Ask {
    pub fn of(trees: &Trees) -> Result<Self> {
        Self::on(trees, Platform::local())
    }

    fn on(trees: &Trees, local: Platform) -> Result<Self> {
        let git = |args: &[&str]| trees.git.output(&trees.checkout, args);
        let head = trees.head()?;
        let files = git(&["ls-tree", "-r", "-z", "--name-only", &head, "--", "units"])?;
        let units: Vec<_> = files
            .stdout
            .split('\0')
            .filter_map(|path| path.strip_prefix("units/")?.strip_suffix("/unit.toml"))
            .filter(|unit| matches(unit, r"^[a-z][a-z0-9-]{0,31}$"))
            .collect();
        if units.is_empty() {
            return Ok(Self::Plain);
        }
        // Without main in the clone nothing is known of the branch's own changes.
        let range = format!("origin/main...{head}");
        let changed = git(&["diff", "--name-only", "--no-renames", "-z", &range, "--"])?;
        let mut touched: Vec<_> = changed
            .stdout
            .split('\0')
            .filter_map(|path| path.strip_prefix("units/")?.split_once('/'))
            .map(|(unit, _)| unit)
            .collect();
        touched.dedup();
        if changed.ok
            && let [unit] = touched[..]
            && units.contains(&unit)
            && let Some(text) = in_commit(trees, &head, unit)?
            && let Ok(target) = select(&text, None, &local)
        {
            return Ok(Self::Unit(unit.into(), target));
        }
        Ok(Self::Units(local))
    }

    pub fn text(&self) -> String {
        let send = |args: &str| format!("`hgl-ai note send --kind ready{args} --body-file -`");
        match self {
            Self::Plain => format!("Ask with {}, the body on stdin.", send("")),
            Self::Units(local) => format!(
                "Ask with {}, the body on stdin. UNIT is the directory under `units/` that you changed, and its `unit.toml` lists its platforms. Without `--platform` the build is on {local} where the unit lists that, and else on the first one listed. For a change outside `units/` leave out both.",
                send(" --unit UNIT [--platform linux|macos|windows]")
            ),
            Self::Unit(unit, target) => format!(
                "Your branch changes the unit `{unit}`. Ask with {}, the body on stdin. That build is on {target}. Name another OS only where `units/{unit}/unit.toml` lists it.",
                send(&format!(" --unit {unit} --platform {}", target.os))
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HUB_ONLY: &str = "platforms = [\"linux-x86_64\", \"linux-arm64\"]";
    const BOTH: &str = "platforms = [\"linux-x86_64\", \"linux-arm64\", \"macos-arm64\"]";

    fn build(text: Option<&str>, unit: Option<&str>, os: Option<&str>, local: &str) -> Value {
        let choice = Choice::new(unit.map(Into::into), os.map(Into::into), "demo").unwrap();
        match choice.build(text, "demo", &Platform::parse(local).unwrap()) {
            Ok(body) => body,
            Err(e) => json!(e.to_string()),
        }
    }

    #[test]
    fn a_unit_builds_on_this_host_or_the_first_platform_it_lists() {
        for (text, os, local, platform, arch) in [
            (HUB_ONLY, None, "linux-x86_64", "linux", "x86_64"),
            (HUB_ONLY, None, "linux-arm64", "linux", "aarch64"),
            // A Mac that changes a unit of the hub host alone.
            (HUB_ONLY, None, "macos-arm64", "linux", "x86_64"),
            (HUB_ONLY, Some("linux"), "macos-arm64", "linux", "x86_64"),
            (HUB_ONLY, Some("linux"), "linux-arm64", "linux", "aarch64"),
            (BOTH, None, "macos-arm64", "macos", "aarch64"),
            (BOTH, None, "macos-x86_64", "linux", "x86_64"),
            (BOTH, Some("macos"), "linux-x86_64", "macos", "aarch64"),
            (BOTH, Some("macos"), "macos-x86_64", "macos", "aarch64"),
            (BOTH, Some("linux"), "macos-arm64", "linux", "x86_64"),
        ] {
            assert_eq!(
                build(Some(text), Some("coordinator"), os, local),
                json!({"unit":"coordinator","platform":platform,"arch":arch}),
                "{os:?} on {local}"
            );
        }
    }

    #[test]
    fn a_choice_that_the_unit_does_not_have_is_refused_with_what_it_has() {
        let refused = |text, os| {
            let why = build(text, Some("coordinator"), os, "macos-arm64");
            why.as_str().expect("refused").to_owned()
        };
        let why = refused(Some(HUB_ONLY), Some("macos"));
        assert!(
            why.contains("no macos platform, only: linux-x86_64, linux-arm64"),
            "{why}"
        );
        assert!(refused(None, None).contains("no units/coordinator/unit.toml"));
        for text in [
            "platforms = []",
            "name = \"secret\"",
            "platforms = [\"plan9-mips\"]",
            "platforms = secret",
        ] {
            let why = refused(Some(text), None);
            assert!(!why.contains("secret") && !why.contains("plan9"), "{why}");
        }
    }

    #[test]
    fn a_repository_without_the_unit_keeps_its_own_build() {
        let on = |unit, os| build(None, unit, os, "macos-arm64");
        assert_eq!(on(None, None), json!({"unit":"demo"}));
        assert_eq!(on(Some("demo"), None), json!({"unit":"demo"}));
        assert_eq!(
            on(None, Some("linux")),
            json!({"unit":"demo","platform":"linux"})
        );
        assert_eq!(
            build(Some(BOTH), None, None, "macos-arm64"),
            json!({"unit":"demo","platform":"macos","arch":"aarch64"})
        );
        for (unit, os) in [
            (Some("../demo"), None),
            (Some(""), None),
            (None, Some("mac")),
            (None, Some("auto")),
            (None, Some("linux-x86_64")),
            (None, Some("")),
        ] {
            assert!(Choice::new(unit.map(Into::into), os.map(Into::into), "demo").is_err());
        }
    }

    #[test]
    fn the_checkouts_unit_file_is_read_without_links() {
        let dir = tempfile::tempdir().unwrap();
        let read = || in_checkout(dir.path(), "a");
        assert_eq!(read().unwrap(), None);
        let unit = dir.path().join("units/a");
        std::fs::create_dir_all(&unit).unwrap();
        assert_eq!(read().unwrap(), None);
        let file = unit.join("unit.toml");
        std::fs::write(&file, HUB_ONLY).unwrap();
        assert_eq!(read().unwrap().as_deref(), Some(HUB_ONLY));
        std::fs::write(&file, " ".repeat(MAX as usize + 1)).unwrap();
        assert!(read().is_err());
        std::fs::remove_file(&file).unwrap();
        let secret = dir.path().join("secret");
        std::fs::write(&secret, "x").unwrap();
        std::os::unix::fs::symlink(&secret, &file).unwrap();
        assert!(read().is_err());
    }

    #[test]
    fn the_prompt_names_the_unit_and_platform_where_they_are_known() {
        let at = |p| Platform::parse(p).unwrap();
        let text = Ask::Unit("coordinator".into(), at("linux-x86_64")).text();
        assert!(
            text.contains(
                "`hgl-ai note send --kind ready --unit coordinator --platform linux --body-file -`"
            ) && text.contains("on linux-x86_64"),
            "{text}"
        );
        let text = Ask::Units(at("macos-arm64")).text();
        assert!(
            text.contains("--unit UNIT") && text.contains("macos-arm64"),
            "{text}"
        );
        assert!(!Ask::Plain.text().contains("--unit"));
    }
}
