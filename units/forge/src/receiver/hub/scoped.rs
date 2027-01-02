//! The event decision point is one leader INFO, after checking documents.
//! Read by sequence even for subjects the judgement did not depend on.
use super::{Bound, Passed, Reader, train_bounds};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    Message, Place,
    hub::{EVENTS, is_host, key_token, nats::API_PREFIX, read_key_token},
    testing::player::Contracts,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

mod others;
pub(in crate::receiver) use others::{Related, related};

const TURN: &str = "evt.bridge.turn";
/// The published single-rules example binds the common event set.
/// Use the same contract data in the receiver and the live push script.
pub fn scoped_events() -> &'static [String] {
    static EVENTS_REQUIRED: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
        let mark: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/lander/landing-attempt.v6.examples/ok/rules.json"
        ))
        .expect("published rules mark");
        mark["land"]["evidence"]["hub"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["stream"] == EVENTS)
            .map(|b| b["subject"].as_str().unwrap().to_owned())
            .collect()
    });
    &EVENTS_REQUIRED
}

#[derive(Serialize, Deserialize)]
pub(in crate::receiver) struct Tasks {
    pub history: std::path::PathBuf,
    pub flow: Option<Value>,
    #[serde(default)]
    pub compile: Option<crate::receiver::train::Compile>,
    pub repo: String,
    numbers: BTreeSet<u64>,
    /// The heads and merges of the members and the tree under the gate. The
    /// base is not among them: the gates of other changes name it too.
    commits: BTreeSet<String>,
    pub members: BTreeMap<u64, u64>,
    /// A v9 mark. The rules must still select a train with the full gate.
    pub group_of_one: bool,
    /// What the members rest on beside their own numbers. Each process reads
    /// it from the bound risk records itself. Without it only turns can pass.
    #[serde(skip)]
    pub related: Option<Related>,
    /// Verified event IDs of cited compile publications for the locked scan.
    #[serde(skip)]
    pub compile_events: BTreeSet<String>,
    /// Extra immutable KV bounds (compile receipts and replay records) to
    /// recheck under the landing locks alongside the mark's own bounds.
    #[serde(skip)]
    pub compile_docs: Vec<Bound>,
}

impl Tasks {
    pub fn read(land: &Value, single: bool) -> Result<Self> {
        let repo = land["repo"].as_str().context("missing repository")?;
        let members = if single {
            std::slice::from_ref(land)
        } else {
            land["members"]
                .as_array()
                .context("missing members")?
                .as_slice()
        };
        let mut numbers = BTreeSet::new();
        let mut tasks = BTreeMap::new();
        let mut commits = BTreeSet::new();
        let mut commit = |v: &Value| commits.extend(v.as_str().map(str::to_owned));
        commit(&land["tip"]);
        commit(&land["tree"]);
        for m in members {
            commit(&m["head"]);
            commit(&m["merge"]);
            ensure!(
                m.get("repo")
                    .is_none_or(|r| r.as_str().is_some_and(|s| s.eq_ignore_ascii_case(repo))),
                "conflicting member repository"
            );
            let pr = m["pr"].as_u64().context("missing PR")?;
            let issue = m["issue"].as_u64().context("missing task")?;
            ensure!(
                pr > 0 && issue > 0 && tasks.insert(pr, issue).is_none(),
                "invalid member"
            );
            numbers.extend([issue, pr]);
        }
        ensure!(!tasks.is_empty(), "missing tasks");
        Ok(Self {
            history: Default::default(),
            flow: None,
            compile: None,
            repo: repo.into(),
            numbers,
            commits,
            members: tasks,
            group_of_one: false,
            related: None,
            compile_events: BTreeSet::new(),
            compile_docs: Vec::new(),
        })
    }

