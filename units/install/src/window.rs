//! The landing window of a `main` that v2 and v3 share (hgl-ai#2674, hgl-ai#2413): which of
//! the two may land there, and what has to hold before that changes. This part only judges
//! what was read. `owner/window.rs` reads it and asks for the one kind of write there is,
//! that of the protection of `main`, and only while both stacks are stopped for the
//! repository. So no order of runs, stops and lost answers lets both land.
use crate::{
    access::{listed, same, window::Seen},
    client::{Host, Settings},
    doctor, linux, pair,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Check, Hub};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

const PUSH: &str = "push_whitelist_usernames";
const MERGE: &str = "merge_whitelist_usernames";
const CONTEXTS: &str = "status_check_contexts";
/// So many of the last windows stay in the record.
const WINDOWS: usize = 50;

/// Whose window it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Holder {
    V2,
    V3,
    /// Neither lands.
    None,
}
use Holder::{V2, V3};

impl Holder {
    pub fn read(word: &str) -> Option<Self> {
        Some(match word {
            "v2" => V2,
            "v3" => V3,
            "none" => Holder::None,
            _ => return None,
        })
    }
}

impl std::fmt::Display for Holder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            V2 => "v2",
            V3 => "v3",
            Holder::None => "neither",
        })
    }
}

/// One stack on the forge.
#[derive(Clone, Default)]
pub struct Side {
    /// The user that pushes `main`.
    pub principal: String,
    /// The statuses that the rule of `main` requires in its window, and who writes them.
    pub statuses: Vec<String>,
    pub status_writer: String,
}

/// What the owner's file says.
#[derive(Clone)]
pub struct Rules {
    pub v2: Side,
    pub v3: Side,
    /// Who else may stay on the lists of `main`: the owner's own user.
    pub keep: Vec<String>,
}

/// What keeps v2 from being stopped for the repository.
#[derive(Clone, Default, Debug)]
pub struct Halt {
    /// A copy of its settings has a landing mode on.
    pub on: bool,
    pub act: Vec<String>,
    pub unknown: Vec<String>,
}

/// v3's lander, as it shows itself.
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lander {
    /// The line of the landing rules by which it lands nothing here. Root reads it.
    #[serde(default)]
    pub followed: bool,
    pub running: bool,
    /// Its open asks, and whether a push of one may be on its way.
    pub asks: usize,
    pub under_way: bool,
    /// What its health check `landing` says of the repository.
    pub trouble: Option<String>,
    /// Why any of it is not known.
    pub unknown: Option<String>,
}

pub struct Look<'a> {
    pub forge: &'a Seen,
    /// The receiver's hooks are in the repository: without them others could move the mark.
    pub guarded: bool,
    pub v2: &'a Halt,
    pub v3: &'a Lander,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub holder: Holder,
    /// Seconds since 1970, and `main` at that time.
    pub at: i64,
    pub main: String,
}

/// What a later run needs. It has names and commits, and no credential.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub v: u32,
    pub repository: String,
    /// The write that was asked for last, until its window is there.
    pub intent: Option<Holder>,
    /// The mark at which a push of v3 had no known end. Only another mark ends that: a push
    /// names the mark before it, so the forge refuses it from then on.
    pub uncertain: Option<String>,
    /// The mark at which v3's lander, still serving, had nothing left to settle.
    pub settled: Option<String>,
    /// `main` and the mark when the last window was closed.
    pub closed: Option<(String, String)>,
    /// `main` as the last run that ended well saw it.
    pub main: Option<String>,
    pub windows: Vec<Window>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Next {
    /// The window is there, and the other stack is stopped.
    Done,
    /// Only after what the verdict names.
    Wait,
    /// Give `main` to this holder alone.
    Write(Holder),
}

pub struct Verdict {
    pub next: Next,
    /// Who can land now.
    pub enabled: Vec<Holder>,
    pub act: Vec<String>,
    pub unknown: Vec<String>,
    /// Worth a line, and no reason to wait.
    pub notes: Vec<String>,
}

impl Verdict {
    fn clear(&self) -> bool {
        self.act.is_empty() && self.unknown.is_empty()
    }
}

impl Rules {
    pub fn side(&self, holder: Holder) -> Option<&Side> {
        match holder {
            V2 => Some(&self.v2),
            V3 => Some(&self.v3),
            Holder::None => None,
        }
    }

