//! Per-original bridge evidence and the round stamp from routing/stamp.rs.
//! Keep receipt history across heads, but only judge the current visit.
use crate::{
    Binding, Candidate, LandingSettings, Task, Worker,
    events::commit,
    redact::single_line,
    review_facts::{Carry, Change, Fact, MainFact, Proof, ProofFact, Receipt},
    worker::valid_family as family,
};
use hgl_ai_kit::{Message, Seat, hub};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Proofs {
    seen: BTreeMap<String, Seen>,
    requests: BTreeMap<u64, Request>,
    #[serde(default)]
    observed: BTreeMap<String, EffortHistory>,
    conflict: bool,
}

#[derive(Default, Debug, Serialize, Deserialize)]
struct EffortHistory {
    at: u64,
    available: bool,
    evidence: Option<SeatEffort>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SeatEffort {
    binding: Binding,
    family: String,
    effort: String,
    conflict: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Request {
    head: String,
    visit: u64,
    worker: Worker,
    binding: Binding,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct Seen {
    seq: u64,
    sender: String,
    pr: u64,
    head: String,
    main: String,
    reviewer: Seat,
    model: String,
    family: String,
    effort: Option<String>,
    account: Option<String>,
    request: Option<u64>,
    verdict: String,
    evidence: String,
    base: Option<String>,
}
fn identity(m: &Message, t: &Task, signoff: bool) -> Result<Seat, &'static str> {
    let b = &m.body;
    let s = m.env.from_seat().ok_or("no stamped seat")?;
    let matches = match &s {
        Seat::Worker { role, repo, issue } => {
            !signoff
                && m.env.account.is_some()
                && m.env.model.is_some()
                && b.get("receipt_checkout").is_some()
                && repo == &t.repo
                && *issue == t.issue
                && (role == "review" || role.starts_with("review-"))
        }
        Seat::Control { .. } => signoff,
        Seat::Topic { repo, issue, .. } => signoff && repo == &t.repo && *issue == t.issue,
    };
    let role = if signoff { "architect" } else { "reviewer" };
    if !matches
        || m.env.role.as_deref() != Some(role)
        || serde_json::from_value::<Seat>(b["reviewer"].clone())
            .ok()
            .as_ref()
            != Some(&s)
    {
        return Err("reviewer disagrees with bridge");
    }
    if !b["family"].as_str().is_some_and(family)
        || !b["model"].as_str().is_some_and(|s| !s.trim().is_empty())
        || m.env
            .model
            .as_ref()
            .is_some_and(|model| b["model"] != *model)
        || b.get("receipt_identity")
            .is_some_and(|i| *i != json!([role, b["family"], b["model"]]))
        || !b["main"].as_str().is_some_and(hub::is_head)
        || !b["evidence"].as_str().is_some_and(|s| !s.trim().is_empty())
        || !matches!(b["verdict"].as_str(), Some("clean" | "findings"))
        || (signoff && (b["kind"] != "signoff" || b["verdict"] != "clean"))
        || (!signoff && b.get("kind").is_some_and(|k| k != "review"))
    {
        return Err("invalid bridge receipt");
    }
    if let Some(c) = b.get("receipt_checkout")
        && (c["main"] != b["main"]
            || !c["request"].as_u64().is_some_and(|n| n > 0)
            || !c["base"]
                .as_str()
                .is_some_and(|base| !base.is_empty() && (!hub::is_head(base) || base == b["main"])))
    {
        return Err("checkout disagrees with receipt");
    }
    Ok(match s {
        Seat::Topic { name, .. } => Seat::Control { name },
        _ => s,
    })
}

impl Seen {
    pub fn read(m: &Message, task: &Task) -> anyhow::Result<Self> {
        use anyhow::{Context, ensure};
        let b = &m.body;
        let a = m.env.about.as_ref().context("missing about")?;
        let pr = a.pr.filter(|&n| n > 0).context("missing PR")?;
        let head = a
            .head
            .as_deref()
            .filter(|h| commit(h))
            .context("bad head")?;
        let signoff = m.env.kind == "evt.roles.signoff";
        ensure!(
            m.place.stream == hub::EVENTS
                && m.place.seq > 0
                && m.env.check().is_ok()
                && m.env
                    .sender
                    .strip_prefix("bridge.")
                    .is_some_and(hub::is_host)
                && b["repo"] == task.repo
                && b["pr"] == pr
                && b["head"] == head
                && b["main"].as_str().is_some_and(commit),
            "invalid review target"
        );
        let reviewer = identity(m, task, signoff).map_err(anyhow::Error::msg)?;
        let text = |k: &str| b[k].as_str().unwrap_or_default().to_owned();
        Ok(Self {
            seq: m.place.seq,
            sender: m.env.sender.clone(),
            pr,
            head: head.into(),
            main: text("main"),
            reviewer,
            model: text("model"),
            family: text("family"),
            effort: b["receipt_effort"].as_str().map(str::to_owned),
            account: m.env.account.clone(),
            request: b["receipt_checkout"]["request"].as_u64(),
            verdict: text("verdict"),
            evidence: single_line(&text("evidence"), 1200),
            base: b["review_base"].as_str().map(str::to_owned),
        })
    }
}

pub(crate) struct Checked<'a> {
    pub change: Change,
    pub receipts: Vec<Receipt>,
    pub signed: bool,
    pub findings: bool,
    pub conflict: bool,
    past: Vec<&'a Seen>,
    requests: &'a BTreeMap<u64, Request>,
}

impl Proofs {
    pub fn record(&mut self, id: &str, seen: Seen) {
        if let Some(old) = self.seen.get(id) {
            let mut copy = seen;
            copy.seq = old.seq;
            self.conflict |= old != &copy;
        } else {
            self.conflict |= self.seen.values().any(|s| s.seq == seen.seq);
            self.seen.insert(id.into(), seen);
        }
    }