    pub(in crate::receiver) fn subjects(bounds: &[Bound], flow: bool) -> Result<BTreeSet<&str>> {
        if flow {
            super::validate_bounds(bounds, false)?
        } else {
            train_bounds(bounds)?
        }
        let mut streams = BTreeMap::new();
        let mut subjects = BTreeSet::new();
        for b in bounds {
            ensure!(
                *streams.entry(&b.stream).or_insert(b.created) == b.created,
                "inconsistent stream creation"
            );
            ensure!(
                subjects.insert(b.subject.as_str()) || !flow,
                "duplicate bound {}",
                b.subject
            );
        }
        Ok(subjects)
    }

    pub fn check(&self, bounds: &[Bound]) -> Result<()> {
        let subjects = Self::subjects(bounds, false)?;
        for subject in scoped_events()
            .iter()
            .map(String::as_str)
            .chain(["$KV.doc_rules.rules", "$KV.doc_owner.thread.>"])
        {
            ensure!(subjects.contains(subject), "missing bound on {subject}");
        }
        if subjects.contains("evt.roles.done") || subjects.contains("evt.coordinator.decision") {
            for subject in [
                "evt.roles.done",
                "evt.roles.blocked",
                "evt.coordinator.decision",
            ] {
                ensure!(subjects.contains(subject), "incomplete designer evidence");
            }
        }
        for pr in self.members.keys() {
            if self.compile.is_some() {
                self.compile_risk(bounds, *pr)?;
            } else {
                self.risk_for(bounds, &self.repo, *pr)?;
            }
        }
        if let Some(proof) = &self.compile {
            return proof.check(bounds);
        }
        for prefix in ["$KV.doc_builder.build.", "$KV.doc_tester.run."] {
            ensure!(
                subjects
                    .iter()
                    .any(|s| s.starts_with(prefix) && !s.contains(['*', '>'])),
                "missing work revision"
            );
        }
        Ok(())
    }

