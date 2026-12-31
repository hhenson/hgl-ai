//! The command groups of the installed `hgl-ai` that a prompt may name (hgl-ai#7236).
//! `hgl-ai help --json` gives them, once for each turn. It lists what is registered, so the
//! role looks for each unit's program too.
use crate::{
    Env, health,
    job::Job,
    launch,
    redact::{redact, single_line},
    soft_limit::Control,
};
use anyhow::{Context as _, Result, bail};
use serde_json::Value;
use std::ffi::OsStr;

/// The groups of other units whose commands the prompts name, and which an install can lack.
pub const NAMED: [&str; 3] = ["build", "test", "issues"];

/// The answer of `hgl-ai help --json`. It exits 1 where two units claim one group, and that
/// list is whole. It does so too where it cannot read the install, with the reason in
/// `message` and no group.
pub fn listed(ok: bool, stdout: &[u8]) -> Result<Value> {
    let help: Value = serde_json::from_slice(stdout).context("bad answer of hgl-ai help")?;
    let conflicts = help["conflicts"].as_array().is_some_and(|c| !c.is_empty());
    if !ok && !conflicts {
        bail!(
            "{}",
            help["message"].as_str().unwrap_or("hgl-ai help failed")
        );
    }
    Ok(help)
}

/// What the installed `hgl-ai` lacks of [`NAMED`]. The default lacks nothing.
#[derive(Default)]
pub struct Groups {
    missing: Vec<&'static str>,
    /// Why the list could not be read. All of them are missing then.
    unread: Option<String>,
}

impl Groups {
    /// A group that two units claim is in `conflicts`, and none of its commands answers.
    /// Nor does one of a unit without its program, which `runs` tells by the unit's name.
    pub fn of(help: Result<Value, String>, runs: impl Fn(&str) -> bool) -> Self {
        let help = help.and_then(|v| match v["groups"].as_array() {
            Some(rows) => Ok(rows.clone()),
            None => Err("it has no groups".to_owned()),
        });
        match help {
            Ok(rows) => {
                let answers = |name: &str| {
                    let row = rows.iter().find(|row| row["group"] == name);
                    row.and_then(|row| row["unit"].as_str()).is_some_and(&runs)
                };
                let named = NAMED.into_iter();
                Self {
                    missing: named.filter(|name| !answers(name)).collect(),
                    unread: None,
                }
            }
            Err(why) => Self {
                missing: NAMED.to_vec(),
                unread: Some(single_line(&redact(&why), 300)),
            },
        }
    }

    pub fn has(&self, group: &str) -> bool {
        !self.missing.contains(&group)
    }

    /// `text` of the role without each line that names a command of a missing group.
    pub fn named(&self, text: &str) -> String {
        let missing: Vec<_> = self
            .missing
            .iter()
            .map(|group| format!("hgl-ai {group} "))
            .collect();
        text.split_inclusive('\n')
            .filter(|line| !missing.iter().any(|command| line.contains(command)))
            .collect()
    }

    /// One line on those of `groups` that are missing, or nothing.
    pub fn told(&self, groups: &[&str]) -> String {
        let missing: Vec<_> = groups
            .iter()
            .filter(|group| !self.has(group))
            .map(|group| format!("`hgl-ai {group}`"))
            .collect();
        if missing.is_empty() {
            return String::new();
        }
        let missing = missing.join(", ");
        match &self.unread {
            None => format!(
                "Missing in the `hgl-ai` that is installed here: {missing}. Do not try them. That is a fault of the host and none of the task.\n"
            ),
            Some(why) => format!(
                "Which commands the `hgl-ai` that is installed here has could not be read ({why}), so take these as missing: {missing}. That is a fault of the host and none of the task.\n"
            ),
        }
    }
}

/// Read them for the prompt of this turn. A failure holds up nothing.
pub async fn read(env: &Env, j: &Job, control: &mut Control<'_>) {
    // The next step would forget an end that came before.
    if control.ended().is_some() {
        return;
    }
    let stop = control.stop.clone();
    let help = control.step(launch::help(env, &stop)).await;
    let root = health::root_on_path(env.get(OsStr::new("PATH")).map(|path| path.as_os_str()));
    let runs = |unit: &str| root.as_deref().is_some_and(|root| health::runs(root, unit));
    let groups = Groups::of(help.map_err(|e| e.to_string()), runs);
    let missing = groups.told(&NAMED);
    if !missing.is_empty() {
        tracing::warn!("{}", missing.trim_end());
    }
    // The turn runs once, so nothing was set before.
    let _ = j.groups.set(groups);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_failed_or_strange_answer_lists_nothing_and_says_why() {
        for (help, why) in [
            (Err("no such\nprogram".to_owned()), "no such"),
            (Ok(json!({"error":"x"})), "it has no groups"),
        ] {
            let groups = Groups::of(help, |_| true);
            assert!(NAMED.iter().all(|group| !groups.has(group)));
            let told = groups.told(&NAMED);
            assert!(
                told.contains(why) && told.contains("`hgl-ai issues`"),
                "{told}"
            );
            assert_eq!(told.lines().count(), 1, "{told}");
        }
    }

    #[test]
    fn a_group_in_conflict_is_missing_and_a_like_name_is_another() {
        let groups = Groups::of(
            Ok(json!({
                "groups":[{"group":"build","unit":"builder"},{"group":"issue","unit":"roles"},
                    {"group":"issues","unit":"forge"}],
                "conflicts":[{"group":"test","units":["a","b"]}]
            })),
            |_| true,
        );
        assert!(groups.has("build") && groups.has("issues") && !groups.has("test"));
        let text = "- `hgl-ai test log RUN`\n- `hgl-ai issue new`\n- `hgl-ai build log ID`\n";
        let kept = "- `hgl-ai issue new`\n- `hgl-ai build log ID`\n";
        assert_eq!(groups.named(text), kept);
        assert_eq!(groups.told(&["issues", "build"]), "");
    }

    #[test]
    fn a_registered_unit_without_its_program_is_missing() {
        let rows = json!([{"group":"build","unit":"builder"},{"group":"test","unit":"tester"},
            {"group":"issues","unit":"forge"}]);
        let groups = Groups::of(Ok(json!({"groups":rows})), |unit| unit != "tester");
        assert!(groups.has("build") && groups.has("issues") && !groups.has("test"));
    }

    #[test]
    fn a_conflict_keeps_the_list_and_a_failure_keeps_its_reason() {
        let conflict = json!({"groups":[{"group":"build","unit":"builder"}],
            "conflicts":[{"group":"test","units":["a","b"]}]});
        let taken = listed(false, conflict.to_string().as_bytes()).unwrap();
        assert_eq!(taken, conflict);
        let failed = json!({"groups":[],"message":"cannot read installed units:\nbad unit.toml"});
        let why = listed(false, failed.to_string().as_bytes()).unwrap_err();
        let told = Groups::of(Err(why.to_string()), |_| true).told(&NAMED);
        assert!(
            told.contains("could not be read") && told.contains("bad unit.toml"),
            "{told}"
        );
        assert_eq!(told.lines().count(), 1, "{told}");
        assert!(listed(false, br#"{"groups":[]}"#).is_err());
        assert!(listed(true, br#"{"groups":[],"conflicts":[]}"#).is_ok());
        assert!(listed(true, b"no JSON").is_err());
    }
}