    /// Whether the rule lets this stack move `main`, by a push or by a merge.
    pub fn may(&self, holder: Holder, rule: &Value) -> bool {
        self.side(holder).is_some_and(|side| {
            [PUSH, MERGE].iter().any(|key| {
                let names = listed(rule, key);
                names.iter().any(|n| same(n, &side.principal))
            })
        })
    }

    /// Grants that go by no name this command knows. It takes none of them away itself.
    fn problems(&self, rule: &Value) -> Vec<String> {
        let mut out = Vec::new();
        for (key, may) in [
            ("enable_push", "nobody can push it at all"),
            ("enable_push_whitelist", "whoever may write can push it"),
            ("enable_merge_whitelist", "whoever may write can merge"),
            ("apply_to_admins", "administrators are not bound"),
        ] {
            if rule[key] != true {
                out.push(format!("the rule of main has {key} off: {may}"));
            }
        }
        if rule["push_whitelist_deploy_keys"] == true {
            out.push("the rule of main lets deploy keys push".into());
        }
        for key in ["push_whitelist_teams", "merge_whitelist_teams"] {
            let teams = listed(rule, key);
            if !teams.is_empty() {
                out.push(format!("{key} of main names teams: {}", teams.join(", ")));
            }
        }
        for key in [PUSH, MERGE] {
            for name in listed(rule, key) {
                let mut known = self.keep.iter();
                let known = known.any(|k| same(k, &name))
                    || same(&name, &self.v2.principal)
                    || same(&name, &self.v3.principal);
                if !known {
                    out.push(format!("{key} of main names {name}, which FILE does not"));
                }
            }
        }
        out
    }

    /// The part of the rule that this command owns (v2's `landing_fields`), for this holder.
    /// The rest of the rule is somebody's policy and is never sent. Whoever is kept gets no
    /// right that it has not. While neither lands the statuses stay as they are.
    pub fn fields(&self, holder: Holder, rule: &Value) -> Value {
        let kept = |key: &str| -> Vec<String> {
            let mut names = listed(rule, key);
            names.retain(|n| self.keep.iter().any(|k| same(k, n)));
            names
        };
        let (mut push, mut merge) = (kept(PUSH), kept(MERGE));
        let side = self.side(holder);
        push.extend(side.map(|s| s.principal.clone()));
        if holder == V2 {
            // v3's lander merges by its push alone.
            merge.push(self.v2.principal.clone());
        }
        let mut fields = json!({
            "enable_push": true,
            "enable_push_whitelist": true,
            PUSH: push,
            "push_whitelist_teams": [],
            "push_whitelist_deploy_keys": false,
            "enable_merge_whitelist": true,
            MERGE: merge,
            "merge_whitelist_teams": [],
            "apply_to_admins": true,
        });
        if let Some(side) = side {
            let old = listed(rule, CONTEXTS);
            let on = rule["enable_status_check"] == true;
            let mut new = old.clone();
            new.retain(|c| !self.v2.statuses.contains(c) && !self.v3.statuses.contains(c));
            new.extend(side.statuses.iter().cloned());
            // Switched off by somebody, the others' statuses stay so. One that was on
            // without a name stays on.
            let others = new.len() > side.statuses.len();
            let on = !side.statuses.is_empty() || on && (others || old.is_empty());
            fields["enable_status_check"] = on.into();
            fields[CONTEXTS] = json!(new);
        }
        fields
    }
}

/// Whether the rule has these fields. The forge keeps its own order of names and leaves out
/// what is empty.
pub fn holds(rule: &Value, fields: &Value) -> bool {
    let sorted = |v: &Value| {
        let names = v.as_array().into_iter().flatten();
        let mut names: Vec<_> = names
            .map(|n| n.as_str().map_or_else(|| n.to_string(), str::to_lowercase))
            .collect();
        names.sort();
        names
    };
    fields.as_object().is_some_and(|fields| {
        fields.iter().all(|(key, wanted)| match wanted {
            Value::Array(_) => sorted(&rule[key]) == sorted(wanted),
            Value::Bool(wanted) => rule[key].as_bool().unwrap_or(false) == *wanted,
            _ => rule[key] == *wanted,
        })
    })
}

impl Record {
    pub fn new(repository: &str) -> Self {
        Self {
            v: 1,
            repository: repository.into(),
            intent: None,
            uncertain: None,
            settled: None,
            closed: None,
            main: None,
            windows: Vec::new(),
        }
    }

