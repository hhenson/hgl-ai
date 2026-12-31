//! The command groups of the installed `hgl-ai` that a prompt may name (hgl-ai#7236).
//! `hgl-ai help --json` gives them, once for each turn.
use crate::{Env, job::Job, launch, redact::single_line, soft_limit::Control};
use serde_json::Value;

/// The groups of other units whose commands the prompts name, and which an install can lack.
pub const NAMED: [&str; 3] = ["build", "test", "issues"];

/// What the installed `hgl-ai` lacks of [`NAMED`]. The default lacks nothing.
#[derive(Default)]
pub struct Groups {
    missing: Vec<&'static str>,
    /// Why the list could not be read. All of them are missing then.
    unread: Option<String>,
}

impl Groups {
    /// A group that two units claim is in `conflicts`, and none of its commands answers.
    pub fn of(help: Result<Value, String>) -> Self {
        let help = help.and_then(|v| match v["groups"].as_array() {
            Some(rows) => Ok(rows.clone()),
            None => Err("it has no groups".to_owned()),
        });
        match help {
            Ok(rows) => Self {
                missing: NAMED
                    .into_iter()
                    .filter(|name| rows.iter().all(|row| row["group"] != *name))
                    .collect(),
                unread: None,
            },
            Err(why) => Self {
                missing: NAMED.to_vec(),
                unread: Some(single_line(&why, 300)),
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
    let groups = Groups::of(help.map_err(|e| e.to_string()));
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
            let groups = Groups::of(help);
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
        let groups = Groups::of(Ok(json!({
            "groups":[{"group":"build"},{"group":"issue"},{"group":"issues"}],
            "conflicts":[{"group":"test","units":["a","b"]}]
        })));
        assert!(groups.has("build") && groups.has("issues") && !groups.has("test"));
        let text = "- `hgl-ai test log RUN`\n- `hgl-ai issue new`\n- `hgl-ai build log ID`\n";
        let kept = "- `hgl-ai issue new`\n- `hgl-ai build log ID`\n";
        assert_eq!(groups.named(text), kept);
        assert_eq!(groups.told(&["issues", "build"]), "");
    }
}
