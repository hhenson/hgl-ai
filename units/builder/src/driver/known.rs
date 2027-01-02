//! A finding of a built-in check that main has too, in a file that the change does not
//! touch, is a fault of main or of the program, and not of the change (hgl-ai#4453).
use super::{
    read_log,
    step::{Completion, StepContext},
};
use crate::{
    build::StepStatus,
    exec::{Cancel, StepSpec},
    lane::Landed,
    recipe::Step,
};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write as _,
    path::Path,
    sync::Mutex,
};

/// The checks program of a build, for its steps. No recipe can set it. Its path differs in
/// each build, so the plan, which names the work, has this variable.
pub const CHECKS_ENV: &str = "HGL_AI_CHECKS";
/// "A gate is not met": the program judged, and found something (`cmd.checks.*.v1`).
pub(crate) const FOUND: i32 = 3;

/// Why what `judge` finds is no fault of the change, where main has the version `newest`.
pub(crate) fn no_verdict(judge: &str, newest: &str) -> String {
    format!(
        "no verdict on the change: {judge} judged, and main has units/checks at {newest:.12}. \
         Update the checks program of this host"
    )
}

/// What a check finds in main and no change is to blame for.
#[derive(Debug, Clone, PartialEq)]
pub struct Fault {
    pub step: String,
    pub findings: Vec<Value>,
}

/// The main that a change is compared with.
#[derive(Debug, Default)]
pub struct Main {
    /// The commit that the change starts from.
    pub commit: String,
    /// Each path that differs from it, a renamed file by both.
    pub changed: BTreeSet<String>,
    /// The program that judges, for the result.
    pub judge: String,
    /// It, unless it is the installed one.
    pub program: Option<Landed>,
    /// The version of `units/checks` that main has, where the program is not known to be of
    /// it. Its findings are no verdict on a change then (hgl-ai#8350).
    pub outdated: Option<String>,
    /// What the steps of the build met.
    pub met: Mutex<Vec<Fault>>,
}

/// The words of `script` from its check on, where it only runs a check with the program of
/// the build: one plain command, whose exit is then the program's.
fn check(script: &str) -> Option<Vec<&str>> {
    let blank = [' ', '\t'];
    let plain = |c: char| c.is_ascii_alphanumeric() || " \t._/=-".contains(c);
    let args = script
        .trim()
        .strip_prefix("\"$")
        .and_then(|rest| rest.strip_prefix(CHECKS_ENV))
        .and_then(|rest| rest.strip_prefix('"'))
        .filter(|args| args.starts_with(blank) && args.chars().all(plain))?;
    let mut words = args.split(blank).filter(|word| !word.is_empty()).peekable();
    // The program takes its group as a first word too.
    words.next_if_eq(&"checks");
    words
        .next_if(|check| !check.starts_with('-'))
        .map(|check| std::iter::once(check).chain(words).collect())
}

/// Whether `script` only runs a check, and that on the whole repository, so that the
/// comparison can add its options. The paths of its findings are then those of the change.
/// Main has no change that `change` could judge.
pub(super) fn guard(script: &str, cwd: &str) -> bool {
    let mut words = match check(script) {
        Some(words) if words[0] != "change" => words.into_iter().skip(1),
        _ => return false,
    };
    // Without `--root` the program takes the top of the checkout, wherever it runs.
    while let Some(word) = words.next() {
        // A request gives the tree itself, so no root can name that of main.
        if word.starts_with("--request") {
            return false;
        }
        let root = match word.strip_prefix("--root") {
            Some("") => words.next(),
            Some(rest) => rest.strip_prefix('='),
            None => continue,
        };
        if root != Some(".") || !matches!(cwd, "" | ".") {
            return false;
        }
    }
    true
}

/// The longest message of a finding: escaped, it still fits what an event may show.
const MESSAGE: usize = hgl_ai_kit::hub::nats::MAX_MESSAGE_BYTES / 64;

/// A finding as an event tells it.
fn told(finding: &Value) -> Value {
    let message = finding["message"].as_str().unwrap_or_default();
    let mut message = crate::redact::redact(message);
    while message.len() > MESSAGE {
        message.pop();
    }
    let mut told =
        serde_json::json!({"rule":finding["rule"],"file":finding["file"],"message":message});
    if !finding["line"].is_null() {
        told["line"] = finding["line"].clone();
    }
    told
}

/// What a finding is known by. Its line and the commit move while the fault stays.
pub(crate) fn key(finding: &Value) -> String {
    let parts = ["rule", "file", "message"].map(|k| &finding[k]);
    let hash = Sha256::digest(serde_json::json!(parts).to_string());
    hex::encode(&hash[..12])
}

