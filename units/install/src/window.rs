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
use hgl_ai_kit::{Check, EventStep, Hub, Level, Place, hub::is_head, key_token};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

const PUSH: &str = "push_whitelist_usernames";
const MERGE: &str = "merge_whitelist_usernames";
const CONTEXTS: &str = "status_check_contexts";
const LANDED: &str = "evt.lander.landed";
/// So many of the last windows, and of the last writes, stay in the record.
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

/// What the operator asks for, after `install window FILE`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Words<'a> {
    pub to: Option<Holder>,
    pub reconciled: Option<&'a str>,
    /// Why to go on although v3's lander states no result.
    pub despite: Option<&'a str>,
}

impl<'a> Words<'a> {
    pub fn read(words: &[&'a str]) -> Result<Self> {
        let mut out = Self::default();
        for pair in words.chunks(2) {
            let fits = match pair {
                ["--to", to] if out.to.is_none() => {
                    out.to = Holder::read(to);
                    out.to.is_some()
                }
                ["--reconciled", main] => out.reconciled.replace(*main).is_none(),
                ["--despite", why] => out.despite.replace(*why).is_none(),
                _ => false,
            };
            ensure!(fits, "unknown words after FILE, see help install");
        }
        ensure!(
            out.to.is_some() || words.is_empty(),
            "--reconciled and --despite need --to"
        );
        if let Some(why) = out.despite {
            ensure!(
                out.to != Some(V3),
                "--despite is for --to v2 and --to none. v3's lander settles its own pushes"
            );
            ensure!(
                !why.trim().is_empty() && why.len() <= 500 && !why.contains(char::is_control),
                "--despite needs its reason, one line of at most 500 bytes"
            );
        }
        Ok(out)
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
    /// Who else may be on the lists of `main`: the owner's own user. A write takes it off, and
    /// a person puts it back. Sent again it could undo that somebody just took it off.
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

/// Up to where the hub's events were read for the landings that v3's lander has stated.
#[derive(Clone, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    /// When the hub made the stream. One that was made again has other events at each place.
    pub made: String,
    pub place: u64,
    /// `main` after the newest landing of the repository up to there.
    pub stated: Option<String>,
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
    /// What its health check `landing` says of the repository, or why that is not known. Only
    /// one that runs is asked.
    pub trouble: Option<String>,
    /// What it has stated, as far as that was read.
    pub read: Option<Checkpoint>,
    /// The newest place of the hub's events.
    pub tail: Option<u64>,
    /// Why any of it is not known.
    pub unknown: Vec<String>,
}

/// Who sends a write, to tell later that it cannot send it any more. It has no secret.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sender {
    /// The temporary administrator of the run.
    pub administrator: String,
    /// The forge that has it: its settings file and its address.
    pub forge: String,
}

impl Lander {
    /// Whether what it has stated was read up to the newest event.
    fn is_read(&self) -> bool {
        self.tail.is_some() && self.read.as_ref().map(|r| r.place) == self.tail
    }
}

pub struct Look<'a> {
    pub forge: &'a Seen,
    /// What the live receiver says that it is, or why it is not known to guard the mark.
    pub guard: Result<&'a str, &'a str>,
    /// This run.
    pub sender: &'a Sender,
    /// When the forge's process started. What an earlier one was asked is over.
    pub forge_since: i64,
    pub v2: &'a Halt,
    pub v3: &'a Lander,
    /// The `main` that the operator says the incoming stack's own records have.
    pub reconciled: Option<&'a str>,
    /// Who goes on without a result of v3's lander, and why.
    pub despite: Option<(&'a str, &'a str)>,
}

/// The operator's word in the place of a result that v3's lander did not state.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Despite {
    pub who: String,
    /// Seconds since 1970.
    pub at: i64,
    pub why: String,
    pub to: Holder,
    pub main: String,
    /// What the three sources showed then.
    pub queue: String,
    pub health: String,
    pub mark: String,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub holder: Holder,
    /// Seconds since 1970, and `main` at that time.
    pub at: i64,
    pub main: String,
}

/// Who may push and who may merge, as the rule of `main` has it.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lists {
    pub push: Vec<String>,
    pub merge: Vec<String>,
}