    /// Whether another command may still give `main` to v3's lander. Without a window so far
    /// nothing says otherwise.
    pub fn leaves_v3(&self) -> bool {
        self.intent.is_none() && self.windows.last().is_none_or(|w| w.holder == V3)
    }

    /// What v3's lander showed of its recovery. It moves the mark itself, before it reads
    /// whether an uncertain push landed. This command only sees that it did.
    fn recovery(&mut self, v3: &Lander, right: bool, mark: &str) {
        if v3.under_way {
            self.uncertain = Some(mark.into());
            self.settled = None;
            return;
        }
        if self.uncertain.as_deref().is_some_and(|at| at != mark) {
            self.uncertain = None;
        }
        let clean = v3.running && v3.asks == 0 && v3.trouble.is_none() && v3.unknown.is_none();
        if right && !v3.followed && clean && self.uncertain.is_none() {
            self.settled = Some(mark.into());
        }
    }

    /// What keeps v3 from being stopped for the repository.
    fn v3_halt(&self, v3: &Lander, right: bool, mark: &str) -> Halt {
        let mut halt = Halt {
            on: !v3.followed,
            ..Halt::default()
        };
        if let Some(why) = &v3.unknown {
            halt.unknown.push(format!("v3's lander: {why}"));
        }
        if v3.asks > 0 {
            halt.act.push(format!(
                "v3 has {} open land asks here. Stop new ones, and let these end or drop them",
                v3.asks
            ));
        }
        if self.uncertain.as_deref() == Some(mark) {
            halt.act.push(
                "a push of v3 has no known end, and the mark has not moved since. Let v3's \
                 lander settle it while it serves the repository: it moves the mark first"
                    .into(),
            );
        }
        if let (Some(why), false) = (&v3.trouble, v3.followed) {
            halt.act.push(format!("v3's lander reports: {why}"));
        }
        let settled = !right || self.settled.as_deref() == Some(mark);
        if !settled && v3.followed {
            halt.act.push(
                "v3 may still push here, and this command has not seen its lander with \
                 nothing left to settle at this mark. Take `followed` out of the landing \
                 rules, run this again, and then set it"
                    .into(),
            );
        } else if !settled && !v3.running {
            halt.unknown
                .push("v3's lander does not run, so it cannot say what is left to settle".into());
        } else if !v3.followed && halt.act.is_empty() && halt.unknown.is_empty() {
            halt.act.push(
                "v3's lander has nothing left to settle. Set `followed = true` for the \
                 repository in the landing rules, by install landing FILE --policy"
                    .into(),
            );
        }
        halt
    }

    /// The next step towards `to`. A write is given only with both stacks stopped.
    pub fn judge(&mut self, rules: &Rules, look: &Look, to: Holder, now: i64) -> Verdict {
        let seen = look.forge;
        let rule = &seen.rule;
        let mark = seen.mark.as_ref().map_or("", |m| m.at.as_str());
        let has = [V2, V3].map(|stack| rules.may(stack, rule));
        self.recovery(look.v3, has[1], mark);
        let halts = [look.v2.clone(), self.v3_halt(look.v3, has[1], mark)];
        let mut verdict = Verdict {
            next: Next::Wait,
            enabled: Vec::new(),
            act: rules.problems(rule),
            unknown: Vec::new(),
            notes: Vec::new(),
        };
        for (i, stack) in [V2, V3].into_iter().enumerate() {
            if has[i] && halts[i].on {
                verdict.enabled.push(stack);
            }
        }
        if verdict.enabled.len() > 1 {
            verdict
                .act
                .insert(0, "BOTH STACKS CAN LAND NOW. Stop one of them first".into());
        }
        if to == V3 {
            if !look.guarded {
                verdict.act.push(
                    "the receiver's hooks are not in the repository, so others could move \
                     v3's mark. install landing FILE puts them there"
                        .into(),
                );
            }
            if !seen.may_write {
                verdict.act.push(format!(
                    "{} may not write in the repository, so it cannot move its mark",
                    rules.v3.principal
                ));
            }
        }
        if let Some(side) = rules.side(to) {
            for name in &side.statuses {
                match seen.statuses.get(name) {
                    Some(by) if !same(by, &side.status_writer) => verdict.act.push(format!(
                        "the status {name} of the last landed head is by {by}, not by {}",
                        side.status_writer
                    )),
                    Some(_) => (),
                    None => verdict.notes.push(format!(
                        "the last landed head has no status {name}, so who writes it is not seen"
                    )),
                }
            }
        }
        let there = holds(rule, &rules.fields(to, rule));
        for (stack, halt) in [V2, V3].into_iter().zip(halts) {
            // The holder runs. Before a write neither may.
            if !there || stack != to {
                verdict.act.extend(halt.act);
                verdict.unknown.extend(halt.unknown);
            }
        }
        if !verdict.clear() {
            return verdict;
        }
        if there {
            self.end(to, &seen.main, now, &mut verdict);
            return verdict;
        }
        let at = (seen.main.clone(), mark.to_owned());
        // First nobody, then the one. So no moment has two.
        let write = if has[0] || has[1] { Holder::None } else { to };
        if write != Holder::None
            && let Some(closed) = &self.closed
            && *closed != at
        {
            verdict.act.push(format!(
                "main or the mark moved after both were stopped: main was {} and is {}. See \
                 whose push that was, then run this again: it goes on from the new main",
                closed.0, at.0
            ));
            self.closed = Some(at);
            return verdict;
        }
        self.closed = Some(at);
        self.intent = Some(write);
        verdict.next = Next::Write(write);
        verdict
    }

