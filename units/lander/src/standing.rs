//! Where an ask stands: v2's nine prerequisites (`crates/gh/src/land/check.rs`
//! `NAMES`, `Line`, `Report`), filled by the same judge that dispatches.
use crate::{
    evidence::WriterConflict,
    git::full_head,
    history::View,
    journal::GateUnit,
    judgement::{self, Basis, Judgement, Line, Need, Needed, Told},
    overrides::is_plain,
    queue::LandAsk,
    redact::redact,
    risk::At,
};
use hgl_ai_kit::Hub;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const NAMES: [&str; 9] = [
    "pull request",
    "receipt",
    "sign-off",
    "findings",
    "gate",
    "merges",
    "holds",
    "land ask",
    "batch",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Holds,
    Missing,
    Fails,
}

impl From<Status> for judgement::Status {
    fn from(status: Status) -> Self {
        match status {
            Status::Holds => Self::Holds,
            Status::Missing => Self::Missing,
            Status::Fails => Self::Fails,
        }
    }
}

/// The two words of `evt.lander.refused` that end an ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct End {
    pub failure: &'static str,
    pub kind: &'static str,
}

/// A reason with the prerequisite it belongs to. Without one, an error is
/// `missing` at the item that was being judged, and the ask waits.
#[derive(Debug, Clone)]
pub struct Unmet {
    item: Option<usize>,
    status: Status,
    end: Option<End>,
    why: String,
    /// The build or test run that was not run.
    lacked: Option<String>,
    /// No override lands this head either.
    gone: bool,
}

impl Unmet {
    /// Name the work of the gate that was not run.
    pub(crate) fn lacking(self, id: &str) -> Self {
        Self {
            lacked: Some(id.into()),
            ..self
        }
    }

    pub(crate) fn gate_failed(&self) -> bool {
        self.end.is_some_and(|end| end.failure == "build_failed")
    }

    pub(crate) fn is_end(&self) -> bool {
        self.end.is_some()
    }

    pub(crate) fn is_on(&self, item: usize) -> bool {
        self.item == Some(item)
    }
}

impl std::fmt::Display for Unmet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

impl std::error::Error for Unmet {}

/// The gate's work was not run. A new ask is needed for it.
pub(crate) fn not_run(why: String) -> Unmet {
    Unmet {
        item: None,
        status: Status::Missing,
        end: Some(End {
            failure: "build_not_run",
            kind: "BLOCKED",
        }),
        why,
        lacked: None,
        gone: false,
    }
}

/// The same reason, of this one of several targets.
pub(crate) fn of_target(unit: &str, e: anyhow::Error) -> anyhow::Error {
    match e.downcast::<Unmet>() {
        Ok(unmet) => Unmet {
            why: format!("{unit} {}", unmet.why),
            ..unmet
        }
        .into(),
        Err(e) => anyhow::anyhow!("{unit} {e:#}"),
    }
}

/// Missing, at another item than the one being judged.
pub(crate) fn on(item: usize, why: impl Into<String>) -> anyhow::Error {
    Unmet {
        item: Some(item),
        status: Status::Missing,
        end: None,
        why: why.into(),
        lacked: None,
        gone: false,
    }
    .into()
}

/// Failed at that item, until something changes on the forge. The ask waits.
pub(crate) fn fails(item: usize, why: impl Into<String>) -> anyhow::Error {
    Unmet {
        item: Some(item),
        status: Status::Fails,
        end: None,
        why: why.into(),
        lacked: None,
        gone: false,
    }
    .into()
}

/// Nothing that arrives later can change it for this ask.
pub(crate) fn ends(
    status: Status,
    failure: &'static str,
    kind: &'static str,
    why: impl Into<String>,
) -> anyhow::Error {
    Unmet {
        item: None,
        status,
        end: Some(End { failure, kind }),
        why: why.into(),
        lacked: None,
        gone: false,
    }
    .into()
}

pub(crate) fn blocked(why: impl Into<String>) -> anyhow::Error {
    ends(Status::Fails, "blocked", "BLOCKED", why)
}

