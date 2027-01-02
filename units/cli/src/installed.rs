//! Read file.unit.v1 once per installed unit. Help and dispatch use the same index.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize)]
pub struct Unit {
    pub name: String,
    job: String,
    platforms: Vec<String>,
    #[serde(default)]
    provides: Vec<String>,
    #[serde(default)]
    consumes: Vec<String>,
    #[serde(default)]
    commands: BTreeSet<String>,
    #[serde(default)]
    settings: Vec<String>,
    // Only some installations record a version.
    version: Option<toml::Value>,
}

impl Unit {
    pub fn parse(text: &str) -> Result<Self, String> {
        static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[a-z][a-z0-9-]*$").unwrap());
        static PLATFORM: LazyLock<Regex> =
            LazyLock::new(|| Regex::new("^(linux|macos|windows)-(x86_64|arm64)$").unwrap());
        static ID: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^[a-z][a-z0-9_-]*(\.[a-z][a-z0-9_-]*)*\.v[1-9][0-9]*$").unwrap()
        });
        static SETTING: LazyLock<Regex> =
            LazyLock::new(|| Regex::new("^[a-z][a-z0-9_]*$").unwrap());

        let unit: Self = toml::from_str(text).map_err(|e| e.message().to_owned())?;
        if unit.name.len() > 32
            || !NAME.is_match(&unit.name)
            || unit.job.is_empty()
            || !unit.commands.iter().all(|s| NAME.is_match(s))
            || !unit.platforms.iter().all(|s| PLATFORM.is_match(s))
            || !unit
                .provides
                .iter()
                .chain(&unit.consumes)
                .all(|s| ID.is_match(s))
            || !unit.settings.iter().all(|s| SETTING.is_match(s))
        {
            return Err("invalid file.unit.v1".into());
        }
        Ok(unit)
    }
}

#[derive(Default)]
pub struct Installed(BTreeMap<String, Vec<Rc<Unit>>>);

impl Installed {
    pub fn read(root: &Path) -> io::Result<Self> {
        let mut installed = Self::default();
        let entries = match std::fs::read_dir(root.join("units")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(installed),
            result => result?,
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path().join("unit.toml");
            let text = match std::fs::read_to_string(&path) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue;
                }
                result => result?,
            };
            let unit = Unit::parse(&text).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {e}", path.display()),
                )
            })?;
            if entry.file_name() != unit.name.as_str() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: unit name differs from its directory", path.display()),
                ));
            }
            installed.add(unit);
        }
        Ok(installed)
    }

    fn add(&mut self, unit: Unit) {
        let unit = Rc::new(unit);
        for group in &unit.commands {
            let owners = self.0.entry(group.clone()).or_default();
            owners.push(unit.clone());
            owners.sort_by(|a, b| a.name.cmp(&b.name));
        }
    }

    pub fn owners(&self, group: &str) -> &[Rc<Unit>] {
        self.0.get(group).map_or(&[], Vec::as_slice)
    }

    pub fn count(&self) -> usize {
        self.0.len()
    }

    /// The groups that more than one unit names, the front's own included.
    pub fn conflicts(&self) -> Vec<&str> {
        let contested = self
            .0
            .iter()
            .filter(|(group, owners)| owners.len() > 1 || built_in(group));
        contested.map(|(group, _)| group.as_str()).collect()
    }

    pub fn help(&self, json: bool) -> super::Reply {
        use clap::CommandFactory as _;
        use hgl_ai_kit::command::{EXIT_FAIL, EXIT_OK};
        use std::fmt::Write as _;

        let mut groups = Vec::new();
        let mut conflicts = Vec::new();
        let mut text = super::Cli::command().render_help().to_string();
        text.push_str("\nInstalled groups:\n");
        for (group, owners) in &self.0 {
            if let [unit] = owners.as_slice()
                && !built_in(group)
            {
                let mut row = json!({"group": group, "unit": unit.name, "job": unit.job});
                if let Some(toml::Value::String(version)) = &unit.version {
                    row["version"] = json!(version);
                }
                writeln!(text, "  {group} ({})  {}", unit.name, unit.job).unwrap();
                groups.push(row);
            } else {
                let mut units = names(owners);
                // The front owns its built-ins even without a CLI manifest.
                if built_in(group) {
                    units.push("cli");
                    units.sort_unstable();
                    units.dedup();
                }
                writeln!(text, "  {group} (conflict: {})", units.join(", ")).unwrap();
                conflicts.push(json!({"group": group, "units": units}));
            }
        }
        super::Reply {
            code: if conflicts.is_empty() {
                EXIT_OK
            } else {
                EXIT_FAIL
            },
            stdout: if json {
                json!({"groups": groups, "conflicts": conflicts}).to_string()
            } else {
                text.trim_end().to_owned()
            },
            stderr: String::new(),
        }
    }
}

pub(crate) fn built_in(group: &str) -> bool {
    super::BUILT_IN.contains(&group)
}

pub(crate) fn names(owners: &[Rc<Unit>]) -> Vec<&str> {
    owners.iter().map(|unit| unit.name.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::Unit;

    const BASE: &str = "\
name = \"seat-demo\"
job = \"Runs a demo CLI for a seat.\"
platforms = [\"linux-x86_64\"]
";

    #[test]
    fn settings_accepts_absent_empty_and_valid_keys() {
        for extra in [
            "",
            "settings = []\n",
            "settings = [\"account\", \"usage_2\", \"a\"]\n",
        ] {
            let manifest = format!("{BASE}{extra}");
            assert!(Unit::parse(&manifest).is_ok(), "{extra:?}");
        }
    }

    #[test]
    fn settings_refuses_non_list_and_malformed_keys() {
        for extra in [
            "settings = \"account\"\n",
            "settings = 1\n",
            "settings = [1]\n",
            "settings = [\"account name\"]\n",
            "settings = [\"\"]\n",
            "settings = [\"Account\"]\n",
            "settings = [\"1account\"]\n",
            "settings = [\"_account\"]\n",
            "settings = [\"account-name\"]\n",
            "settings = [\"account\\n\"]\n",
        ] {
            let manifest = format!("{BASE}{extra}");
            assert!(Unit::parse(&manifest).is_err(), "{extra:?}");
        }
    }
}
