//! Ready order from candidates.rs. One review input step per owning task.
//! Order by the hub's EVT place, not a sender's clock.
use crate::{
    Assessment, LandingSettings, Requirement, Rules, Task,
    pull::{Observation, Pull},
    writers::Writers,
};
use hgl_ai_kit::{About, Draft, Hub, Message};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct History {
    ready: BTreeMap<String, Vec<Ready>>,
    seen: BTreeSet<String>,
    pull: Option<Pull>,
    issue_labels: Option<Vec<String>>,
    issue_risk_high: bool,
    // The issue closed while its PR's outcome was open.
    #[serde(default)]
    issue_closed: bool,
    pub writers: Writers,
    pub step: Option<ReviewDecision>,
}

/// One stay of a PR at a head.
pub(crate) struct Visit {
    pub pr: u64,
    pub head: String,
    /// The EVT place of the push that returned to the head, or 0.
    pub from: u64,
    /// The EVT place after which evidence can belong to it.
    pub after: u64,
}

impl Visit {
    /// Whether something that rests on this EVT place belongs here. Compare
    /// places, never two visits: an earlier event that comes late can show
    /// that this visit is a return, or move the place it starts after.
    pub fn holds(&self, at: u64) -> bool {
        at >= self.from
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Ready {
    at: u64,
    pr: Option<u64>,
    topic: Option<(String, String)>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct Candidate {
    pub pr: u64,
    pub head: String,
    pub ready_at: u64,
    pub class: Requirement,
    pub assessment: Assessment,
    pub writers: BTreeSet<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct ReviewDecision {
    pub task: Task,
    pub trigger: u64,
    pub head: String,
    pub pr: Option<u64>,
    pub choice: Result<Candidate, String>,
    supersedes: Option<String>,
    // One trigger can fold several tasks, for a same-ID writer conflict.
    // Each task then needs its own decision ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
}

/// A stable ID fragment for one task, for IDs shared by a trigger.
pub(crate) fn scope(task: &Task) -> String {
    use sha2::{Digest, Sha256};
    let digest = format!(
        "{:x}",
        Sha256::digest(format!("{}#{}", task.repo, task.issue))
    );
    digest[..16].to_owned()
}

impl History {
    pub fn seen(&self, id: &str) -> bool {
        self.seen.contains(id)
    }

    pub fn issue(&mut self, id: &str, names: Vec<String>, current: bool) {
        self.seen.insert(id.to_owned());
        // No actor is stamped on a label snapshot. Only proof of an owner
        // removal could clear the observed risk-high floor.
        self.issue_risk_high |= crate::tier::has_label(&names, "risk-high");
        if current {
            self.issue_labels = Some(names);
        }
        if self.issue_risk_high
            && let Some(labels) = &mut self.issue_labels
            && !crate::tier::has_label(labels, "risk-high")
        {
            labels.push("risk-high".into());
        }
    }

    pub fn ready_after(&self) -> u64 {
        self.pull.as_ref().map_or(0, |p| p.current().ready_after)
    }

    /// The open PR's current visit. Evidence and decisions for another one
    /// never apply to it.
    pub fn visit(&self) -> Option<Visit> {
        let pull = self.pull.as_ref().filter(|p| !p.closed)?;
        let current = pull.current();
        Some(Visit {
            pr: pull.number,
            head: current.head?.clone(),
            from: current.returned,
            after: current.ready_after,
        })
    }

    pub fn has_pull(&self) -> bool {
        self.pull.is_some()
    }

    pub fn active(&self) -> bool {
        self.pull.is_some() || !self.ready.is_empty()
    }

    pub fn current(
        &self,
        task: &Task,
        rules: &Rules,
        settings: &LandingSettings,
    ) -> Option<ReviewDecision> {
        let mut step = self.step.clone()?;
        step.choice = self.plan_item(task, rules, settings).map_err(str::to_owned);
        Some(step)
    }
    pub fn pull_number(&self) -> Option<u64> {
        self.pull.as_ref().map(|p| p.number)
    }

    pub fn open_pull(&self) -> Option<u64> {
        self.pull.as_ref().filter(|p| !p.closed).map(|p| p.number)
    }

    /// Whether the issue is closed and no landing can follow. A PR that is
    /// open can still have merged, and a merged one waits for the lander.
    pub fn over(&self) -> bool {
        self.issue_closed && self.pull.as_ref().is_none_or(|p| p.closed && !p.merged)
    }

    pub fn issue_closed(&mut self, closed: bool) -> bool {
        std::mem::replace(&mut self.issue_closed, closed) != closed
    }

    /// A closed PR that did not merge gives way to the task's next one.
    /// Gives the number that it leaves behind.
    pub fn supersede(&mut self, next: u64) -> Option<u64> {
        let old = self
            .pull
            .take_if(|p| p.closed && !p.merged && p.number != next)?;
        Some(old.number)
    }

    pub async fn observe(
        &mut self,
        hub: &dyn Hub,
        o: &Observation,
        initial: Pull,
    ) -> anyhow::Result<Result<bool, &'static str>> {
        let first = self.pull.is_none();
        let pull = self.pull.get_or_insert(initial);
        if pull.number != o.number {
            return Ok(Err("conflicting PR for task"));
        }
        let changed = pull.apply(hub, o).await?;
        if changed && pull.closed {
            self.ready.clear();
        }
        Ok(Ok(first || changed))
    }

    pub fn ready(&mut self, m: &Message) -> Result<bool, &'static str> {
        let about = m.env.about.as_ref().unwrap();
        let head = about.head.as_ref().unwrap();
        if !self.seen.insert(m.env.id.clone()) {
            return Ok(false);
        }
        if let Some(pull) = &self.pull {
            // Once a PR is closed, only a Ready for another can count.
            if pull.closed && about.pr == Some(pull.number) {
                return Ok(true);
            }
            if !pull.closed && about.pr.is_some_and(|n| n != pull.number) {
                return Err("Ready names another PR");
            }
        }
        let topic = match m.env.seat_parts.as_ref().map(|p| &p.seat) {
            Some(hgl_ai_kit::Seat::Topic { name, .. }) => {
                Some((name.clone(), m.env.role.clone().unwrap()))
            }
            _ => None,
        };
        let claims = self.ready.entry(head.clone()).or_default();
        if let Some(claim) = claims
            .iter_mut()
            .find(|r| r.pr == about.pr && r.topic == topic)
        {
            claim.at = claim.at.max(m.place.seq);
        } else {
            claims.push(Ready {
                pr: about.pr,
                at: m.place.seq,
                topic,
            });
        }
        Ok(true)
    }

    fn plan_item(
        &self,
        task: &Task,
        rules: &Rules,
        settings: &LandingSettings,
    ) -> Result<Candidate, &'static str> {
        let pull = self
            .pull
            .as_ref()
            .ok_or("waiting for verified task and PR")?;
        if self.issue_closed {
            return Err(if pull.merged {
                "issue closed, waiting for the lander's record of the merge"
            } else {
                "issue closed, waiting for the PR to close or land"
            });
        }
        if pull.merged {
            return Err("PR merged, waiting for the lander's record");
        }
        if pull.closed {
            return Err("PR closed");
        }
        let current = pull.current();
        if !current.agrees(task.issue) {
            return Err("conflicting PR owner");
        }
        let head = current.head.ok_or("unknown PR head")?;
        let mut claims = self
            .ready
            .get(head)
            .into_iter()
            .flatten()
            .filter(|r| r.at > current.ready_after)
            .peekable();
        claims.peek().ok_or("waiting for Ready at current head")?;
        if current.awaiting_push {
            return Err("waiting for a new push after conflicting PR heads");
        }
        let mut matching = claims
            .filter(|r| r.pr.is_none_or(|n| n == pull.number))
            .peekable();
        matching.peek().ok_or("Ready names another PR")?;
        let ready = matching
            .filter(|r| {
                r.topic
                    .as_ref()
                    .is_none_or(|(name, role)| self.writers.author(name, role, rules))
            })
            .max_by_key(|r| r.at)
            .ok_or("waiting for control author")?;
        let files = pull
            .paths(&current)
            .ok_or("missing complete head comparison")?;
        if current.draft().ok_or("unknown draft at current head")? {
            return Err("draft PR");
        }
        let labels = self.issue_labels.as_ref().ok_or("missing issue labels")?;
        let class = Requirement::parse(labels).ok_or("missing or ambiguous complexity and risk")?;
        let pr_labels = pull.labels(&current).ok_or("missing PR labels")?;
        let assessment = settings.for_routing(&task.repo, files, labels, &pr_labels, class)?;
        let writers = self.writers.chain(task, head, rules)?;
        Ok(Candidate {
            pr: pull.number,
            head: head.clone(),
            ready_at: ready.at,
            class,
            assessment,
            writers,
        })
    }

    pub fn refresh(
        &mut self,
        task: &Task,
        trigger: u64,
        shared: bool,
        rules: &Rules,
        settings: &LandingSettings,
    ) {
        let Some(head) = self
            .pull
            .as_ref()
            .and_then(|p| p.current().head)
            .or_else(|| {
                self.ready
                    .iter()
                    .max_by_key(|(_, claims)| claims.iter().map(|r| r.at).max())
                    .map(|(h, _)| h)
            })
        else {
            return;
        };
        let choice = self.plan_item(task, rules, settings).map_err(str::to_owned);
        let pr = self.pull.as_ref().map(|p| p.number);
        if self
            .step
            .as_ref()
            .is_some_and(|s| s.head == *head && s.pr == pr && s.choice == choice)
        {
            return;
        }
        self.step = Some(ReviewDecision {
            task: task.clone(),
            trigger,
            head: head.clone(),
            pr,
            choice,
            supersedes: self.step.as_ref().map(ReviewDecision::id),
            scope: shared.then(|| scope(task)),
        });
    }

    pub fn close(&mut self, trigger: u64) {
        if let Some(step) = &mut self.step {
            step.supersedes = Some(step.id());
            step.trigger = trigger;
            step.scope = None;
            step.choice = Err("task closed".into());
        }
        self.ready.clear();
        self.issue_closed = false;
        self.pull = None;
        self.writers = Writers::default();
    }
}

impl ReviewDecision {
    pub(crate) fn id(&self) -> String {
        match &self.scope {
            Some(scope) => format!("inputs-{}-{scope}", self.trigger),
            None => format!("inputs-{}", self.trigger),
        }
    }