/// This head cannot land any more, or not on this `main`, by an override either.
pub(crate) fn gone(kind: &'static str, why: impl Into<String>) -> anyhow::Error {
    Unmet {
        item: None,
        status: Status::Fails,
        end: Some(End {
            failure: "blocked",
            kind,
        }),
        why: why.into(),
        lacked: None,
        gone: true,
    }
    .into()
}

/// The head at which the chain of turns breaks.
#[derive(Debug)]
pub(crate) struct Broken(pub String);

impl std::fmt::Display for Broken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Broken {}

/// How long a line of a status is at most. The operator's command shows as much of a
/// refusal.
pub(crate) const LINE: usize = 512;

/// `why`, `then` and the operator's `command`, which always stays whole: the reason gets
/// what the command leaves. The reason is masked before it is cut, as half a secret has
/// no shape, and has only what the command shows of a refusal ([crate::overrides]).
pub(crate) fn way_past(why: &str, then: &str, command: &str) -> String {
    let mut why = why.to_owned();
    // Again, as a character that went can leave another shape.
    for _ in 0..2 {
        let plain = |c| if is_plain(c) { c } else { ' ' };
        why = redact(&why).chars().map(plain).collect();
    }
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    // Of a long command the shortest words are left, and something of the reason.
    let then = match LINE < command.len() + then.len() + 20 {
        true => ": ",
        false => then,
    };
    let room = LINE.saturating_sub(command.len() + then.len());
    let why: String = why.chars().take(room).collect();
    format!("{why}{then}{command}")
}

/// v2's status_line: printable ASCII, at most 512.
pub(crate) fn line(text: &str) -> String {
    redact(text)
        .chars()
        .map(|c| if c.is_ascii_graphic() { c } else { ' ' })
        .take(LINE)
        .collect()
}

#[derive(Debug, Clone)]
struct Row {
    stale: bool,
    status: Status,
    record: String,
    end: Option<End>,
    lacked: Option<String>,
}

/// The least tier of a change whose label is missing or below it, with what it rests on.
#[derive(Debug, Clone)]
pub(crate) struct Minimum {
    pub tier: u8,
    /// What the change was compared with: for a later train member no published `main`.
    pub main: String,
    pub risk: At,
}

impl Minimum {
    /// Nothing about the change came up to `tail`, and the risk document is still the one
    /// judged. That can change without an event. `view` ends where the judgement did.
    pub(crate) async fn stands(
        &self,
        hub: &dyn Hub,
        view: &mut View,
        tail: u64,
    ) -> anyhow::Result<bool> {
        if view.extend(hub, tail).await? {
            return Ok(false);
        }
        self.risk.verify(hub).await?;
        Ok(true)
    }
}

/// What the review stopped on, as data. The last one counts.
enum Against {
    Chain(String),
    Writers(Vec<String>),
}

#[derive(Default)]
pub struct Standing {
    pub(crate) risk_complete: bool,
    /// The risk document that the labels are of.
    pub(crate) risk_at: Option<hgl_ai_kit::hub::Revision>,
    /// The label that keeps a gate from starting, where its own has begun or passed, or where
    /// it needs none.
    pub(crate) waits: Option<String>,
    /// The forge has not read its labels again since the last news.
    pub(crate) unread: bool,
    /// The retained `doc.rules` revision used for review policy and flow rows.
    pub(crate) rules: Option<u64>,
    /// The landing settings text used for tier, bar, disjointness and platform selection.
    pub(crate) settings: Option<String>,
    pub(crate) flow: Option<crate::flow::Flow>,
    pub(crate) minimum: Option<Minimum>,
    join_failed: bool,
    rows: BTreeMap<usize, Row>,
    /// A tier that is missing or too low, also where another reason has its line.
    /// Only the local alarm reads it.
    shortfall: Option<String>,
    /// In the order judged, for a caller that needs every item to hold.
    pub(crate) first: Option<anyhow::Error>,
    against: Option<Against>,
    /// Who brought the owner's word for the ask, and its thread.
    pub(crate) word: Option<String>,
    /// No override lands this head now, so none is named.
    pub(crate) gone: bool,
    /// Judged from Ready without an open land ask.
    no_ask: bool,
}