    /// Exact bound risk record for `repo` (case-sensitive KV subject).
    pub(in crate::receiver) fn risk_for<'a>(
        &self,
        bounds: &'a [Bound],
        repo: &str,
        pr: u64,
    ) -> Result<&'a Bound> {
        let token = key_token(repo).map_err(anyhow::Error::msg)?;
        let subject = format!("$KV.doc_forge.risk.{token}.{pr}");
        let mut matches = bounds.iter().filter(|b| b.subject == subject);
        let bound = matches.next().context("missing member risk")?;
        ensure!(
            bound.after > 0 && matches.all(|b| b == bound),
            "ambiguous risk revision"
        );
        Ok(bound)
    }

    /// Pre-settings check for v8 marks whose `land.repo` may differ in ASCII
    /// case from the canonical repository key. Requires the exact prefix, a
    /// canonical key token matching `self.repo` case-insensitively, and no
    /// ambiguity. Evidence resolution still requires the exact canonical key.
    fn compile_risk<'a>(&self, bounds: &'a [Bound], pr: u64) -> Result<&'a Bound> {
        let suffix = format!(".{pr}");
        let mut matches = bounds.iter().filter(|b| {
            let Some(token) = b
                .subject
                .strip_prefix("$KV.doc_forge.risk.")
                .and_then(|s| s.strip_suffix(&suffix))
            else {
                return false;
            };
            read_key_token(token).is_ok_and(|repo| {
                repo.eq_ignore_ascii_case(&self.repo)
                    && key_token(&repo).is_ok_and(|canonical| canonical == token)
            })
        });
        let bound = matches.next().context("missing member risk")?;
        ensure!(
            bound.after > 0 && matches.all(|b| b == bound),
            "ambiguous risk revision"
        );
        Ok(bound)
    }

    fn unrelated(&self, wire: &Value) -> bool {
        let env = &wire["env"];
        let body = &wire["body"];
        let schema = match env["v"].as_u64() {
            Some(2) => "evt.bridge.turn.v2",
            Some(3) => "evt.bridge.turn.v3",
            _ => return false,
        };
        let sender = env["sender"].as_str().unwrap_or_default();
        if !sender.strip_prefix("bridge.").is_some_and(is_host)
            || env.get("seat").is_some()
            || !crate::schema::accepts(schema, body)
        {
            return false;
        }
        let seat = &body["seat"];
        let (Some(repo), Some(issue)) = (seat["repo"].as_str(), seat["issue"].as_u64()) else {
            return false;
        };
        if !matches!(seat["kind"].as_str(), Some("worker" | "topic")) {
            return false;
        }
        if let Some(stamp) = env.get("seat_parts")
            && ["kind", "role", "name"]
                .iter()
                .any(|k| stamp[*k] != seat[*k])
        {
            return false;
        }
        if body.get("idle").is_some()
            && (body["phase"] != "ended"
                || body["outcome"] != "clean"
                || seat["kind"] != "worker"
                || body["notes"].as_array().is_none_or(Vec::is_empty))
        {
            return false;
        }
        if let Some(refused) = body.get("ready_refused") {
            let head = body
                .get("end_head")
                .or_else(|| (body["can_write"] == false).then_some(&body["start_head"]));
            if env["v"] != 3
                || body["phase"] != "failed"
                || body["outcome"] != "failed"
                || body["role"] != "implementor"
                || head != Some(&refused["head"])
            {
                return false;
            }
        }
        let home = env["about"].get("repo").or_else(|| body.get("repo"));
        self.consistent(wire, repo, issue, home.is_some())
    }

    // Walk the original names, including nested seats and explicit PRs
    // that a typed reader of an earlier contract might have discarded.
    fn consistent(&self, value: &Value, repo: &str, issue: u64, home: bool) -> bool {
        let check = |child| self.consistent(child, repo, issue, home);
        let resolved = home || value.get("repo").is_some();
        match value {
            Value::Object(fields) => fields.iter().all(|(key, child)| match key.as_str() {
                "repo" => child.as_str().is_some_and(|s| s.eq_ignore_ascii_case(repo)),
                "issue" => resolved && child.as_u64() == Some(issue) && self.disjoint(repo, issue),
                "number" | "pr" => {
                    resolved && child.as_u64().is_some_and(|n| self.disjoint(repo, n))
                }
                _ => check(child),
            }),
            Value::Array(items) => items.iter().all(check),
            _ => true,
        }
    }

    fn disjoint(&self, repo: &str, n: u64) -> bool {
        n > 0 && (!self.repo.eq_ignore_ascii_case(repo) || !self.numbers.contains(&n))
    }
}

fn tail(info: &Value, bounds: &[Bound], previous: u64, min_retained: Option<u64>) -> Result<u64> {
    let state = &info["state"];
    let last = state["last_seq"].as_u64().context("missing EVT tail")?;
    let first = state["first_seq"].as_u64().context("missing EVT start")?;
    let created = info["created"]
        .as_str()
        .and_then(|t| t.parse::<chrono::DateTime<chrono::Utc>>().ok());
    ensure!(
        info.get("error").is_none()
            && info["config"]["name"] == EVENTS
            && last >= previous
            && min_retained.is_none_or(|c| first > 0 && first <= c)
            && bounds
                .iter()
                .filter(|b| b.stream == EVENTS)
                .all(|b| created == Some(b.created)
                    && last >= b.after
                    && first <= b.after.saturating_add(1)),
        "EVT changed or lost coverage"
    );
    Ok(last)
}

fn event(
    tasks: &Tasks,
    bounds: &[Bound],
    seq: u64,
    (subject, data): (&str, &[u8]),
    contracts: &mut Option<Contracts>,
) -> Result<()> {
    crate::receiver::unique::check(data)?;
    let message = Message::decode(data, Place::new(EVENTS, seq))
        .ok()
        .context("invalid event envelope")?;
    ensure!(
        subject.starts_with("evt.") && message.env.kind == subject,
        "wrong EVT subject"
    );
    let Some(bound) = bounds
        .iter()
        .filter(|b| b.stream == EVENTS && b.subject == subject && seq > b.after)
        .min_by_key(|b| b.after)
    else {
        return Ok(());
    };
    let wire = serde_json::from_slice(data)?;
    let passes = if subject == TURN {
        tasks.unrelated(&wire)
    } else {
        tasks.others(&message, &wire, bounds, contracts)
    };
    if passes {
        return Ok(());
    }
    Err(Passed {
        stream: EVENTS.into(),
        subject: subject.into(),
        after: bound.after,
        found: seq,
    }
    .into())
}