impl Main {
    /// Take what the steps met, each finding of one step alone: of the built-in check where
    /// that met it, and else of the first step of the recipe by name, whichever ended first
    /// (hgl-ai#8424). The findings are as an event tells them, which is how they are known.
    pub(crate) fn take_met(&self) -> Vec<Fault> {
        let mut met = std::mem::take(&mut *self.met.lock().unwrap());
        met.sort_by_cached_key(|f| (!f.step.starts_with("checks-"), f.step.clone()));
        let mut known = BTreeSet::new();
        met.retain_mut(|fault| {
            fault.findings = fault.findings.iter().map(told).collect();
            fault.findings.retain(|f| !known.contains(&key(f)));
            known.extend(fault.findings.iter().map(key));
            !fault.findings.is_empty()
        });
        met
    }

    /// The same check of the tree and of the main that it starts from, each as one line of
    /// JSON after one with its name. The checkout of main borrows the objects of the build's
    /// own, which a step cannot write.
    fn script(&self, run: &str) -> String {
        let commit = &self.commit;
        format!(
            "echo 'at tree'\n\
             {run} --json 2>/dev/null\n\
             echo 'at {commit}'\n\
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

    /// Whether `log` has both reports, and the tree's has the findings to compare. The
    /// script ends well also where main could not be checked out or judged.
    fn compared(&self, log: &str) -> bool {
        let reports = reports(log);
        let found = reports.get("tree");
        reports.contains_key(self.commit.as_str())
            && found.is_some_and(|all| all.iter().any(|f| f["advisory"] != true))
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
    /// Nothing: it was not compared, or not to the end.
    Unknown,
    /// Not all of it is known to be of main.
    Fails,
    /// Why the failure is not one of the change.
    Excused(String),
    /// The executor lost its command.
    Lost,
}

impl StepContext<'_> {
    /// Name the program at the end of a built-in check's log, where a reader of a failure
    /// looks. A check that left no log gets none.
    pub(super) fn name_judge(&self, step: &Step, log: &Path) {
        let Some(main) = self.opts.main.as_ref() else {
            return;
        };
        if !crate::lane::reserved_check(step) {
            return;
        }
        let behind = main.outdated.as_ref().map(|newest| {
            format!(", not known to be of the version of main, units/checks at {newest:.12}")
        });
        let line = format!("\njudged by {}{}\n", main.judge, behind.unwrap_or_default());
        let file = std::fs::OpenOptions::new().append(true).open(log);
        match file.and_then(|mut file| file.write_all(line.as_bytes())) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(step = %step.name, error = %e, "cannot name the checks program");
            }
            _ => {}
        }
    }

    /// Why the findings of this step are no verdict on the change: the program that judged
    /// can be older than the rules of main. A step of the recipe that only runs the program
    /// is as good as a built-in check (hgl-ai#8601).
    pub(super) fn outdated(
        &self,
        step: &Step,
        spec: &StepSpec,
        done: &Completion,
    ) -> Option<String> {
        let main = self.opts.main.as_ref()?;
        let newest = main.outdated.as_ref()?;
        let result = &done.summary;
        let found = (crate::lane::reserved_check(step) || check(&spec.script).is_some())
            && result.status == StepStatus::Fail
            && result.exit == Some(FOUND)
            && (result.limit.is_none() || done.limit_of_retry);
        found.then(|| no_verdict(&main.judge, newest))
    }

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
                && match crate::lane::reserved_check(step) {
                    true => step.name != "checks-change",
                    false => guard(&spec.script, &spec.cwd),
                }
                && !cancel.is_cancelled()
                && !spec.time.is_zero()
        }) else {
            return Compared::Unknown;
        };
        let mut both = spec.clone();
        both.name.push_str("@main");
        both.script = main.script(spec.script.trim());
        let log = self.opts.log_dir.join(format!("{}.log", both.name));
        let run = self.exec.run_step(self.ws, &both, &log, cancel);
        if run.unreachable {
            return Compared::Lost;
        }
        let whole = run.exit == Some(0) && run.error.is_none() && run.limit.is_none();
        if !whole || run.stopped {
            return Compared::Unknown;
        }
        let log = read_log(&log);
        let log = String::from_utf8_lossy(&log);
        if !main.compared(&log) {
            return Compared::Unknown;
        }
        let Some((why, findings)) = main.excuse(&log) else {
            return Compared::Fails;
        };
        tracing::warn!(step = %step.name, %why, "a check finds a fault of main");
        let step = step.name.clone();
        main.met.lock().unwrap().push(Fault { step, findings });
        Compared::Excused(crate::redact::single_line(&why, 400))
    }
}