/// Classify the original proof before a join-only failure moves to line 9.
/// A gate wait may mention an older build while its replacement is running.
fn stale_proof(item: usize, error: &anyhow::Error) -> bool {
    if error.is::<crate::contract_read::Rejected>() || error.is::<crate::tier::Shortfall>() {
        return true;
    }
    if !matches!(item, 2 | 3) {
        return false;
    }
    let why = error.to_string();
    why.contains("present visit")
        || why.contains("not asked for after the designer's read")
        || why.contains("hub storage time unavailable")
}

impl Standing {
    /// Record one check of an item. The first unmet one explains the item.
    /// Where the judge stops before an item, item 1 is unmet too: a reader then
    /// takes the item for not judged, and not for missing evidence.
    pub(crate) fn take<T>(&mut self, item: usize, checked: anyhow::Result<T>) -> Option<T> {
        self.join_failed |= item != 5 && item <= 7 && checked.is_err();
        self.record(item, checked)
    }

    fn record<T>(&mut self, item: usize, checked: anyhow::Result<T>) -> Option<T> {
        let e = match checked {
            Ok(v) => {
                self.rows.entry(item).or_insert(Row {
                    stale: false,
                    status: Status::Holds,
                    record: "ok".into(),
                    end: None,
                    lacked: None,
                });
                return Some(v);
            }
            Err(e) => e,
        };
        let stale = stale_proof(item, &e);
        self.note_shortfall(&e, e.to_string());
        self.record_error(item, e, stale);
        None
    }

    fn note_shortfall(&mut self, e: &anyhow::Error, why: String) {
        if e.is::<crate::tier::Shortfall>() {
            self.shortfall.get_or_insert_with(|| line(&why));
        }
    }

    fn record_error(&mut self, item: usize, e: anyhow::Error, stale: bool) {
        let unmet = e.downcast_ref::<Unmet>();
        self.gone |= unmet.is_some_and(|u| u.gone);
        let row = Row {
            stale,
            status: unmet.map_or(Status::Missing, |u| u.status),
            record: line(&if item == 2 && e.is::<Broken>() {
                format!("the chain of turns breaks at {e}")
            } else {
                e.to_string()
            }),
            end: unmet.and_then(|u| u.end),
            lacked: unmet.and_then(|u| u.lacked.clone()),
        };
        if let Some(Broken(at)) = e.downcast_ref()
            && full_head(at)
        {
            self.against = Some(Against::Chain(at.clone()));
        } else if let Some(conflict) = e.downcast_ref::<WriterConflict>() {
            self.against = Some(Against::Writers(conflict.wrote.clone()));
        }
        let item = unmet.and_then(|u| u.item).unwrap_or(item);
        let old = self.rows.get(&item);
        if old.is_none_or(|old| old.status < row.status) {
            self.rows.insert(item, row);
        }
        if item <= 7 {
            self.first.get_or_insert(e);
        }
    }

    pub(crate) fn apply(&mut self, flow: crate::flow::Flow) {
        if let Some(proof) = flow.unknown(false) {
            self.record::<()>(1, Err(on(1, format!("missing land proof {proof}"))));
        }
        if let Some(proof) = flow.unknown(true) {
            self.record::<()>(9, Err(on(9, format!("missing join proof {proof}"))));
        }
        self.flow = Some(flow);
    }

    /// A missing proof may block either step, both or neither. Structural
    /// errors (e.g. a moved head) always use take directly.
    pub(crate) fn proof<T>(&mut self, item: usize, result: anyhow::Result<T>) -> Option<T> {
        let land = self.needs(item);
        let join = self.flow.as_ref().is_none_or(|f| f.join(item));
        if let Err(e) = &result {
            // An actual finding or hold invalidates a member even when the
            // line is required only for landing.
            let veto = land
                && matches!(item, 4 | 7)
                && e.downcast_ref::<Unmet>()
                    .is_some_and(|u| u.status == Status::Fails);
            self.join_failed |= join || veto;
            if join && !land {
                let why = format!("cannot join: {e}");
                self.note_shortfall(e, why.clone());
                let reason = on(9, why);
                self.record_error(9, reason, stale_proof(item, e));
            }
        }
        if land {
            return self.record(item, result);
        }
        self.record(item, Ok(()));
        self.says(item, "not required to land under current rules");
        None
    }