    pub fn sent(&mut self, seq: u64, head: &str, visit: u64, worker: &Worker, binding: &Binding) {
        let r = Request {
            visit,
            head: head.into(),
            worker: worker.clone(),
            binding: binding.clone(),
        };
        self.conflict |= self
            .requests
            .insert(seq, r.clone())
            .is_some_and(|old| old != r);
    }

    // The decision proved this reservation was accepted. Keep treating it
    // as a binding while the bridge document catches up, even if the
    // current stage has already been replaced by a wait or another stage.
    pub fn restore(&self, snapshot: &mut crate::Snapshot) {
        for r in self.requests.values() {
            if snapshot.pending.get(&r.worker) == Some(&r.binding) {
                snapshot.pending.remove(&r.worker);
                let history = snapshot.workers.entry(r.worker.clone()).or_default();
                history.written.insert(r.binding.number, r.binding.clone());
                history.current = Some(r.binding.clone());
                history.last_number = r.binding.number;
                history.hosts.insert(r.binding.host.clone());
            }
        }
    }

    pub fn seat(&mut self, m: &Message, worker: &Worker, history: Option<&crate::History>) {
        // A proposed number cannot become evidence later when a bind writes.
        let v = &m.body;
        let observation = history.and_then(|history| {
            let b = history.current.as_ref()?;
            if history.cleared
                || history.observed != Some(b.number)
                || v["state"] != "bound"
                || v["role"] != "reviewer"
                || v["seat"] != worker.parts()
                || m.env.sender.strip_prefix("bridge.") != Some(&b.host)
                || v["host"] != b.host
                || v["account"] != json!(b.account)
                || v["model"] != json!(b.model)
                || serde_json::from_value::<Binding>(v["binding"].clone())
                    .ok()
                    .as_ref()
                    != Some(b)
            {
                return None;
            }
            let family = v["family"].as_str()?;
            let effort = v["effort"].as_str()?;
            Some(SeatEffort {
                binding: b.clone(),
                family: family.into(),
                effort: effort.into(),
                conflict: false,
            })
        });
        let record = self.observed.entry(worker.role.clone()).or_default();
        // The last event controls availability, but an older contradictory
        // observation still disqualifies this binding on delayed delivery.
        if let Some(old) = &mut record.evidence
            && let Some(new) = &observation
            && old.binding == new.binding
        {
            old.conflict |= old.effort != new.effort || old.family != new.family;
        }
        if record.at < m.place.seq {
            record.at = m.place.seq;
            record.available = observation.is_some();
            if let Some(new) = observation
                && record
                    .evidence
                    .as_ref()
                    .is_none_or(|old| old.binding != new.binding)
            {
                record.evidence = Some(new);
            }
        }
    }

    pub fn effort(
        &self,
        w: &Worker,
        b: &Binding,
        family: &str,
        snapshot: &crate::Snapshot,
    ) -> Fact<String> {
        if let Some(record) = self.observed.get(&w.role)
            && record.available
            && let Some(e) = &record.evidence
            && !e.conflict
            && &e.binding == b
            && e.family == family
            && snapshot.workers.get(w).is_some_and(|h| {
                !h.cleared && h.observed == Some(b.number) && h.current.as_ref() == Some(b)
            })
        {
            Fact::Known(e.effort.clone())
        } else {
            Fact::Unknown("no matching current bridge seat effort".into())
        }
    }

