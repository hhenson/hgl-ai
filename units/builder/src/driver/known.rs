//! A finding of a built-in check that main has too, in a file that the change does not
//! touch, is a fault of main or of the program, and not of the change (hgl-ai#4453).
use super::{read_log, step::StepContext};
use crate::{
    exec::{Cancel, StepSpec},
    recipe::Step,
};
use serde_json::Value;
use std::collections::BTreeSet;

/// The checks program of a build, for its steps. No recipe can set it. Its path differs in
/// each build, so the plan, which names the work, has this variable.
pub const CHECKS_ENV: &str = "HGL_AI_CHECKS";
/// "A gate is not met": the program judged, and found something (`cmd.checks.*.v1`).
const FOUND: i32 = 3;

/// The main that a change is compared with.
#[derive(Debug)]
pub struct Main {
    /// The commit that the change starts from.
    pub commit: String,
    /// Each path that differs from it, a renamed file by both.
    pub changed: BTreeSet<String>,
    /// The program that judges, for the result.
    pub judge: String,
}

impl Main {
    /// The same check of the tree and of main, each as one line of JSON. The checkout of
    /// main borrows the objects of the build's own, which a step cannot write.
    fn script(&self, run: &str) -> String {
        format!(
            "{run} --json 2>/dev/null\n\
             main=\"$TMPDIR/main\"\n\
             rm -rf \"$main\" && git init -q \"$main\" &&\n\
             git rev-parse --path-format=absolute --git-path objects \
             > \"$main/.git/objects/info/alternates\" &&\n\
             git -C \"$main\" update-ref HEAD {} && git -C \"$main\" read-tree HEAD &&\n\
             git -C \"$main\" checkout-index -q -a &&\n\
             {run} --root \"$main\" --json 2>/dev/null\n\
             exit 0\n",
            self.commit
        )
    }

    /// Why none of the findings is of the change. `None`: one is, or it is not known.
    pub(crate) fn excuse(&self, log: &str) -> Option<String> {
        let reports: Vec<Value> = log
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|v| v["findings"].is_array())
            .collect();
        let [tree, main] = &reports[..] else {
            return None;
        };
        let main = main["findings"].as_array()?;
        let found: Vec<_> = (tree["findings"].as_array()?.iter())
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
        Some(format!(
            "a fault of main or of the rules, not of this change: {n} found by {}, \
             the same on main and in no file of the change: {named}",
            self.judge
        ))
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
        let why = main.excuse(&String::from_utf8_lossy(&read_log(&log)))?;
        tracing::warn!(step = %step.name, %why, "a check finds a fault of main");
        Some(crate::redact::single_line(&why, 400))
    }
}