    /// When both steps require a ready PR, leave the draft pending before
    /// judging anything that could end the ask, including unresolved threads.
    pub(crate) fn wait_for_draft(
        &mut self,
        draft: bool,
        threads: impl FnOnce() -> anyhow::Result<()>,
    ) -> bool {
        self.proof(1, crate::tier::require_ready(draft));
        if draft && self.needs(1) && self.flow.as_ref().is_none_or(|f| f.join(1)) {
            return true;
        }
        self.proof(4, threads());
        false
    }

    /// The receiver must have been asked about every issue in the refreshed
    /// evidence, even when the row omits merges.
    pub(crate) fn receiver_coverage(&mut self, risk: &crate::risk::At, asked: &[u64]) {
        self.take(6, risk.covered(asked));
    }

    /// A stale-main answer leaves the finding open without ending the ask.
    pub(crate) fn open_finding(&mut self, why: anyhow::Error) {
        self.join_failed |= self.needs(4);
        self.proof::<()>(4, Err(why));
    }

    pub(crate) fn needs(&self, item: usize) -> bool {
        self.flow.as_ref().is_none_or(|f| f.land(item))
    }

    /// Whether it keeps out what depends on it, as no gate of its own protects that.
    /// `rules`: the landing rules apply. Without their mark nothing tells what it has to prove.
    pub(crate) fn blocks_dependants(&self, rules: bool) -> bool {
        (rules && self.flow.as_ref().is_none_or(|f| f.mark.is_none()))
            || (!self.needs(5) && !self.holds())
    }

    /// Whether the item counts for joining a train or for landing.
    pub(crate) fn heeds(&self, item: usize) -> bool {
        self.needs(item) || self.flow.as_ref().is_some_and(|f| f.join(item))
    }

    pub(crate) fn can_join(&self) -> bool {
        !self.join_failed
            && (1..=7).all(|i| self.rows.contains_key(&i))
            && self.flow.as_ref().is_none_or(|f| {
                f.unknown(true).is_none() && (!f.join(5) || self.row(5).status == Status::Holds)
            })
    }

    pub(crate) fn join_gate(&self) -> bool {
        self.can_join() && (self.row(5).status != Status::Holds || !self.needs(5))
    }

    pub(crate) fn train_passed(&mut self) {
        self.rows.remove(&5);
        self.take(5, Ok(()));
        self.says(5, "train gate passed");
    }

    /// Say why an item holds, if it does.
    pub(crate) fn says(&mut self, item: usize, why: &str) {
        let row = self.rows.get_mut(&item);
        if let Some(row) = row.filter(|r| r.status == Status::Holds) {
            row.record = line(why);
        }
    }

    /// The service knows more about a gate that has not passed than the judge.
    pub(crate) fn replace(&mut self, item: usize, unmet: anyhow::Error) {
        self.rows.remove(&item);
        self.take::<()>(item, Err(unmet));
    }

    /// Record that this judgement was made from Ready without an open land ask.
    pub(crate) fn mark_no_ask(&mut self) {
        self.no_ask = true;
        self.take::<()>(9, Err(on(9, "land ask: missing")));
    }

    fn row(&self, item: usize) -> Row {
        self.rows.get(&item).cloned().unwrap_or(Row {
            stale: false,
            status: Status::Missing,
            record: "not judged: an earlier prerequisite is unmet".into(),
            end: None,
            lacked: None,
        })
    }

    pub(crate) fn stale_evidence(&self) -> Option<&str> {
        self.rows
            .values()
            .find(|row| row.status == Status::Missing && row.stale)
            .map(|row| row.record.as_str())
            .or(self.shortfall.as_deref())
    }

    pub fn holds(&self) -> bool {
        (1..=7).all(|n| self.row(n).status == Status::Holds)
    }

