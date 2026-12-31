//! The steps that a Ready's test run left out as they are for another OS (hgl-ai#7376). The
//! tester gives no row for them. They are read from the `tests.toml` of the tested head.
use crate::{Trees, job::Item, redact::single_line, target};
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

const SYSTEMS: [&str; 3] = ["linux", "macos", "windows"];

#[derive(Deserialize)]
struct Tests {
    #[serde(default)]
    step: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    name: String,
    /// One command, or a table with one for each OS or `default`.
    run: toml::Value,
    platforms: Option<Vec<String>>,
    on: Option<Vec<String>>,
}

impl Step {
    fn applies(&self, os: &str) -> bool {
        let listed = self.platforms.as_ref();
        listed.is_none_or(|all| all.iter().any(|p| p == os))
            && self
                .run
                .as_table()
                .is_none_or(|each| each.contains_key(os) || each.contains_key("default"))
    }

    /// Whether a Ready runs it on any OS: not one of the night or left to the train.
    fn of_ready(&self) -> bool {
        self.on.as_ref().is_none_or(|on| {
            let has = |name: &str| on.iter().any(|t| t == name);
            has("pull-request") || (!has("train") && on.iter().any(|t| t != "nightly"))
        })
    }
}

/// Whether `item` is the result of the release tests of a Ready.
pub fn is_result(item: &Item) -> bool {
    let matched = item.matched.as_ref();
    item.note["env"]["kind"] == "note.test"
        && item.note["body"]["kind"] == "release"
        && matched.is_some_and(|m| m["kind"] == "build" && m["purpose"] == "ready")
}

/// The line for the Ready result among `items`. `unit` is what the journal has of that Ready:
/// its head and its unit. A result is shown without the line where the file cannot be read.
pub fn of(trees: &Trees, items: &[Item], unit: Option<&(String, String)>) -> Option<String> {
    let (head, unit) = unit?;
    let note = &items.iter().find(|i| is_result(i))?.note;
    let stated = [&note["body"]["head"], &note["env"]["about"]["head"]];
    let tested = stated.into_iter().find_map(Value::as_str)?;
    let os = note["body"]["platform"].as_str()?;
    if tested != head {
        return None;
    }
    let read = || match target::tests_at(trees, head, unit)? {
        Some(text) => line(&text, os),
        None => Ok(None),
    };
    read().unwrap_or_else(|e| {
        tracing::warn!("the steps for another platform are not named: {e:#}");
        None
    })
}

fn line(text: &str, os: &str) -> Result<Option<String>> {
    // The parser quotes the line that it refuses, so its text is not told.
    let tests: Tests = toml::from_str(text).ok().context("unusable tests.toml")?;
    let steps = tests.step.iter();
    let named: Vec<_> = steps
        .filter(|step| step.of_ready() && !step.applies(os))
        .filter_map(|step| {
            let on: Vec<_> = SYSTEMS.into_iter().filter(|os| step.applies(os)).collect();
            let name = single_line(&step.name, 80);
            (!on.is_empty()).then(|| format!("{name}, {}", on.join(" or ")))
        })
        .collect();
    Ok((!named.is_empty()).then(|| format!("Not run here: {}.", named.join("; "))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_for_another_platform_is_named_with_its_platform() {
        let text = r#"
            repo = "demo"
            [[step]]
            name = "unit"
            run = "unit"
            [[step]]
            name = "check-lists-pins"
            run = "pins"
            platforms = ["linux"]
            [[step]]
            name = "shell"
            run = { linux = "a", windows = "b" }
            [[step]]
            name = "gate"
            run = "gate"
            platforms = ["linux"]
            on = ["train", "main"]
            [[step]]
            name = "night"
            run = "night"
            platforms = ["linux"]
            on = ["nightly"]
            [[step]]
            name = "pull"
            run.default = "pull"
            platforms = ["macos"]
            on = ["pull-request", "train"]
        "#;
        let on = |os| line(text, os).unwrap();
        assert_eq!(
            on("macos").unwrap(),
            "Not run here: check-lists-pins, linux; shell, linux or windows."
        );
        assert_eq!(on("linux").unwrap(), "Not run here: pull, macos.");
        assert_eq!(line("[[step]]\nname='a'\nrun='a'", "linux").unwrap(), None);
        let why = line("secret", "linux").unwrap_err().to_string();
        assert_eq!(why, "unusable tests.toml");
    }
}