    fn end(&mut self, holder: Holder, main: &str, now: i64, verdict: &mut Verdict) {
        let same_window = self.windows.last().is_some_and(|w| w.holder == holder);
        if let Some(before) = self.main.as_deref().filter(|m| *m != main) {
            let whose = match same_window {
                true => format!("in the window of {holder}"),
                false => "since the last run".into(),
            };
            let note = format!("main went from {before} to {main} {whose}");
            verdict.notes.push(note);
        }
        if !same_window {
            self.windows.push(Window {
                holder,
                at: now,
                main: main.into(),
            });
            let over = self.windows.len().saturating_sub(WINDOWS);
            self.windows.drain(..over);
        }
        self.main = Some(main.into());
        (self.intent, self.closed) = (None, None);
        verdict.next = Next::Done;
    }
}

/// `install window-lander`, as the v3 user: what v3's lander shows of `repo`.
pub async fn lander(host: &Host, repo: &str) -> Result<()> {
    let settings = host.settings()?;
    let label = pair::label(&host.home, "lander");
    let mut out = Lander {
        running: linux::control(&host.home, &["is-active", &label]).is_ok_and(|s| s == "active"),
        ..Lander::default()
    };
    if let Err(e) = shown(host, &settings, repo, &mut out).await {
        out.unknown = Some(format!("{e:#}"));
    }
    // `report!` runs its arguments in a closure, which takes no `?`.
    let said = serde_json::to_string(&out)?;
    report!("{said}");
    Ok(())
}

async fn shown(host: &Host, s: &Settings, repo: &str, out: &mut Lander) -> Result<()> {
    let hub = doctor::operator(host, s).await?;
    if let Some(doc) = hub.doc_get(&format!("doc.lander.queue.{repo}")).await? {
        (out.asks, out.under_way) = queue(&doc.value, repo)?;
    }
    // An ask to one that is stopped would wait on the hub for its start.
    if out.running {
        let wait = Duration::from_secs(s.limits.health_seconds.into());
        let checks = doctor::service_within(&hub, "lander", None, wait).await?;
        out.trouble = trouble(&checks, repo)?;
    }
    Ok(())
}

/// The open asks of `doc.lander.queue.v1`, and whether one is under way.
fn queue(value: &Value, repo: &str) -> Result<(usize, bool)> {
    let asks = value["asks"].as_array();
    let asks = asks.filter(|_| value["repo"] == repo);
    let asks = asks.with_context(|| format!("the queue of {repo} cannot be read"))?;
    Ok((asks.len(), asks.iter().any(|a| a["under_way"] == true)))
}

/// What the health check `landing` says of `repo`, among the other repositories.
fn trouble(checks: &[Check], repo: &str) -> Result<Option<String>> {
    let mut rows = checks.iter().filter(|c| c.name == "lander landing");
    let row = rows.next().context("its health has no check `landing`")?;
    ensure!(rows.next().is_none(), "its health has `landing` twice");
    let own = format!("{repo}: ");
    let mut each = row.detail.split(" | ");
    Ok(each
        .find_map(|why| why.strip_prefix(&own))
        .map(str::to_owned))
}

#[cfg(test)]
mod tests;