/// What the last check reads of the hub.
trait Events {
    /// Refuse if the document, or any of the set, was written after its bound.
    async fn document(&self, bound: &Bound) -> Result<()>;
    async fn info(&self) -> Result<Value>;
    async fn read(&self, seq: u64) -> Result<(String, Vec<u8>)>;
}

impl Events for Reader {
    async fn document(&self, bound: &Bound) -> Result<()> {
        self.unchanged(std::slice::from_ref(bound)).await
    }

    async fn info(&self) -> Result<Value> {
        self.ask(format!("{API_PREFIX}.STREAM.INFO.{EVENTS}"), json!({}))
            .await
    }

    async fn read(&self, seq: u64) -> Result<(String, Vec<u8>)> {
        self.event_at(seq).await
    }
}

/// No later write of a bound document passes. Then read every place up to one
/// fixed tail. Events that arrive meanwhile do not move it, so steady traffic
/// cannot keep an attempt here.
async fn scan(source: &impl Events, bounds: &[Bound], tasks: &Tasks) -> Result<()> {
    for b in bounds
        .iter()
        .chain(&tasks.compile_docs)
        .filter(|b| b.stream != EVENTS)
    {
        source.document(b).await?;
    }
    let after = bounds
        .iter()
        .filter(|b| b.stream == EVENTS)
        .map(|b| b.after)
        .min()
        .context("missing EVT bounds")?;
    let min_retained = tasks.compile.as_ref().and_then(|c| c.min_compiled());
    let end = tail(&source.info().await?, bounds, after, min_retained)?;
    let mut contracts = None;
    let mut seq = after;
    while seq < end {
        seq += 1;
        let read = source.read(seq).await.and_then(|(subject, data)| {
            let found = (subject.as_str(), data.as_slice());
            event(tasks, bounds, seq, found, &mut contracts)
        });
        if let Err(error) = read {
            if error.is::<Passed>() {
                // Do not attribute a blocking place to a replacement stream.
                tail(&source.info().await?, bounds, end, min_retained)?;
                return Err(error);
            }
            return Err(error.context(format!("unreadable EVT place {seq}")));
        }
    }
    tail(&source.info().await?, bounds, end, min_retained)?;
    Ok(())
}

/// Retained EVT bounds and whether `[first_seq, last_seq]` has zero interior deletions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::receiver) struct EvtCoverage {
    pub first_seq: u64,
    pub last_seq: u64,
    pub intact: bool,
}

fn evt_coverage(info: &Value, b: &Bound, min_retained: u64) -> Result<EvtCoverage> {
    let last_seq = tail(info, std::slice::from_ref(b), b.after, Some(min_retained))?;
    let state = &info["state"];
    let first_seq = state["first_seq"].as_u64().context("missing EVT start")?;
    let messages = state["messages"]
        .as_u64()
        .context("missing EVT message count")?;
    let deleted = state
        .get("num_deleted")
        .map(|v| v.as_u64().context("invalid EVT deleted count"))
        .transpose()?
        .unwrap_or(0);
    let expected = if first_seq > 0 && last_seq >= first_seq {
        last_seq - first_seq + 1
    } else {
        0
    };
    Ok(EvtCoverage {
        first_seq,
        last_seq,
        intact: deleted == 0 && messages == expected,
    })
}

