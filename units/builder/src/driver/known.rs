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
    /// The same check of the tree and of main, each as one line of JSON after one with its
    /// name. The checkout of main borrows the objects of the build's own, which a step
    /// cannot write.
    fn script(&self, run: &str) -> String {
        let mut commits = self.commit.clone();
        if self.now != self.commit {
            commits = format!("{commits} {}", self.now);
        }
        format!(
            "echo 'at tree'\n\
             {run} --json 2>/dev/null\n\
             main=\"$TMPDIR/main\"\n\
             for at in {commits}; do\n\
             echo \"at $at\"\n\
             rm -rf \"$main\" && git init -q \"$main\" &&\n\
             git rev-parse --path-format=absolute --git-path objects \
             > \"$main/.git/objects/info/alternates\" &&\n\
             git -C \"$main\" update-ref HEAD \"$at\" && git -C \"$main\" read-tree HEAD &&\n\
             git -C \"$main\" checkout-index -q -a &&\n\
             {run} --root \"$main\" --json 2>/dev/null\n\
             done\n\
             exit 0\n"
        )
    }

    /// Why none of the findings is of the change, and which of them main still has.
    /// `None`: one is of the change, or it is not known.
    pub(crate) fn excuse(&self, log: &str) -> Option<(String, Vec<Value>)> {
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
        let main = reports.get(self.commit.as_str())?;
        let found: Vec<_> = (reports.get("tree")?.iter())
            .filter(|f| f["advisory"] != true)
            .collect();
        let of_main = |f: &&Value| {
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
        let n = found.len();
        let known: BTreeSet<_> = found.iter().map(|f| key(f)).collect();
        // Where the program could not judge it, a later build says it.
        let now = reports.remove(self.now.as_str()).unwrap_or_default();
        let still = now.into_iter().filter(|f| known.contains(&key(f)));
        let why = format!(
            "a fault of main or of the rules, not of this change: {n} found by {}, \
             the same on main and in no file of the change: {named}",
            self.judge
        );
        Some((why, still.collect()))
    }
}

impl StepContext<'_> {
    /// Why the failure of a built-in check is not one of the change, if it is not.
    pub(super) fn of_main(
        &self,
        step: &Step,
        spec: &StepSpec,
        exit: Option<i32>,
        cancel: &Cancel,
    ) -> Option<String> {
        let main = self.opts.main.as_ref()?;
        // Main has no change that `checks-change` could judge.
        if exit != Some(FOUND)
            || !crate::lane::reserved_check(step)
            || step.name == "checks-change"
            || cancel.is_cancelled()
        {
            return None;
        }
        let mut both = spec.clone();
        both.name.push_str("@main");
        both.script = main.script(&spec.script);
        let log = self.opts.log_dir.join(format!("{}.log", both.name));
        let run = self.exec.run_step(self.ws, &both, &log, cancel);
        let whole = run.exit == Some(0) && run.error.is_none() && run.limit.is_none();
        if !whole || run.stopped || run.unreachable {
            return None;
        }
        let (why, findings) = main.excuse(&String::from_utf8_lossy(&read_log(&log)))?;
        tracing::warn!(step = %step.name, %why, "a check finds a fault of main");
        if !findings.is_empty() {
            let step = step.name.clone();
            main.met.lock().unwrap().push(Fault { step, findings });
        }
        Some(crate::redact::single_line(&why, 400))
    }
}