    /// Everything but the gate, so its build is worth asking for.
    pub fn only_gate_open(&self) -> bool {
        (1..=7).all(|n| (n == 5) != (self.row(n).status == Status::Holds))
    }

    pub(crate) fn train_recheck_pending(&self) -> bool {
        !self.only_gate_open() && self.end().is_none() && !self.is_kept_out()
    }

    /// Something other than the gate is known to be against it, such as a hold. What is only
    /// missing can be back at the next look.
    pub(crate) fn is_kept_out(&self) -> bool {
        self.rows
            .iter()
            .any(|(item, row)| *item != 5 && row.status == Status::Fails)
    }

    pub(crate) fn review_wait(&self) -> Option<&str> {
        let row = self.rows.get(&2)?;
        (row.status != Status::Holds).then_some(&row.record)
    }

    pub fn end(&self) -> Option<(End, String)> {
        (1..=7).find_map(|n| {
            let row = self.row(n);
            row.end.map(|end| (end, row.record))
        })
    }

    /// The gate's work whose lack ends the ask, by the ids that the watcher
    /// reports.
    pub fn lacked(&self) -> Vec<String> {
        let ended = (1..=7).map(|n| self.row(n)).find(|r| r.end.is_some());
        ended.and_then(|r| r.lacked).into_iter().collect()
    }

    /// The lines of the status that do not hold, for the record of an override.
    pub(crate) fn unmet(&self) -> Vec<Value> {
        let rows = (1..=7).map(|n| (n, self.row(n)));
        rows.filter(|(_, r)| r.status != Status::Holds)
            .map(|(n, r)| json!({"item":n,"name":NAMES[n - 1],"status":r.status,"record":r.record}))
            .collect()
    }

    /// What was judged of this head, as a value.
    pub fn judgement(&self, head: &str, main: Option<&str>) -> Judgement {
        self.judgement_at(head, 0, main)
    }

    /// What was judged of this head through EVT place `through`, as a value.
    pub fn judgement_at(&self, head: &str, through: u64, main: Option<&str>) -> Judgement {
        // Only a reason not to join makes a line of its own.
        let batch = self.rows.get(&9);
        let batch = Line {
            status: batch.map_or(judgement::Status::Holds, |row| row.status.into()),
            needed: Needed {
                join: true,
                land: false,
            },
            record: batch.map_or("land singly".into(), |row| row.record.clone()),
            exception: None,
            needs: if self.no_ask {
                vec![Need::Ask]
            } else {
                Vec::new()
            },
        };
        let wrote = match &self.against {
            Some(Against::Writers(wrote)) => Some(wrote.clone()),
            _ => None,
        };
        // The contract gives it for this head on the `main` that the status names.
        let minimum = self.minimum.as_ref();
        let minimum = minimum.filter(|minimum| main == Some(minimum.main.as_str()));
        let basis = Basis {
            through,
            rules: self.rules.filter(|&r| r > 0),
            settings: self.settings.clone().filter(|s| !s.is_empty()),
            main: main.map(str::to_owned),
        };
        Judgement::new(
            head.into(),
            basis,
            wrote,
            std::array::from_fn(|i| self.judged(i + 1)),
            batch,
            self.gone,
            minimum.map(|minimum| minimum.tier),
        )
    }

    /// One of the seven prerequisites.
    fn judged(&self, item: usize) -> Line {
        let flow = self.flow.as_ref();
        let row = self.rows.get(&item);
        let needs = match &self.against {
            Some(Against::Chain(at)) if item == 2 => vec![Need::Chain {
                breaks_at: at.clone(),
            }],
            _ => Vec::new(),
        };
        Line {
            status: row.map_or(judgement::Status::Unjudged, |row| row.status.into()),
            needed: Needed {
                // Without a flow a member needs everything but its own gate.
                join: flow.map_or(item != 5, |f| f.join(item)),
                land: self.needs(item),
            },
            record: self.row(item).record,
            exception: flow.and_then(|f| f.exception(item)),
            needs,
        }
    }

    /// `evt.lander.status.v1`, its body.
    pub fn status(
        &self,
        ask: &LandAsk,
        main: Option<&str>,
        units: &[GateUnit],
        place: (usize, usize),
    ) -> Value {
        self.judgement(&ask.head, main).status(&Told {
            ask,
            word: self.word.as_deref(),
            units,
            place,
        })
    }
}