impl Lists {
    fn of(rule: &Value) -> Self {
        Self {
            push: listed(rule, PUSH),
            merge: listed(rule, MERGE),
        }
    }
}

/// A write of the two lists. The forge takes no condition with it, so an edit that a person
/// made in that moment is lost. By this it can be found and made again.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Written {
    /// Seconds since 1970.
    pub at: i64,
    pub to: Holder,
    /// At the last read before it.
    pub before: Lists,
    /// At the first read after it, which can be the next run's.
    pub after: Option<Lists>,
}

/// What a later run needs. It has names and commits, and no credential.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub v: u32,
    pub repository: String,
    /// The write that was asked for last, until its window is there.
    pub intent: Option<Holder>,
    /// Who sent a write whose answer nobody has. What the forge shows is no proof that it is
    /// over.
    pub late: Option<Sender>,
    /// When the administrator was gone with which that write was sent. After that the forge
    /// takes it no more, and a forge that started later does not have it.
    pub fenced: Option<i64>,
    /// v3 had the right, or may have had it, and its lander has not stated since then that
    /// nothing is left. Nothing else ends it. The operator's word is for one change.
    pub owes: bool,
    /// The holder to whom the operator's word gave the window. It ends with anything that v3
    /// could have done since.
    pub covered: Option<Holder>,
    /// `main` and the mark when both were found stopped, until the window is there.
    pub closed: Option<(String, String)>,
    /// The last mark that was seen. One that is gone is no fence.
    pub mark: Option<String>,
    /// `main` as the last run that ended well saw it.
    pub main: Option<String>,
    /// `main` up to which each stack's records and checks were known to be.
    pub v2_main: Option<String>,
    pub v3_main: Option<String>,
    /// v3's window was changed by another way than this command and the lander's result. What
    /// v3 knows of `main` is then only what its lander states.
    pub doubt: bool,
    /// `main` when v3's last window was closed.
    pub left: Option<String>,
    /// What v3's lander has stated, as far as an earlier run has read it.
    pub read: Checkpoint,
    pub windows: Vec<Window>,
    /// Each time that the operator went on without a result of v3's lander.
    pub despite: Vec<Despite>,
    pub writes: Vec<Written>,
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

    /// The two lists of the rule that this command sets, for this holder and nobody else. No
    /// other field is sent, since somebody could have changed it in that moment. What they have
    /// to be is in [Self::problems] and [Self::statuses].
    pub fn fields(&self, holder: Holder) -> Value {
        let push: Vec<_> = self
            .side(holder)
            .map(|s| &s.principal)
            .into_iter()
            .collect();
        // v3's lander merges by its push alone.
        let merge = if holder == V2 { push.clone() } else { vec![] };
        json!({ PUSH: push, MERGE: merge })
    }

    /// The rule without those who may stay, and who of them is on its lists.
    fn bare(&self, rule: &Value) -> (Value, Vec<String>) {
        let (mut bare, mut kept) = (rule.clone(), Vec::new());
        for key in [PUSH, MERGE] {
            let keep = |n: &String| self.keep.iter().any(|k| same(k, n));
            let (own, rest): (Vec<_>, Vec<_>) = listed(rule, key).into_iter().partition(keep);
            bare[key] = json!(rest);
            kept.extend(own.into_iter().map(|n| format!("{n} ({key})")));
        }
        (bare, kept)
    }

    /// What a person has to change in the required statuses before `holder` gets the window:
    /// its own are required, and those that the other stack alone writes are not.
    fn statuses(&self, holder: Holder, rule: &Value) -> Vec<String> {
        let (own, other) = match holder {
            V2 => (&self.v2.statuses, &self.v3.statuses),
            V3 => (&self.v3.statuses, &self.v2.statuses),
            Holder::None => return Vec::new(),
        };
        let mut now = listed(rule, CONTEXTS);
        if rule["enable_status_check"] != true {
            now.clear();
        }
        let missing = own.iter().filter(|c| !now.contains(c)).map(|c| {
            format!(
                "the rule of main does not require the status {c} of {holder}. Add it on the \
                 forge. This command does not change the statuses"
            )
        });
        let foreign = other.iter().filter(|c| now.contains(c) && !own.contains(c));
        let foreign = foreign.map(|c| {
            format!(
                "the rule of main requires the status {c}, which {holder} does not write. Take \
                 it out on the forge. This command does not change the statuses"
            )
        });
        missing.chain(foreign).collect()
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
            late: None,
            fenced: None,
            owes: true,
            covered: None,
            closed: None,
            mark: None,
            main: None,
            v2_main: None,
            v3_main: None,
            doubt: false,
            left: None,
            read: Checkpoint::default(),
            windows: Vec::new(),
            despite: Vec::new(),
            writes: Vec::new(),
        }
    }

    /// The administrator that sent the write is gone from its forge, since now at the latest.
    pub fn fence(&mut self, now: i64) {
        if self.late.is_some() && self.fenced.is_none() {
            self.fenced = Some(now);
        }
    }

    /// The rule was read. Whether that was the first time after the last write, which is
    /// then kept. Older ones go only here: until then the last can turn out to be unsent.
    pub fn read_back(&mut self, rule: &Value) -> bool {
        let last = self.writes.last_mut().filter(|w| w.after.is_none());
        let Some(last) = last else {
            return false;
        };
        last.after = Some(Lists::of(rule));
        let over = self.writes.len().saturating_sub(WINDOWS);
        self.writes.drain(..over);
        true
    }

    /// The write that was asked for last was never sent.
    pub fn unsent(&mut self) {
        self.late = None;
        self.writes.pop();
    }

    /// From where on the statements of v3's lander are to be read, where they are needed.
    pub fn after(&self) -> Option<Checkpoint> {
        let needed = self.doubt || self.left.is_some();
        needed.then(|| self.read.clone())
    }

    /// What a look keeps of all that it judged: what it saw of v3, which can be gone by the
    /// next run, and how far it read.
    pub fn seen(&self, by: &Self) -> Self {
        Self {
            owes: by.owes,
            covered: by.covered,
            doubt: by.doubt,
            v3_main: by.v3_main.clone(),
            left: by.left.clone(),
            read: by.read.clone(),
            ..self.clone()
        }
    }

    /// What keeps v3 from being stopped for the repository. `owes`: a push of its lander can
    /// be left, and this change would let another land, or nobody. `despite`: the operator
    /// takes that on, where the lander states nothing and nothing shows a push under way.
    fn v3_halt(&self, v3: &Lander, owes: bool, despite: bool, mark: Option<&Mark>) -> Halt {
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
        // For a change by the operator's word one that is stopped is enough. That its manager
        // does not answer is in `unknown`.
        let stopped = owes && despite && v3.recovery.is_none() && !v3.running;
        if !v3.followed && !stopped {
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
            (None, _) if despite => {
                if mark.is_none() {
                    halt.act.push(
                        "--despite needs v3's mark on the forge. Without one nothing refuses \
                         what its lander has sent before"
                            .into(),
                    );
                }
                if let Some(why) = &v3.trouble {
                    halt.act.push(format!(
                        "v3's lander reports: {why}. --despite does not go past that. Let it \
                         settle"
                    ));
                }
            }
            (None, _) => halt.unknown.push(
                "whether a push of v3's lander is still to be settled. The lander states no \
                 result of its recovery yet (hgl-ai#5425), so v3 keeps its \
                 right. The operator can go on with --despite REASON"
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
        let stated = self.read.stated.as_deref() == main && look.v3.is_read();
        let v3_has = match self.doubt {
            true => stated,
            // Without a window of v3 before there is nothing that it could have left.
            false => stated || self.left.is_none() || self.left.as_deref() == main,
        };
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
        let (bare, kept) = rules.bare(rule);
        let there = holds(&bare, &rules.fields(to));
        // The first write is the only one that a push can still have come before.
        let closing = !there && (has[0] || has[1]);
        let last = self.windows.last().map(|w| w.holder);
        if let Some(read) = &look.v3.read {
            self.read = read.clone();
        }
        // Only v3's lander moves the mark. Outside a window of its own, and with no change of
        // this command under way, it had the right or took it.
        let active = last != Some(V3)
            && self.intent.is_none()
            && self
                .mark
                .as_ref()
                .is_some_and(|was| mark.is_some_and(|m| m.at != *was));
        // v3's window was changed by another way than this command's.
        let lost = last == Some(V3) && !has[1] && self.intent.is_none();
        let drift = has[0] && has[1] || lost || active;
        if has[1] || drift {
            self.owes = true;
            self.covered = None;
        }
        if drift {
            self.doubt = true;
        }
        // The whole change, up to its end. A word or a result has to hold at each step of it,
        // and again where v3 could have done anything since.
        let changing = !there || self.intent.is_some() || last != Some(to);
        let owes = self.owes && to != V3 && (changing || self.covered != Some(to));
        let excused = look.despite.filter(|_| owes && look.v3.recovery.is_none());
        if self.doubt {
            // What v3 was known to have counts no more. The newest landing that its lander has
            // stated has to be of the `main` that is there.
            (self.v3_main, self.left) = (None, None);
        }
        let halts = [
            look.v2.clone(),
            self.v3_halt(look.v3, owes, look.despite.is_some(), mark),
        ];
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
        if self.late.is_some() {
            // The start of another forge ends nothing on the one that has the write.
            let same_forge = self.late.as_ref().map(|l| &l.forge) == Some(&look.sender.forge);
            if same_forge && self.fenced.is_some_and(|at| look.forge_since > at) {
                (self.late, self.fenced) = (None, None);
            } else {
                verdict.act.push(
                    "an earlier change of the rule had no answer, and the forge could still \
                     apply it. Restart the forge's service, which ends it, and run this again"
                        .into(),
                );
            }
        }
        match (look.guard, mark) {
            (Err(why), _) => verdict.unknown.push(format!(
                "whether the receiver guards v3's mark: {why}. install landing FILE puts it in \
                 order"
            )),
            // The receiver takes only a mark that names it, and only from v3's lander.
            (Ok(live), Some(mark)) if owes && mark.receiver != live => verdict.act.push(
                "v3's mark is of another receiver than the live one, as after `renew`, so it is \
                 no fence there. Let v3's lander make a new mark while it serves the repository"
                    .into(),
            ),
            _ => (),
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
        // While somebody still has the right, its statuses stay in force.
        if !closing {
            verdict.act.extend(rules.statuses(to, rule));
        }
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
            if to == V3 && !look.v3.is_read() {
                verdict.unknown.push(match &look.v3.read {
                    Some(read) => format!(
                        "what v3's lander has stated: the hub's events are read up to {} of {}. \
                         Run this again, it goes on from there",
                        read.place,
                        look.v3.tail.unwrap_or_default()
                    ),
                    None => "what v3's lander has stated: it is not read. Run this again".into(),
                });
            } else if to == V3 && look.reconciled == Some(seen.main.as_str()) {
                verdict.unknown.push(
                    "whether v3's lander has recorded that main: the newest landing that it has \
                     stated is of another"
                        .into(),
                );
            }
        }
        if !verdict.clear() {
            return verdict;
        }
        self.mark = mark.map(|m| m.at.clone());
        if let Some((who, why)) = excused {
            verdict.notes.push(
                "NOT PROVEN: that no push of v3's lander is on its way. Its queue does not have \
                 an override's, and its health can come before its first look. One that comes \
                 after the rule has changed finds no right on main. One that landed before that \
                 is stated late, when v3 serves the repository again"
                    .into(),
            );
            let word = Despite {
                who: who.into(),
                at: now,
                why: why.into(),
                to,
                main: seen.main.clone(),
                queue: "no open ask".into(),
                health: match look.v3.running {
                    true => "it names nothing of the repository".into(),
                    false => "the lander is stopped, so it was not asked".into(),
                },
                mark: at.1.clone(),
            };
            // Once for a change, and again if anything of it is another.
            let same_word = |last: &Despite| {
                let at = word.at;
                self.intent.is_some() && Despite { at, ..last.clone() } == word
            };
            if !self.despite.last().is_some_and(same_word) {
                self.despite.push(word);
            }
            let over = self.despite.len().saturating_sub(WINDOWS);
            self.despite.drain(..over);
            self.doubt = true;
            (self.v3_main, self.left) = (None, None);
        }
        if there {
            if moving {
                self.has_main(to, &seen.main);
            }
            // Only where it was just seen that v3 has this main. One that runs is not asked.
            if to == V3 && moving {
                self.doubt = false;
            }
            if owes {
                match excused {
                    Some(_) => self.covered = Some(to),
                    None => self.owes = false,
                }
            }
            self.end(to, &seen.main, now, &mut verdict);
            return verdict;
        }
        // First nobody, then the one. So no moment has two.
        let write = if closing { Holder::None } else { to };
        if closing && has[1] && owes && !self.doubt && last != Some(V2) {
            // v3 alone could land up to here, and its lander has settled all of it.
            self.left = Some(seen.main.clone());
        }
        if !kept.is_empty() {
            verdict.notes.push(format!(
                "this takes off the lists of main: {}. Who shall be there puts it back on the \
                 forge, once the window is given",
                kept.join(", ")
            ));
        }
        // The write is refused if the rule is another one by then, so these are its lists.
        self.writes.push(Written {
            at: now,
            to: write,
            before: Lists::of(rule),
            after: None,
        });
        (self.late, self.fenced) = (Some(look.sender.clone()), None);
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
}

/// What `install window-landed` is asked. It has a call and a time of its own, since what it
/// has read has to get back also where all else is slow.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskLanded {
    /// The repository's name, without its owner.
    pub name: String,
    pub hub: String,
    pub after: Checkpoint,
    /// So long root waits for the whole call.
    pub within_ms: u64,
}

/// Its answer.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Landed {
    pub read: Checkpoint,
    /// The newest place of the hub's events.
    pub tail: u64,
}