    pub fn check<'a>(
        &'a self,
        task: &Task,
        c: &Candidate,
        history: &crate::review::History,
        pool: &crate::Pool<'_>,
        settings: &LandingSettings,
        main: Option<&str>,
    ) -> Result<Checked<'a>, String> {
        if self.conflict {
            return Err("conflicting review evidence".into());
        }
        let rules = pool.rules;
        let contributors = history.writers.contributors()?;
        let after = history.ready_after();
        let mut past = Vec::new();
        let mut receipts = Vec::new();
        let mut signers = BTreeSet::new();
        let mut answered = BTreeMap::new();
        let mut conflict = false;
        let mut proofs: Vec<_> = self.seen.values().collect();
        proofs.sort_by_key(|s| s.seq);
        for s in proofs {
            if s.pr != c.pr
                || settings.revoked(&s.sender, s.seq)
                || rules.family(&s.model).ok() != Some(s.family.as_str())
            {
                continue;
            }
            let here = s.head == c.head && s.seq > after;
            let key = s.reviewer.key()?;
            if contributors.contains(&key) {
                continue;
            }
            if let Seat::Control { name } = &s.reviewer {
                if here
                    && s.base.is_none()
                    && rules.seat.iter().any(|a| {
                        &a.name == name
                            && a.role.as_deref() == Some("architect")
                            && a.model.as_ref() == Some(&s.model)
                            && a.account
                                .as_ref()
                                .and_then(|login| rules.accounts.get(login))
                                .is_some_and(|account| {
                                    s.sender.strip_prefix("bridge.") == Some(&account.host)
                                })
                            && s.account
                                .as_ref()
                                .is_none_or(|login| a.account.as_ref() == Some(login))
                    })
                {
                    signers.insert(s.family.clone());
                }
                continue;
            }
            let Some(request) = s.request.and_then(|q| self.requests.get(&q)) else {
                continue;
            };
            let b = &request.binding;
            if pool
                .snapshot
                .workers
                .get(&request.worker)
                .is_none_or(|h| h.cleared || h.written.get(&b.number) != Some(b))
                || request.worker.seat() != s.reviewer
                || request.head != s.head
                || b.account != s.account
                || b.model.as_ref() != Some(&s.model)
                || s.sender.strip_prefix("bridge.") != Some(&b.host)
                || c.writers.contains(&s.family)
                || s.base.is_some()
            {
                continue;
            }
            if let Some(previous) = answered.insert(s.request, s) {
                let mut copy = s.clone();
                copy.seq = previous.seq;
                if &copy != previous {
                    conflict |= here && request.visit >= after;
                }
                continue;
            }
            past.push(s);
            if !here || request.visit < after {
                continue;
            }
            receipts.push(Receipt {
                seq: s.seq,
                seat: key,
                family: s.family.clone(),
                model: s.model.clone(),
                effort: s
                    .effort
                    .clone()
                    .map_or_else(|| Fact::Unknown("not recorded".into()), Fact::Known),
                runtime: Fact::Unknown("not recorded by receipt".into()),
                verdict: s.verdict.clone(),
                proof: ProofFact::Proven {
                    kind: Proof::Bridge,
                    note: None,
                },
                main: if Some(s.main.as_str()) == main {
                    MainFact::Current
                } else {
                    MainFact::NotCarried("requires current main".into())
                },
                carry: Carry::Exact,
            });
        }
        let findings = receipts.last().is_some_and(|r| r.verdict == "findings");
        let signed = !signers.is_empty();
        let change = Change {
            repo: Fact::Known(task.repo.clone()),
            authors: Fact::Known(c.writers.iter().cloned().collect()),
            contributors: Fact::Known(contributors.into_iter().collect()),
            signers: Fact::Known(signers.into_iter().collect()),
            class: Fact::Known(format!("{:?}", c.class.complexity).to_ascii_lowercase()),
            risk: Fact::Known(format!("{:?}", c.class.risk).to_ascii_lowercase()),
            last_finding: Fact::Known(
                receipts
                    .iter()
                    .filter(|r| r.verdict == "findings")
                    .map(|r| r.seq)
                    .max(),
            ),
        };
        Ok(Checked {
            change,
            receipts,
            signed,
            findings,
            conflict,
            past,
            requests: &self.requests,
        })
    }
}

impl Checked<'_> {
    pub fn latest(&self, seat: &Seat, head: &str, binding: &Binding) -> Option<u64> {
        self.past
            .iter()
            .filter(|s| s.head == head && &s.reviewer == seat)
            .filter_map(|s| s.request)
            .filter(|q| self.requests.get(q).is_some_and(|r| &r.binding == binding))
            .max()
    }

    pub fn stamp(&self, reviewer: &Seat, c: &Candidate, task: &Task) -> Value {
        let mine = self
            .past
            .iter()
            .filter(|s| &s.reviewer == reviewer && s.head != c.head);
        let heads: BTreeSet<_> = mine.clone().map(|s| &s.head).collect();
        let Some(latest) = mine.max_by_key(|s| s.seq) else {
            return json!({"round":1});
        };
        let mut findings: Vec<_> = self
            .past
            .iter()
            .filter(|s| s.head == latest.head && s.verdict == "findings")
            .collect();
        findings.sort_by_key(|s| s.seq);
        let findings: Vec<_> = findings
            .iter()
            .take(6)
            .map(|s| {
                json!({"seq":s.seq,"reviewer":s.reviewer,
            "link":format!("{}#{}",task.repo,c.pr),"text":s.evidence})
            })
            .collect();
        json!({"round":heads.len()+1,"earlier":latest.head,"earlier_scope":[latest.main,latest.base],"findings":findings})
    }
}