/// Check stream identity, bound coverage, and absence of interior deletions,
/// returning the retained floor (`first_seq.max(1)`).
fn intact_floor(info: &Value, b: &Bound, previous: u64) -> Result<u64> {
    let last = tail(info, std::slice::from_ref(b), previous, None)?;
    let state = &info["state"];
    let first = state["first_seq"].as_u64().context("missing EVT start")?;
    let messages = state["messages"]
        .as_u64()
        .context("missing EVT message count")?;
    let deleted = state
        .get("num_deleted")
        .map(|v| v.as_u64().context("invalid EVT deleted count"))
        .transpose()?
        .unwrap_or(0);
    let expected = if first > 0 && last >= first {
        last - first + 1
    } else {
        0
    };
    ensure!(
        deleted == 0 && messages == expected,
        "EVT has deleted sequences"
    );
    Ok(first.max(1))
}

impl Reader {
    /// Check EVT stream identity and coverage through `min_retained` and `b.after`,
    /// reporting whether the retained interval has zero interior deletions.
    pub(in crate::receiver) async fn evt_info(
        &self,
        b: &Bound,
        min_retained: u64,
    ) -> Result<EvtCoverage> {
        let info = self.info().await?;
        evt_coverage(&info, b, min_retained)
    }

    /// Check the bound, stream identity, and absence of interior deletions,
    /// returning the retained floor. The floor can advance during a scan as
    /// old events expire.
    pub(in crate::receiver) async fn coverage(&self, b: &Bound, previous: u64) -> Result<u64> {
        let info = self.info().await?;
        intact_floor(&info, b, previous)
    }

