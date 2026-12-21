//! Ready order from candidates.rs. One review input step per owning task.
//! Order by the hub's EVT place, not a sender's clock.
use crate::{
    Assessment, LandingSettings, Requirement, Rules, Task,
    pull::{Observation, Pull},
    writers::Writers,
};
use hgl_ai_kit::{About, Draft, Message};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct History {
    ready: BTreeMap<String, Ready>,
    pull: Option<Pull>,
    pub issue_labels: Option<Vec<String>>,
    pub writers: Writers,
    pub step: Option<ReviewDecision>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Ready {
    at: u64,
    id: String,
    pr: Option<u64>,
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
}

impl History {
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
    pub fn observe(&mut self, o: &Observation, initial: Pull) -> Result<bool, &'static str> {
        let first = self.pull.is_none();
        let pull = self.pull.get_or_insert(initial);
        if pull.number != o.number {
            return Err("conflicting PR for task");
        }
        let changed = pull.apply(o);
        self.ready
            .retain(|head, _| !pull.closed && !pull.retired.contains(head));
        Ok(first || changed)
    }

    pub fn ready(&mut self, m: &Message) -> Result<bool, &'static str> {
        let about = m.env.about.as_ref().unwrap();
        let head = about.head.as_ref().unwrap();
        if let Some(pull) = &self.pull {
            if pull.closed || pull.retired.contains(head) {
                return Ok(false);
            }
            if about.pr.is_some_and(|n| n != pull.number) {
                return Err("Ready names another PR");
            }
        }
        if let Some(last) = self.ready.get(head)
            && (last.id == m.env.id || last.at >= m.place.seq)
        {
            return Ok(false);
        }
        self.ready.insert(
            head.clone(),
            Ready {
                pr: about.pr,
                at: m.place.seq,
                id: m.env.id.clone(),
            },
        );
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
        if pull.closed {
            return Err("PR closed");
        }
        let head = pull.head.as_ref().ok_or("unknown PR head")?;
        let ready = self
            .ready
            .get(head)
            .ok_or("waiting for Ready at current head")?;
        if ready.pr.is_some_and(|n| n != pull.number) {
            return Err("Ready names another PR");
        }
        if pull.draft {
            return Err("draft PR");
        }
        let files = pull
            .files
            .as_ref()
            .ok_or("missing complete head comparison")?;
        let labels = self.issue_labels.as_ref().ok_or("missing issue labels")?;
        let class = Requirement::parse(labels).ok_or("missing or ambiguous complexity and risk")?;
        let pr_labels = pull.labels.as_ref().ok_or("missing PR labels")?;
        let assessment = settings.for_routing(&task.repo, files, labels, pr_labels, class)?;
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
        rules: &Rules,
        settings: &LandingSettings,
    ) {
        let Some(head) = self
            .pull
            .as_ref()
            .and_then(|p| p.head.as_ref())
            .or_else(|| self.ready.iter().max_by_key(|(_, r)| r.at).map(|(h, _)| h))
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
        });
    }

    pub fn close(&mut self, trigger: u64) {
        if let Some(step) = &mut self.step {
            step.supersedes = Some(step.id());
            step.trigger = trigger;
            step.choice = Err("task closed".into());
        }
        self.ready.clear();
        self.pull = None;
        self.writers = Writers::default();
    }
}

impl ReviewDecision {
    pub(crate) fn id(&self) -> String {
        format!("inputs-{}", self.trigger)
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
