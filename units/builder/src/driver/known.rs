//! A finding of a built-in check that main has too, in a file that the change does not
//! touch, is a fault of main or of the program, and not of the change (hgl-ai#4453).
use super::{read_log, step::StepContext};
use crate::{
    exec::{Cancel, StepSpec},
    lane::Landed,
    recipe::Step,
};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
};

/// The checks program of a build, for its steps. No recipe can set it. Its path differs in
/// each build, so the plan, which names the work, has this variable.
pub const CHECKS_ENV: &str = "HGL_AI_CHECKS";
/// "A gate is not met": the program judged, and found something (`cmd.checks.*.v1`).
const FOUND: i32 = 3;

/// What a check finds in main and no change is to blame for.
#[derive(Debug, Clone, PartialEq)]
pub struct Fault {
    pub step: String,
    /// Those that main still has, as the program gave them there.
    pub findings: Vec<Value>,
}

/// The main that a change is compared with.
#[derive(Debug, Default)]
pub struct Main {
    /// The commit that the change starts from.
    pub commit: String,
    /// The newest main that the checkout knows. It can have a fault repaired.
    pub now: String,
    /// Each path that differs from it, a renamed file by both.
    pub changed: BTreeSet<String>,
    /// The program that judges, for the result.
    pub judge: String,
    /// It, unless it is the installed one.
    pub program: Option<Landed>,
    /// What the steps of the build met.
    pub met: Mutex<Vec<Fault>>,
}

/// What a finding is known by. Its line and the commit move while the fault stays.
pub(crate) fn key(finding: &Value) -> String {
    let parts = ["rule", "file", "message"].map(|k| &finding[k]);
    let hash = Sha256::digest(serde_json::json!(parts).to_string());
    hex::encode(&hash[..12])
}

impl Main {
    /// The same check of the tree and of the main that it starts from, each as one line of
    /// JSON after one with its name.
    fn script(&self, run: &str) -> String {
        format!(
            "echo 'at tree'\n{run} --json 2>/dev/null\n{}",
            on(&self.commit, run)
        )
    }

    /// Why none of the findings is of the change, and those findings. `None`: one is of the
    /// change, or it is not known.
    pub(crate) fn excuse(&self, log: &str) -> Option<(String, Vec<Value>)> {
        let mut reports = reports(log);
        let main = reports.remove(self.commit.as_str())?;
        let mut found = reports.remove("tree")?;
        found.retain(|f| f["advisory"] != true);
        let of_main = |f: &Value| {
            main.contains(f)
                && f["file"]
                    .as_str()
                    .is_some_and(|p| !self.changed.contains(p))
        };
        if found.is_empty() || !found.iter().all(of_main) {
            return None;
        }
        let named: BTreeSet<_> = found
            .iter()
            .filter_map(|f| Some(format!("{} ({})", f["file"].as_str()?, f["rule"].as_str()?)))
            .collect();
        let named = Vec::from_iter(named).join(", ");
        let why = format!(
            "a fault of main or of the rules, not of this change: {} found by {}, \
             the same on main and in no file of the change: {named}",
            found.len(),
            self.judge
        );
        Some((why, found))
    }

    /// Those of `found` that the newest main still has, as the program gave them there.
    /// None where it could not judge that main: a later build says it.
    pub(crate) fn still(&self, found: &[Value], log: &str) -> Vec<Value> {
        let known: BTreeSet<_> = found.iter().map(key).collect();
        let mut now = reports(log).remove(self.now.as_str()).unwrap_or_default();
        now.retain(|f| known.contains(&key(f)));
        now
    }
}

/// The check of main at `commit`. Its checkout borrows the objects of the build's own,
/// which a step cannot write.
fn on(commit: &str, run: &str) -> String {
    format!(
        "echo 'at {commit}'\n\
         main=\"$TMPDIR/main\"\n\
         rm -rf \"$main\" && git init -q \"$main\" &&\n\
         git rev-parse --path-format=absolute --git-path objects \
         > \"$main/.git/objects/info/alternates\" &&\n\
         git -C \"$main\" update-ref HEAD {commit} && git -C \"$main\" read-tree HEAD &&\n\
         git -C \"$main\" checkout-index -q -a &&\n\
         {run} --root \"$main\" --json 2>/dev/null\n\
         exit 0\n"
    )
}

/// The findings of each report, by the name in the line before it.
fn reports(log: &str) -> BTreeMap<&str, Vec<Value>> {
    let mut at = "";
    let mut reports = BTreeMap::new();
    for line in log.lines() {
        if let Some(name) = line.strip_prefix("at ") {
            at = name;
        } else if let Ok(mut report) = serde_json::from_str::<Value>(line)
            && let Value::Array(findings) = report["findings"].take()
        {
            reports.insert(at, findings);
        }
    }
    reports
}

/// What the comparison with main says of a check that found something.
pub(super) enum Compared {
    /// Nothing that is known, or that it is of the change.
    Fails,
    /// Why the failure is not one of the change.
    Excused(String),
    /// The executor lost its command.
    Lost,
}

impl StepContext<'_> {
    pub(super) fn of_main(
        &self,
        step: &Step,
        spec: &StepSpec,
        exit: Option<i32>,
        cancel: &Cancel,
    ) -> Compared {
        // Main has no change that `checks-change` could judge.
        let Some(main) = self.opts.main.as_ref().filter(|_| {
            exit == Some(FOUND)
                && crate::lane::reserved_check(step)
                && step.name != "checks-change"
                && !cancel.is_cancelled()
        }) else {
            return Compared::Fails;
        };
        // Its log, if it ran to its end. Each has the time of a step for itself.
        let compare = |at: &str, script: String| {
            let mut spec = spec.clone();
            spec.name.push_str(at);
            spec.script = script;
            let log = self.opts.log_dir.join(format!("{}.log", spec.name));
            let run = self.exec.run_step(self.ws, &spec, &log, cancel);
            if run.unreachable {
                return Err(());
            }
            let whole = run.exit == Some(0) && run.error.is_none() && run.limit.is_none();
            Ok((whole && !run.stopped)
                .then(|| String::from_utf8_lossy(&read_log(&log)).into_owned()))
        };
        let log = match compare("@main", main.script(&spec.script)) {
            Ok(Some(log)) => log,
            Ok(None) => return Compared::Fails,
            Err(()) => return Compared::Lost,
        };
        let Some((why, found)) = main.excuse(&log) else {
            return Compared::Fails;
        };
        tracing::warn!(step = %step.name, %why, "a check finds a fault of main");
        // Only the alert needs the newest main, so the step passes without an answer.
        let newest = if main.now == main.commit {
            Some(log)
        } else {
            match compare("@now", on(&main.now, &spec.script)) {
                Ok(log) => log,
                Err(()) => return Compared::Lost,
            }
        };
        match newest.map(|log| main.still(&found, &log)) {
            None => {
                tracing::warn!(step = %step.name, "the newest main could not be judged");
            }
            Some(findings) if !findings.is_empty() => {
                let step = step.name.clone();
                main.met.lock().unwrap().push(Fault { step, findings });
            }
            Some(_) => {}
        }
        Compared::Excused(crate::redact::single_line(&why, 400))
    }
}