    pub(in crate::receiver) async fn check(
        &self,
        bounds: &[Bound],
        tasks: Option<&Tasks>,
    ) -> Result<()> {
        let Some(tasks) = tasks else {
            return self.unchanged(bounds).await;
        };
        scan(self, bounds, tasks).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evidence() -> (Tasks, Vec<Bound>) {
        let mark: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/lander/landing-attempt.v7.examples/ok/units.json"
        ))
        .unwrap();
        let land = &mark["land"];
        (
            Tasks::read(land, false).unwrap(),
            serde_json::from_value(land["evidence"]["hub"].clone()).unwrap(),
        )
    }

    fn turn() -> Value {
        serde_json::from_str(include_str!(
            "../../../../../contracts/bridge/evt.bridge.turn.v3.examples/ok/displaced.json"
        ))
        .unwrap()
    }

    #[test]
    fn every_name_must_agree_and_avoid_both_numbers_of_each_member() {
        let (tasks, bounds) = evidence();
        let read = |wire: &Value| {
            let data = serde_json::to_vec(wire).unwrap();
            event(&tasks, &bounds, 4200, (TURN, data.as_slice()), &mut None)
        };
        let mut wire = turn();
        wire["body"]["seat"]["repo"] = json!("Demo");
        read(&wire).unwrap();
        wire["env"]["v"] = json!(2);
        read(&wire).unwrap();
        for number in [7, 12, 13, 14] {
            let mut named = wire.clone();
            named["env"]["about"]["pr"] = json!(number);
            let err = read(&named).unwrap_err();
            let passed = err.downcast_ref::<Passed>().unwrap();
            assert_eq!((passed.after, passed.found), (4110, 4200));
            for key in ["seat", "task", "target"] {
                named["body"][key]["repo"] = json!("other");
            }
            named["env"]["about"]["repo"] = json!("Other");
            read(&named).unwrap();
            named["env"]["about"] = json!({"pr":number});
            assert!(read(&named).is_err());
            named["body"]["repo"] = json!("Other");
            read(&named).unwrap();
        }
        for (pointer, bad) in [
            ("/body/task/issue", json!(99)),
            ("/body/target/repo", json!("other")),
            ("/env/about/issue", json!(13)),
            ("/body/seat/issue", json!(0)),
            ("/env/sender", json!("forge")),
            ("/env/sender", json!("bridge")),
            ("/env/v", json!(4)),
            ("/body/phase", json!("unknown")),
        ] {
            let mut changed = wire.clone();
            *changed.pointer_mut(pointer).unwrap() = bad;
            assert!(read(&changed).is_err(), "{pointer}");
        }
        wire["env"]["role"] = json!("implementor");
        wire["env"]["seat_parts"] = wire["body"]["seat"].clone();
        wire["env"]["seat_parts"]["issue"] = json!(13);
        assert!(read(&wire).is_err());
    }

    #[test]
    fn a_later_turn_read_never_moves_the_receipt_bound() {
        let (tasks, bounds) = evidence();
        let event = |seq, subject: &str, data: &[u8]| {
            event(&tasks, &bounds, seq, (subject, data), &mut None)
        };
        let mut wire = turn();
        wire["env"]["about"]["pr"] = json!(12);
        let data = serde_json::to_vec(&wire).unwrap();
        event(4110, TURN, &data).unwrap();
        assert!(event(4111, TURN, &data).is_err());
        let subject = "evt.roles.receipt";
        assert!(
            event(4105, subject, &data)
                .unwrap_err()
                .downcast_ref::<Passed>()
                .is_none()
        );
        wire["env"]["kind"] = json!(subject);
        let data = serde_json::to_vec(&wire).unwrap();
        let err = event(4105, subject, &data).unwrap_err();
        assert_eq!(err.downcast_ref::<Passed>().unwrap().after, 4100);
        assert!(event(4101, "evt.other.event", b"bad").is_err());
    }

    #[test]
    fn even_an_empty_interval_requires_the_same_whole_stream() {
        let (_, mut bounds) = evidence();
        bounds.retain(|b| b.subject == TURN);
        let info = json!({"config":{"name":"EVT"},"created":bounds[0].created,"state":{"first_seq":4111,"last_seq":4110}});
        assert_eq!(tail(&info, &bounds, 4110, None).unwrap(), 4110);
        assert!(tail(&info, &bounds, 4111, None).is_err());
        for (path, bad) in [
            ("/created", json!("2026-12-21T00:00:00Z")),
            ("/config/name", json!("OTHER")),
            ("/state/first_seq", json!(4112)),
            ("/state/last_seq", json!(4109)),
        ] {
            let mut changed = info.clone();
            *changed.pointer_mut(path).unwrap() = bad;
            assert!(tail(&changed, &bounds, 4110, None).is_err(), "{path}");
        }
    }

    #[test]
    fn interior_deletions_refuse_coverage_separately_from_prefix_expiry() {
        let (_, mut bounds) = evidence();
        bounds.retain(|b| b.subject == TURN);
        let mut b = bounds[0].clone();
        b.after = 9;
        let info = |first: u64, last: u64, messages: u64, num_deleted: Option<u64>| {
            let mut state = json!({"first_seq": first, "last_seq": last, "messages": messages});
            if let Some(n) = num_deleted {
                state["num_deleted"] = json!(n);
            }
            json!({"config":{"name":"EVT"},"created":b.created,"state":state})
        };
        // Intact from sequence 1 and intact after prefix expiry both pass.
        assert_eq!(intact_floor(&info(1, 9, 9, None), &b, 0).unwrap(), 1);
        assert_eq!(intact_floor(&info(1, 9, 9, Some(0)), &b, 0).unwrap(), 1);
        assert_eq!(intact_floor(&info(7, 9, 3, Some(0)), &b, 0).unwrap(), 7);
        assert_eq!(intact_floor(&info(10, 9, 0, None), &b, 9).unwrap(), 10);
        // Interior hole at seq 5 (with seq 1 retained) refuses whether or not
        // `num_deleted` is reported.
        for bad in [
            info(1, 9, 8, Some(1)),
            info(1, 9, 8, None),
            info(1, 9, 9, Some(1)),
            json!({"config":{"name":"EVT"},"created":b.created,"state":{"first_seq":1,"last_seq":9}}),
        ] {
            assert!(intact_floor(&bad, &b, 0).is_err(), "{bad}");
        }
    }
}
