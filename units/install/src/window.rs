//! The landing window of a `main` that v2 and v3 share (hgl-ai#2674, hgl-ai#2413): which of
//! the two may land there, and what has to hold before that changes. This part only judges
//! what was read. `owner/window.rs` reads it and asks for the one kind of write there is,
//! that of the protection of `main`, and only while both stacks are stopped for the
//! repository. Each write has the whole lists of who may push and merge, so also one that
//! arrives late leaves a rule with one holder or none.
use crate::{
    access::{
        listed, same,
        window::{Mark, Seen},
    },
    client::{Host, Policy},
    doctor, linux, pair, reader,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{EventStep, Hub, Place, key_token};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

const PUSH: &str = "push_whitelist_usernames";
const MERGE: &str = "merge_whitelist_usernames";
const CONTEXTS: &str = "status_check_contexts";
const LANDED: &str = "evt.lander.landed";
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
    /// A commit that it has judged, which shows that writer.
    pub status_head: Option<String>,
}

/// What the owner's file says.
#[derive(Clone)]
pub struct Rules {
    pub v2: Side,
    pub v3: Side,
    /// Who else may stay on the lists of `main`: the owner's own user.
    pub keep: Vec<String>,
}

/// What keeps a stack from being stopped for the repository.
#[derive(Clone, Default, Debug)]
pub struct Halt {
    /// Something of it runs that would land here if it had the right.
    pub lands: bool,
    pub act: Vec<String>,
    pub unknown: Vec<String>,
}

/// What v3's lander states under its lease, with no further attempt let in: nothing of the
/// repository is left to settle at this mark.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recovery {
    pub receiver: String,
    pub mark: String,
}

/// v3's lander, as it shows itself.
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lander {
    /// The line of the landing rules by which it lands nothing here.
    pub followed: bool,
    pub running: bool,
    /// Its open asks. None: the hub has no queue of the repository.
    pub asks: Option<usize>,
    /// No contract has it yet (hgl-ai#5425), so [`lander`] never gives one.
    pub recovery: Option<Recovery>,
    /// `main` after the newest landing that it has stated since [`Ask::after`].
    pub recorded: Option<String>,
    /// The newest place of the hub's events.
    pub tail: Option<u64>,
    /// Why any of it is not known.
    pub unknown: Vec<String>,
}