    pub(crate) fn decision_event(&self) -> Draft {
        let mut body = json!({"trigger":self.trigger,"rule":"ready-review","state":"not-acted","to":null,"candidates":[]});
        if let Some(old) = &self.supersedes {
            body["supersedes"] = json!(old);
        }
        match &self.choice {
            Ok(c) => {
                body["action"] = json!("candidate");
                body["reason"] = json!(format!(
                    "Ready at {} and verified PR, tier {}",
                    c.ready_at, c.assessment.tier
                ));
            }
            Err(reason) => {
                body["action"] = json!("park");
                body["reason"] = json!(reason);
            }
        }
        Draft::new("evt.coordinator.decision", body)
            .v(2)
            .id(self.id())
            .about(About {
                repo: Some(self.task.repo.clone()),
                issue: Some(self.task.issue),
                head: Some(self.head.clone()),
                pr: self.pr,
                ..Default::default()
            })
    }

    pub(crate) fn order(&self, rules: &Rules) -> (usize, u64, &Task) {
        let priority = rules
            .queue_priority
            .iter()
            .position(|repo| repo == &self.task.repo)
            .unwrap_or(usize::MAX);
        (
            priority,
            self.choice.as_ref().map_or(u64::MAX, |c| c.ready_at),
            &self.task,
        )
    }
}