/// One refusal for each ask, whatever is judged again after a restart.
pub fn refused_id(request: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(request));
    format!("refused-{}", &digest[..24])
}

/// `evt.lander.refused.v1`, its body.
pub fn refused(ask: &LandAsk, end: End, why: &str, main: Option<&str>) -> Value {
    let mut body = json!({
        "failure":end.failure,
        "kind":end.kind,
        "line":format!("{}#{}: {} {}", ask.repo, ask.pr, line(why), end.kind),
        "retry":false,
        "request":ask.request
    });
    if let Some(main) = main {
        body["main"] = json!(main);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_train_waits_for_review_but_can_leave_an_ask_that_needs_a_change() {
        let mut standing = Standing::default();
        for item in [1, 3, 4, 6, 7] {
            standing.take(item, Ok(()));
        }
        standing.take::<()>(5, Err(on(5, "waiting for the train gate")));
        assert!(standing.train_recheck_pending());
        standing.take::<()>(1, Err(fails(1, "required release list is missing")));
        assert!(!standing.train_recheck_pending());
    }

    #[test]
    fn a_minimum_tier_is_told_only_on_the_main_that_it_was_judged_on() -> anyhow::Result<()> {
        let (ask, staged) = crate::plan::tests::staged_ask()?;
        let mut standing = Standing::default();
        let on = |standing: &Standing, main: Option<&str>| {
            let body = standing.status(&ask, main, &[], (1, 1));
            assert!(crate::schema::accepts("evt.lander.status.v1", &body));
            body.get("minimum_tier").cloned()
        };
        assert_eq!(on(&standing, Some(&staged.main)), None);
        standing.minimum = Some(Minimum {
            tier: 3,
            main: staged.main.clone(),
            risk: At::with_closing_issue(),
        });
        assert_eq!(on(&standing, Some(&staged.main)), Some(json!(3)));
        // Of a later train member, or of a `main` that has moved.
        assert_eq!(on(&standing, Some(&staged.merge)), None);
        assert_eq!(on(&standing, None), None);
        Ok(())
    }

    /// Each name of the greatest length.
    #[test]
    fn the_command_that_lands_an_unmet_ask_stays_whole() {
        let ask = LandAsk {
            repo: "r".repeat(100),
            pr: 1_234_567,
            issue: None,
            head: "a".repeat(40),
            asked_at: hgl_ai_kit::Time::UNIX_EPOCH,
            request: "i".repeat(160),
            revision: 1,
            under_way: false,
        };
        let standing = Standing {
            word: Some(format!("operator, thread {}", "t".repeat(128))),
            ..Default::default()
        };
        let body = standing.status(&ask, None, &[], (1, 1));
        let said = body["lines"][7]["record"].as_str().unwrap();
        assert!(said.len() <= LINE, "{said}");
        let by = format!(" by {}, at the owner's word from operator", ask.request);
        assert!(said.contains(&by), "{said}");
        let (repo, head) = (&ask.repo, &ask.head);
        let end = format!("hgl-ai land override merge {repo}#1234567 {head} --reason TEXT");
        assert!(said.ends_with(&end), "{said}");
    }

    #[test]
    fn a_reason_is_masked_before_it_is_cut_and_the_command_shows_it() {
        let command = format!("hgl-ai {}", "c".repeat(400));
        // The secret begins where the reason is cut.
        let lead = "x".repeat(LINE - command.len() - 15);
        let secret = format!("ghp_{}", "S3cret".repeat(6));
        let url = "fatal: \"https://forge.example/a?b='c'\"";
        for why in [format!("{lead} {secret}"), format!("{url} {secret}")] {
            let said = way_past(&why, ": ", &command);
            assert!(said.len() <= LINE && said.ends_with(&command), "{said}");
            assert!(!said.contains("ghp_") && !said.contains("S3c"), "{said}");
            assert_eq!(crate::overrides::refusal_reason(Some(&said)), said);
        }
    }
}