pub struct Look<'a> {
    pub forge: &'a Seen,
    /// What identifies the receiver that guards the mark, or why it is not known to.
    pub guard: Result<&'a str, &'a str>,
    /// This start of the forge's service. What it has not answered ends with it.
    pub forge_run: &'a str,
    pub v2: &'a Halt,
    pub v3: &'a Lander,
    /// The `main` that the operator says the incoming stack's own records have.
    pub reconciled: Option<&'a str>,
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
    /// The start of the forge in which that write was sent, until its end is known.
    pub sent: Option<String>,
    /// v3 had the right, or may have had it, and its lander has not stated since then that
    /// nothing is left. No other change of the rule ends that.
    pub owes: bool,
    /// `main` and the mark when both were found stopped, until the window is there.
    pub closed: Option<(String, String)>,
    /// The last mark that was seen. One that is gone is no fence.
    pub mark: Option<String>,
    /// What identified the receiver, and the one that the mark named then.
    pub guard: Option<(String, String)>,
    /// `main` as the last run that ended well saw it.
    pub main: Option<String>,
    /// `main` up to which each stack's records and checks were known to be.
    pub v2_main: Option<String>,
    pub v3_main: Option<String>,
    /// `main` when v3's last window was closed.
    pub left: Option<String>,
    /// The place of the hub's events when v3's last window was closed.
    pub place: Option<u64>,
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
    /// Who has the right to move `main`, and who of them can use it now.
    pub rights: Vec<Holder>,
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
            // [Self::unrepresentable] has the changes that would not come back.
            let others = new.len() > side.statuses.len();
            let on = !side.statuses.is_empty() || on && (others || old.is_empty());
            // The list goes whole, so it goes only where it has to change.
            let set = |all: &[String]| all.iter().cloned().collect::<BTreeSet<_>>();
            if set(&new) != set(&old) || on != (rule["enable_status_check"] == true) {
                fields["enable_status_check"] = on.into();
                fields[CONTEXTS] = json!(new);
            }
        }
        fields
    }

    /// A change of the statuses that would bring others into force, or end what is in force,
    /// with no way to tell afterwards.
    fn unrepresentable(&self, holder: Holder, rule: &Value) -> Option<String> {
        if self.side(holder).is_none_or(|s| s.statuses.is_empty()) {
            return None;
        }
        let old = listed(rule, CONTEXTS);
        let ours = |c: &String| self.v2.statuses.contains(c) || self.v3.statuses.contains(c);
        let others: Vec<_> = old.iter().filter(|c| !ours(c)).cloned().collect();
        match rule["enable_status_check"] == true {
            false if !others.is_empty() => Some(format!(
                "the rule of main names statuses that are switched off ({}). Those of {holder} \
                 would switch them on. Take them out, or switch them on, first",
                others.join(", ")
            )),
            true if old.is_empty() => Some(format!(
                "the rule of main asks for statuses and names none. Those of {holder} would end \
                 that. Name them, or switch it off, first"
            )),
            _ => None,
        }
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
            sent: None,
            owes: true,
            closed: None,
            mark: None,
            guard: None,
            main: None,
            v2_main: None,
            v3_main: None,
            left: None,
            place: None,
            windows: Vec::new(),
        }
    }

    /// What keeps v3 from being stopped for the repository. `owes`: a push of its lander can
    /// be left, and this change would let another land, or nobody.
    fn v3_halt(&self, v3: &Lander, owes: bool, mark: Option<&Mark>) -> Halt {
        let mut halt = Halt {
            lands: v3.running && !v3.followed,
            act: Vec::new(),
            unknown: v3.unknown.clone(),
        };
        match v3.asks {
            Some(0) => (),
            Some(n) => halt.act.push(format!(
                "v3 has {n} open land asks here. Stop new ones, and let these end or drop them"
            )),
            None if owes => halt
                .unknown
                .push("the hub has no queue of this repository from v3's lander".into()),
            None => (),
        }
        if !v3.followed {
            halt.act.push(
                "set `followed = true` for the repository in the landing rules, by install \
                 landing FILE --policy"
                    .into(),
            );
        }
        if !owes {
            return halt;
        }
        match (&v3.recovery, mark) {
            (None, _) => halt.unknown.push(
                "whether a push of v3's lander is still to be settled. The lander states no \
                 result of its recovery yet (hgl-ai#5425), so v3 keeps its right"
                    .into(),
            ),
            (Some(r), Some(m)) if r.mark == m.at && r.receiver == m.receiver => (),
            _ => halt.act.push(
                "the recovery that v3's lander states is of another mark or repository than \
                 the forge has. Let it settle again"
                    .into(),
            ),
        }
        halt
    }

    /// Whether the records and the checks of `holder` are known to be at this `main`. The
    /// operator says so. Where v3 has left another `main`, its lander's own statement has to
    /// be there too.
    fn reconciled(&self, holder: Holder, look: &Look) -> bool {
        let main = Some(look.forge.main.as_str());
        let v3_has = self.place.is_none()
            || self.left.as_deref() == main
            || look.v3.recorded.as_deref() == main;
        let said = look.reconciled == main;
        match holder {
            V2 => said || self.v2_main.as_deref() == main,
            V3 => said && v3_has || self.v3_main.as_deref() == main,
            Holder::None => true,
        }
    }

    fn has_main(&mut self, holder: Holder, main: &str) {
        match holder {
            V2 => self.v2_main = Some(main.into()),
            V3 => self.v3_main = Some(main.into()),
            Holder::None => (),
        }
    }

    /// The next step towards `to`. A write is given only with both stacks stopped.
    pub fn judge(&mut self, rules: &Rules, look: &Look, to: Holder, now: i64) -> Verdict {
        let seen = look.forge;
        let rule = &seen.rule;
        let mark = seen.mark.as_ref();
        let has = [V2, V3].map(|stack| rules.may(stack, rule));
        let there = holds(rule, &rules.fields(to, rule));
        let last = self.windows.last().map(|w| w.holder);
        self.owes |= has[1];
        let owes = self.owes && to != V3;
        let halts = [look.v2.clone(), self.v3_halt(look.v3, owes, mark)];
        let mut verdict = Verdict {
            next: Next::Wait,
            rights: Vec::new(),
            enabled: Vec::new(),
            act: rules.problems(rule),
            unknown: Vec::new(),
            notes: Vec::new(),
        };
        for (i, stack) in [V2, V3].into_iter().enumerate() {
            if has[i] {
                verdict.rights.push(stack);
                let user = rules.side(stack).map_or("", |s| s.principal.as_str());
                if halts[i].lands && seen.may_write.iter().any(|n| same(n, user)) {
                    verdict.enabled.push(stack);
                }
            }
        }
        // A change from another window, one that has not ended, or a holder that does not run:
        // what follows may switch it on, so nothing of it is passed over.
        let moving = !there
            || self.intent.is_some()
            || last.is_some_and(|h| h != to)
            || to != Holder::None && !verdict.enabled.contains(&to);
        if has[0] && has[1] {
            // No reason to wait: with both stopped, the next write takes it from both.
            verdict.notes.push(
                "BOTH v2 AND v3 HAVE THE RIGHT TO MOVE main. Stop both here, then run this with \
                 --to v3. With --to v2 v3's lander has to state first that nothing is left"
                    .into(),
            );
        }
        if let Some(sent) = &self.sent {
            // One that shows on the forge is over, and so is one of an earlier start of it.
            let shows = self
                .intent
                .is_some_and(|h| holds(rule, &rules.fields(h, rule)));
            if shows || sent != look.forge_run {
                self.sent = None;
            } else {
                verdict.act.push(
                    "an earlier change of the rule had no answer, and the forge could still \
                     apply it. Restart the forge's service, which ends it, and run this again"
                        .into(),
                );
            }
        }
        let named = mark.map_or("", |m| m.receiver.as_str());
        match look.guard {
            Err(why) => verdict.unknown.push(format!(
                "whether the receiver guards v3's mark: {why}. install landing FILE puts it in \
                 order"
            )),
            Ok(is) => {
                let old = self.guard.as_ref();
                if owes && old.is_some_and(|(was, mark)| was != is && mark == named) {
                    verdict.act.push(
                        "the receiver is another one than before, and v3's mark is from before. \
                         Let v3's lander make a new mark while it serves the repository"
                            .into(),
                    );
                }
            }
        }
        if mark.is_none() && self.mark.is_some() {
            verdict.act.push(
                "v3's mark is gone from the forge. Without it nothing refuses a late push of \
                 v3. Find out who took it, and let v3's lander make one before any change"
                    .into(),
            );
        }
        if let Some(side) = rules.side(to) {
            let may = seen.may_write.iter().any(|n| same(n, &side.principal));
            if !may {
                verdict.act.push(format!(
                    "{} may not write in the repository, so it could not land",
                    side.principal
                ));
            }
            for name in &side.statuses {
                let head = side.status_head.as_ref();
                match head.and_then(|h| seen.statuses.get(h)?.get(name)) {
                    Some(by) if same(by, &side.status_writer) => (),
                    Some(by) => verdict.act.push(format!(
                        "the status {name} at status_head is by {by}, not by {}",
                        side.status_writer
                    )),
                    None => verdict.unknown.push(format!(
                        "who writes the status {name} of {to}: status_head has none. Name a \
                         commit that {to} has judged"
                    )),
                }
            }
        }
        verdict
            .act
            .extend(rules.unrepresentable(to, rule).filter(|_| !there));
        let own = [&look.v2.unknown, &look.v3.unknown];
        for ((stack, halt), own) in [V2, V3].into_iter().zip(halts).zip(own) {
            // The holder of a window that is there runs. What is not known of it still counts.
            if moving || stack != to {
                verdict.act.extend(halt.act);
                verdict.unknown.extend(halt.unknown);
            } else {
                verdict.unknown.extend(own.iter().cloned());
            }
        }
        let at = (
            seen.main.clone(),
            mark.map(|m| m.at.clone()).unwrap_or_default(),
        );
        // The first write is the only one that a push can still have come before.
        let closing = !there && (has[0] || has[1]);
        if !closing
            && let Some(closed) = &self.closed
            && *closed != at
        {
            verdict.act.push(format!(
                "main or the mark moved while both were stopped: main was {} and is {}, the \
                 mark was {} and is {}. See whose push that was, then run this again",
                closed.0, at.0, closed.1, at.1
            ));
            if mark.is_some() || self.mark.is_none() {
                self.closed = Some(at);
            }
            return verdict;
        }
        if moving && !closing && !self.reconciled(to, look) {
            verdict.act.push(format!(
                "the records of {to} are not known to have main at {0}. Let {to} take that main \
                 into its records and refresh the checks that rest on an earlier one, then add \
                 --reconciled {0}",
                seen.main
            ));
            if to == V3 && look.reconciled == Some(seen.main.as_str()) {
                verdict.unknown.push(
                    "whether v3's lander has recorded that main: it has stated no landing with \
                     it since its last window"
                        .into(),
                );
            }
        }
        if !verdict.clear() {
            return verdict;
        }
        self.mark = mark.map(|m| m.at.clone());
        self.guard = look.guard.ok().map(|is| (is.to_owned(), named.to_owned()));
        // What the lander owed was just shown to be settled.
        self.owes &= !owes;
        if there {
            if moving {
                self.has_main(to, &seen.main);
            }
            self.end(to, &seen.main, now, &mut verdict);
            return verdict;
        }
        // First nobody, then the one. So no moment has two.
        let write = if closing { Holder::None } else { to };
        if closing && has[1] {
            self.place = look.v3.tail;
            self.left = Some(seen.main.clone());
        }
        self.sent = Some(look.forge_run.into());
        self.closed = Some(at);
        self.intent = Some(write);
        verdict.next = Next::Write(write);
        verdict
    }

    fn end(&mut self, holder: Holder, main: &str, now: i64, verdict: &mut Verdict) {
        let same_window = self.windows.last().is_some_and(|w| w.holder == holder);
        let before = self.main.as_deref();
        if let Some(before) = before.filter(|m| same_window && *m != main) {
            let note = format!("main went from {before} to {main} in the window of {holder}");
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

/// What root knows of the installation that it means. The v3 user's part compares its own.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ask {
    /// `owner/name`.
    pub repository: String,
    pub api_base: String,
    /// The lander's own address of the forge, `{repo}` for the name.
    pub lander_url: String,
    pub hub: String,
    /// The landing rules in force, as root has read them.
    pub policy: Policy,
    /// The place of the events from which on a landing counts as recorded since.
    pub after: Option<u64>,
}

/// `install window-lander`, as the v3 user: what v3's lander shows of the repository.
pub async fn lander(host: &Host, ask: &Ask) -> Result<()> {
    let label = pair::label(&host.home, "lander");
    let mut out = Lander::default();
    // Its manager says what it is. That it does not answer is no state.
    match linux::control(
        &host.home,
        &["show", "-p", "ActiveState", "--value", &label],
    ) {
        Ok(state) if !state.is_empty() => {
            out.running = !matches!(state.as_str(), "inactive" | "failed");
        }
        _ => out
            .unknown
            .push("v3's lander: its service manager does not say whether it runs".into()),
    }
    if let Err(e) = shown(host, ask, &mut out).await {
        out.unknown.push(format!("v3's lander: {e:#}"));
    }
    // `report!` runs its arguments in a closure, which takes no `?`.
    let said = serde_json::to_string(&out)?;
    report!("{said}");
    Ok(())
}

async fn shown(host: &Host, ask: &Ask, out: &mut Lander) -> Result<()> {
    let s = host.settings()?;
    let (owner, name) = ask.repository.split_once('/').context("no repository")?;
    ensure!(
        s.endpoint == ask.hub,
        "its hub is not the one of this installation"
    );
    let pin = s
        .landing
        .as_ref()
        .context("it has no landing rules pinned")?;
    ensure!(
        pin.path == ask.policy.path && pin.sha256 == ask.policy.sha256,
        "the landing rules that it has pinned are not those that root reads"
    );
    doctor::landing(pin, &host.home)?;
    doctor::readers_agree(host, &s, pin)?;
    let service = host.managed.read(&host.base.join("services/lander.toml"))?;
    let service: toml::Table = toml::from_str(&service.context("the lander is not staged")?)
        .map_err(|_| anyhow::anyhow!("invalid service file"))?;
    let url = service
        .get("lander")
        .and_then(|l| l.get("forge")?.get("url"));
    ensure!(
        url.and_then(|u| u.as_str()) == Some(ask.lander_url.as_str()),
        "it lands at another address than FILE names"
    );
    let adaptor = doctor::adaptor(host)?;
    let word = |key: &str| adaptor.get(key).and_then(|v| v.as_str());
    let watched = adaptor.get("repositories").and_then(|v| v.as_array());
    ensure!(
        word("api_base") == Some(ask.api_base.as_str())
            && word("owner").is_some_and(|o| same(o, owner))
            && watched.is_some_and(|all| all.iter().any(|r| r.as_str() == Some(name))),
        "the forge adaptor watches another forge, owner or repository"
    );
    ensure!(
        doctor::main_branch(&adaptor) == "main",
        "the forge adaptor reads another branch than main"
    );
    let rules: toml::Table = toml::from_str(&std::fs::read_to_string(&pin.path)?)
        .map_err(|_| anyhow::anyhow!("invalid landing rules"))?;
    let gate = rules.get("github").and_then(|g| g.get("gate")?.get(name));
    let gate = gate.with_context(|| format!("the landing rules have no {name}"))?;
    out.followed = gate.get("followed").and_then(|v| v.as_bool()) == Some(true);

    let hub = doctor::operator(host, &s).await?;
    let key = key_token(name).map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(doc) = hub.doc_get(&format!("doc.lander.queue.{key}")).await? {
        out.asks = Some(queue(&doc.value, name)?);
    }
    let tail = hub.events_tail().await?;
    out.tail = Some(tail.seq);
    if let Some(after) = ask.after.filter(|after| *after <= tail.seq) {
        out.recorded = recorded(&hub, name, Place::new(&tail.stream, after), &tail).await?;
    }
    Ok(())
}

/// The open asks of a `doc.lander.queue.v1`.
fn queue(value: &Value, name: &str) -> Result<usize> {
    let known = reader::accepts("doc.lander.queue.v1", value) && value["repo"] == name;
    let asks = value["asks"].as_array().filter(|_| known);
    Ok(asks.context("its queue cannot be read")?.len())
}

/// `main` after the newest landing of the repository that v3's lander stated after `at`. What
/// cannot be read could be a newer one, so nothing older counts past it.
async fn recorded(
    hub: &dyn Hub,
    name: &str,
    mut at: Place,
    tail: &Place,
) -> Result<Option<String>> {
    let landed = [LANDED.to_owned()];
    let mut main = None;
    loop {
        let step = hub.event_next(&landed, &at, tail).await?;
        match &step {
            EventStep::Event(m) => {
                let about = m.env.about.as_ref().and_then(|a| a.repo.as_deref());
                if about == Some(name) {
                    let good = m.env.sender == "lander"
                        && m.env.v == 1
                        && reader::accepts("evt.lander.landed.v1", &m.body);
                    let is = m.body["merge"]["resulting_main"].as_str();
                    main = is.filter(|_| good).map(str::to_owned);
                }
            }
            EventStep::Unread(_) | EventStep::Gap { .. } => main = None,
            EventStep::Passed(_) => (),
            EventStep::End => return Ok(main),
        }
        at = step.place().context("the hub gives no place")?.clone();
    }
}

#[cfg(test)]
mod tests;
