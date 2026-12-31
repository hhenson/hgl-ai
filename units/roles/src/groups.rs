//! The command groups of the installed `hgl-ai` that a prompt may name (hgl-ai#7236).
//! `hgl-ai help --json` gives them, once for each turn. It lists what is registered, so
//! that same `hgl-ai` is then asked to start the program of each group.
use crate::{
    Env,
    job::Job,
    launch,
    redact::{redact, single_line},
    soft_limit::Control,
};
use anyhow::{Context as _, Result, bail};
use futures::future::join_all;
use serde_json::Value;
use std::process::Output;

/// The groups of other units whose commands the prompts name, and which an install can lack.
pub const NAMED: [&str; 3] = ["build", "test", "issues"];

/// The errors with which `hgl-ai` ends a command without its unit.
const REFUSALS: [&str; 3] = ["no program", "unknown group", "group of two units"];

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

/// Whether the unit of a group was started for `hgl-ai GROUP --help --json`. Any answer of the
/// unit will do: not each of them knows `--help`. A refusal of `hgl-ai` itself, which reads the
/// install again, is none, and neither is an end by a signal.
pub fn started(asked: &Result<Output>) -> bool {
    asked.as_ref().is_ok_and(|out| {
        let said: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        let refused = said["error"]
            .as_str()
            .is_some_and(|e| REFUSALS.contains(&e));
        out.status.success() || (out.status.code().is_some() && !refused)
    })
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
                unread: Some(single_line(&redact(&why), 300)),
            },
        }
    }

    /// Drop each group that is listed and that `starts` finds without a program. It asks for
    /// them at once, and for none that is missing already.
    async fn check<F: Future<Output = bool>>(mut self, starts: impl Fn(&'static str) -> F) -> Self {
        let listed: Vec<_> = NAMED.into_iter().filter(|group| self.has(group)).collect();
        let started = join_all(listed.iter().map(|group| starts(group))).await;
        let dropped = listed
            .into_iter()
            .zip(started)
            .filter(|(_, started)| !started);
        self.missing.extend(dropped.map(|(group, _)| group));
        self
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
    let probe = async {
        let help = launch::help(env, &stop).await;
        let groups = Groups::of(help.map_err(|e| e.to_string()));
        let starts = async |group| started(&launch::group(env, group, &stop).await);
        groups.check(starts).await
    };
    let groups = control.step(probe).await;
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
    use crate::{
        child::{self, Stop},
        limits::HELP_ANSWER,
    };
    use serde_json::json;
    use std::{
        cell::RefCell, os::unix::process::ExitStatusExt as _, process::ExitStatus, time::Duration,
    };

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
            "groups":[{"group":"build","unit":"builder"},{"group":"issue","unit":"roles"},
                {"group":"issues","unit":"forge"}],
            "conflicts":[{"group":"test","units":["a","b"]}]
        })));
        assert!(groups.has("build") && groups.has("issues") && !groups.has("test"));
        let text = "- `hgl-ai test log RUN`\n- `hgl-ai issue new`\n- `hgl-ai build log ID`\n";
        let kept = "- `hgl-ai issue new`\n- `hgl-ai build log ID`\n";
        assert_eq!(groups.named(text), kept);
        assert_eq!(groups.told(&["issues", "build"]), "");
    }

    fn out(code: i32, stdout: &str) -> Result<Output> {
        Ok(Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.into(),
            stderr: Vec::new(),
        })
    }

    #[test]
    fn a_refusal_of_the_unit_counts_as_started_and_one_of_the_program_does_not() {
        assert!(started(&out(0, r#"{"help":"x"}"#)));
        assert!(started(&out(2, "")));
        assert!(started(&out(1, r#"{"error":"unknown build command"}"#)));
        for error in ["no program", "unknown group", "group of two units"] {
            let said = json!({"error":error,"group":"build"}).to_string();
            assert!(!started(&out(1, &said)), "{error}");
        }
        // SIGKILL, before it said anything.
        let killed = Output {
            status: ExitStatus::from_raw(9),
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        assert!(!started(&Ok(killed)));
        assert!(!started(&Err(anyhow::anyhow!("no answer within 10s"))));
    }

    #[tokio::test]
    async fn only_a_listed_group_is_asked_for_its_program() {
        let rows = json!({"groups":[{"group":"build"},{"group":"test"}]});
        let asked = RefCell::new(vec![]);
        let starts = async |group| {
            asked.borrow_mut().push(group);
            group != "test"
        };
        let groups = Groups::of(Ok(rows)).check(starts).await;
        assert_eq!(*asked.borrow(), ["build", "test"]);
        assert!(groups.has("build") && !groups.has("test") && !groups.has("issues"));

        // Where the list failed, nothing more of the install is touched.
        asked.borrow_mut().clear();
        let groups = Groups::of(Err("no answer".into())).check(starts).await;
        assert!(asked.borrow().is_empty() && !groups.has("build"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_list_that_never_comes_ends_by_its_setting_and_the_prompt_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let env = Env::from([
            (
                "HGL_AI_HOST_FILE".into(),
                dir.path().join("host.toml").into(),
            ),
            ("XDG_STATE_HOME".into(), dir.path().into()),
        ]);
        std::fs::write(
            dir.path().join("host.toml"),
            "[roles]\nhelp_answer = \"20s\"\n",
        )
        .unwrap();
        let stop = Stop::new(&env);
        let ends = child::over(&stop, Some(&HELP_ANSWER));
        tokio::pin!(ends);
        assert!(futures::poll!(&mut ends).is_pending());
        tokio::time::advance(Duration::from_secs(19)).await;
        assert!(futures::poll!(&mut ends).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        let told = Groups::of(Err(ends.await)).told(&NAMED);
        let why = "could not be read (no answer within 20s: [roles] help_answer is 20s)";
        assert!(told.contains(why), "{told}");
    }

    #[test]
    fn a_conflict_keeps_the_list_and_a_failure_keeps_its_reason() {
        let conflict = json!({"groups":[{"group":"build","unit":"builder"}],
            "conflicts":[{"group":"test","units":["a","b"]}]});
        let taken = listed(false, conflict.to_string().as_bytes()).unwrap();
        assert_eq!(taken, conflict);
        let failed = json!({"groups":[],"message":"cannot read installed units:\nbad unit.toml"});
        let why = listed(false, failed.to_string().as_bytes()).unwrap_err();
        let told = Groups::of(Err(why.to_string())).told(&NAMED);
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