/// `install window-landed`, as the v3 user: what v3's lander has stated, as far as the time
/// lets it be read. `started` is the begin of the whole call.
pub async fn landed(started: tokio::time::Instant, host: &Host, ask: &AskLanded) -> Result<()> {
    let s = host.settings()?;
    ensure!(
        s.endpoint == ask.hub,
        "its hub is not the one of this installation"
    );
    let hub = doctor::operator(host, &s).await?;
    let landed = statements(&hub, &ask.name, &ask.after, read_until(started, ask)).await?;
    let from = match landed.read.made == ask.after.made {
        true => ask.after.place,
        false => 0,
    };
    ensure!(
        landed.read.place > from || landed.read.place == landed.tail,
        "no time was left to read it. Give step_wait more"
    );
    let said = serde_json::to_string(&landed)?;
    report!("{said}");
    Ok(())
}

/// The last quarter is for the check of the stream and the way back.
fn read_until(started: tokio::time::Instant, ask: &AskLanded) -> tokio::time::Instant {
    started + Duration::from_millis(ask.within_ms / 4 * 3)
}

/// `install window-lander`, as the v3 user: what v3's lander shows of the repository.
pub async fn lander(host: &Host, ask: &Ask) -> Result<()> {
    let mut out = Lander::default();
    // Its manager says what it is, of each service that can be the lander's: a move between
    // the two slots that was cut off can have left one that runs and is not enabled.
    match pair::runs("lander", |args| linux::control(&host.home, args)) {
        Ok(runs) => out.running = runs,
        Err(e) => out.unknown.push(format!(
            "v3's lander: its service manager does not say whether it runs: {e:#}"
        )),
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
    doctor::landing(pin, &host.home, &host.root)?;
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
    // An ask to one that is stopped would wait on the hub for its start. Only `--despite` goes
    // by this, so an answer that fails holds nothing else up.
    if out.running {
        let health = async {
            let seconds = s.limits.connected_health(&hub, &s.host).await?;
            let wait = Duration::from_secs(seconds.into());
            let checks = doctor::service_within(&hub, "lander", None, wait).await?;
            trouble(&checks, name)
        };
        out.trouble = match health.await {
            Ok(trouble) => trouble,
            Err(e) => Some(format!("its health is not known: {e:#}")),
        };
    }
    Ok(())
}

/// What the health check `landing` says of a repository, among the others.
fn trouble(checks: &[Check], name: &str) -> Result<Option<String>> {
    let mut rows = checks.iter().filter(|c| c.name == "lander landing");
    let row = rows.next().context("it has no check `landing`")?;
    ensure!(rows.next().is_none(), "it has `landing` twice");
    if row.level == Level::Ok {
        return Ok(None);
    }
    // As the lander writes it: `REPOSITORY: WHY`, one after the other.
    let each: Vec<_> = row
        .detail
        .split(" | ")
        .map(|e| e.split_once(": "))
        .collect();
    let is_name = |n: &str| {
        !n.is_empty()
            && n.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    ensure!(
        each.iter()
            .all(|e| e.is_some_and(|(n, why)| is_name(n) && !why.is_empty())),
        "its check `landing` is not ok, and does not say of what"
    );
    let own = each.into_iter().flatten().find(|(n, _)| *n == name);
    Ok(own.map(|(_, why)| why.to_owned()))
}

/// The open asks of a `doc.lander.queue.v1`.
fn queue(value: &Value, name: &str) -> Result<usize> {
    let known = reader::accepts("doc.lander.queue.v1", value) && value["repo"] == name;
    let asks = value["asks"].as_array().filter(|_| known);
    Ok(asks.context("its queue cannot be read")?.len())
}

/// What v3's lander has stated of the repository, from a checkpoint on and up to the
/// deadline, with the newest place of the hub's events.
async fn statements(
    hub: &dyn Hub,
    name: &str,
    after: &Checkpoint,
    deadline: tokio::time::Instant,
) -> Result<Landed> {
    let made = async || -> Result<String> {
        Ok(format!("{:?}", hub.stream_state("evt.>").await?.created))
    };
    let (before, tail) = (made().await?, hub.events_tail().await?);
    // A stream that was made again begins anew, however many events it has by now.
    let start = match after.made == before && after.place <= tail.seq {
        true => after.clone(),
        false => Checkpoint {
            made: before,
            ..Checkpoint::default()
        },
    };
    let landed = [LANDED.to_owned()];
    let next =
        async |at: &Place| -> Result<EventStep> { Ok(hub.event_next(&landed, at, &tail).await?) };
    let read = recorded(next, name, start, &tail, deadline).await?;
    ensure!(
        made().await? == read.made,
        "the hub's events were made again while they were read"
    );
    let tail = tail.seq;
    Ok(Landed { read, tail })
}

/// The same, by one event after the other. What cannot be read could be a newer landing, so
/// nothing older counts past it. At the deadline it ends with what it has by then.
async fn recorded(
    mut next: impl AsyncFnMut(&Place) -> Result<EventStep>,
    name: &str,
    mut read: Checkpoint,
    tail: &Place,
    deadline: tokio::time::Instant,
) -> Result<Checkpoint> {
    let mut at = Place::new(&tail.stream, read.place);
    loop {
        let Ok(step) = tokio::time::timeout_at(deadline, next(&at)).await else {
            return Ok(read);
        };
        let step = step?;
        match &step {
            EventStep::Event(m) => {
                let about = m.env.about.as_ref();
                let about = about.filter(|a| a.repo.as_deref() == Some(name));
                if let Some(about) = about {
                    // The schema of the body leaves the envelope to its reader.
                    let head = about.head.as_deref();
                    let good = m.env.sender == "lander"
                        && m.env.v == 1
                        && about.pr.is_some_and(|pr| pr > 0)
                        && head.is_some_and(|h| is_head(h) && h.bytes().any(|b| b != b'0'))
                        && reader::accepts("evt.lander.landed.v1", &m.body);
                    // Each landing of a train names the train's `main`. Until its last one
                    // is there, some of them are not stated.
                    let whole = m.body.get("train_remaining").is_none();
                    let is = m.body["merge"]["resulting_main"].as_str();
                    read.stated = is.filter(|_| good && whole).map(str::to_owned);
                }
            }
            EventStep::Unread(_) | EventStep::Gap { .. } => read.stated = None,
            EventStep::Passed(_) => (),
            EventStep::End => {
                read.place = tail.seq;
                return Ok(read);
            }
        }
        at = step.place().context("the hub gives no place")?.clone();
        read.place = at.seq;
    }
}

#[cfg(test)]
mod tests;
