//! Where an ask stands: v2's nine prerequisites (`crates/gh/src/land/check.rs`
//! `NAMES`, `Line`, `Report`), filled by the same judge that dispatches.
use crate::{
    evidence::WriterConflict, git::full_head, journal::GateUnit, queue::LandAsk, redact::redact,
};
use hgl_ai_kit::clock::utc_stamp;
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
}

impl Unmet {
    /// Name the work of the gate that was not run.
    pub(crate) fn lacking(self, id: &str) -> Self {
        Self {
            lacked: Some(id.into()),
            ..self
        }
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
    }
    .into()
}

pub(crate) fn blocked(why: impl Into<String>) -> anyhow::Error {
    ends(Status::Fails, "blocked", "BLOCKED", why)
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

/// v2's status_line: printable ASCII, at most 512.
fn line(text: &str) -> String {
    redact(text)
        .chars()
        .map(|c| if c.is_ascii_graphic() { c } else { ' ' })
        .take(512)
        .collect()
}

#[derive(Debug, Clone)]
struct Row {
    status: Status,
    record: String,
    end: Option<End>,
    lacked: Option<String>,
}

#[derive(Default)]
pub struct Standing {
    rows: BTreeMap<usize, Row>,
    /// In the order judged, for a caller that needs every item to hold.
    pub(crate) first: Option<anyhow::Error>,
    review: Option<Value>,
    /// Who brought the owner's word for the ask, and its thread.
    pub(crate) word: Option<String>,
    /// The override that sets aside what does not hold, and who sent it.
    pub(crate) aside: Option<String>,
}

impl Standing {
    /// Record one check of an item. The first unmet one explains the item.
    /// Where the judge stops before an item, item 1 is unmet too: a reader then
    /// takes the item for not judged, and not for missing evidence.
    pub(crate) fn take<T>(&mut self, item: usize, checked: anyhow::Result<T>) -> Option<T> {
        let e = match checked {
            Ok(v) => {
                self.rows.entry(item).or_insert(Row {
                    status: Status::Holds,
                    record: "ok".into(),
                    end: None,
                    lacked: None,
                });
                return Some(v);
            }
            Err(e) => e,
        };
        let unmet = e.downcast_ref::<Unmet>();
        let row = Row {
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
            self.review = Some(json!({"breaks_at":at}));
        } else if let Some(conflict) = e.downcast_ref::<WriterConflict>() {
            self.review = Some(json!(conflict));
        }
        let item = unmet.and_then(|u| u.item).unwrap_or(item);
        let old = self.rows.get(&item);
        if old.is_none_or(|old| old.status < row.status) {
            self.rows.insert(item, row);
        }
        self.first.get_or_insert(e);
        None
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

    fn row(&self, item: usize) -> Row {
        self.rows.get(&item).cloned().unwrap_or(Row {
            status: Status::Missing,
            record: "not judged: an earlier prerequisite is unmet".into(),
            end: None,
            lacked: None,
        })
    }

    pub fn holds(&self) -> bool {
        (1..=7).all(|n| self.row(n).status == Status::Holds)
    }

    /// Everything but the gate, so its build is worth asking for.
    pub fn only_gate_open(&self) -> bool {
        (1..=7).all(|n| (n == 5) != (self.row(n).status == Status::Holds))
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

    /// Each prerequisite that does not hold, as `evt.lander.landed.v1` has it.
    pub(crate) fn unmet(&self) -> Vec<Value> {
        let rows = (1..=7).map(|n| (n, self.row(n)));
        rows.filter(|(_, r)| r.status != Status::Holds)
            .map(|(n, r)| json!({"item":n,"name":NAMES[n - 1],"status":r.status,"record":r.record}))
            .collect()
    }

    /// `evt.lander.status.v1`, its body.
    pub fn status(
        &self,
        ask: &LandAsk,
        main: Option<&str>,
        units: &[GateUnit],
        place: (usize, usize),
    ) -> Value {
        let mut asked = format!("asked {} by {}", utc_stamp(ask.asked_at), ask.request);
        if let Some(word) = &self.word {
            asked += &line(&format!(", at the owner's word from {word}"));
        }
        if let Some(aside) = &self.aside {
            asked += &line(&format!(", {aside}"));
        }
        let rows: Vec<_> = (1..=9)
            .map(|n| match n {
                8 => Row {
                    status: Status::Holds,
                    record: asked.clone(),
                    end: None,
                    lacked: None,
                },
                9 => Row {
                    status: Status::Holds,
                    record: "land singly".into(),
                    end: None,
                    lacked: None,
                },
                n => self.row(n),
            })
            .collect();
        let named = |status| {
            rows.iter()
                .zip(NAMES)
                .filter(|(r, _)| r.status == status)
                .map(|(_, name)| name)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let (fails, missing) = (named(Status::Fails), named(Status::Missing));
        let (outcome, said) = match (fails.is_empty(), missing.is_empty()) {
            (false, _) => ("fails", format!("fails: {fails}")),
            (true, false) => ("not_ready", format!("missing: {missing}")),
            (true, true) => ("ready", "all hold; land singly".into()),
        };
        let said = match &self.aside {
            Some(aside) if outcome == "ready" => format!("{aside}; {said}"),
            Some(aside) => format!("{aside} sets it aside: {said}"),
            None => said,
        };
        // Its name alone hides why the ask waits.
        let said = match &rows[0] {
            first if first.status == Status::Holds => said,
            first => format!("{said} ({})", first.record),
        };
        let lines: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| json!({"item":i + 1,"name":NAMES[i],"status":r.status,"record":r.record}))
            .collect();
        let mut body = json!({
            "repo":ask.repo,
            "pr":ask.pr,
            "head":ask.head,
            "main":main,
            "outcome":outcome,
            "summary":line(&format!("{}#{} at {}: {said}", ask.repo, ask.pr, &ask.head[..12])),
            "ready_too":[],
            "lines":lines,
            "request":ask.request,
            "queue":{"place":place.0,"of":place.1}
        });
        if !units.is_empty() {
            body["units"] = json!(units);
        }
        if let Some(review) = &self.review {
            body["review"] = review.clone();
        }
        body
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
