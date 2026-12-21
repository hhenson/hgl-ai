//! Open land asks. A request id replaces the retained note's stream and sequence.
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    Message,
    clock::{Time, compact},
    hub,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const OVERDUE_AFTER: u64 = 30 * 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandAsk {
    pub repo: String,
    pub pr: u64,
    pub head: String,
    #[serde(with = "compact")]
    pub asked_at: Time,
    pub request: String,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub under_way: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Queue {
    pub repo: String,
    pub asks: Vec<LandAsk>,
}

#[derive(Debug, Serialize)]
pub struct PendingLandAsk<'a> {
    #[serde(flatten)]
    pub entry: &'a LandAsk,
    pub age_seconds: u64,
    pub overdue: bool,
}

impl LandAsk {
    fn bump(&mut self) -> Result<()> {
        self.revision = self
            .revision
            .checked_add(1)
            .context("entry revision exhausted")?;
        Ok(())
    }
    pub fn matches_item(&self, item: &Value) -> bool {
        item["repo"] == self.repo
            && item["pr"] == self.pr
            && item["head"] == self.head
            && item["id"] == self.request
            && item["at"] == self.revision
    }
}

impl Queue {
    /// Fold only after request deduplication. While a push is unresolved, settle it
    /// before accepting a replacement, a withdrawal or another dispatch.
    pub fn apply(&mut self, m: &Message) -> Result<()> {
        let env = &m.env;
        ensure!(
            env.check().is_ok() && env.kind == "req.lander.land" && env.v == 1,
            "invalid Land request"
        );
        ensure!(
            matches!(
                env.sender.as_str(),
                "coordinator" | "console" | "slack" | "operator"
            ),
            "unauthorized Land sender"
        );
        let about = env.about.as_ref().context("missing target")?;
        ensure!(about.repo.as_ref() == Some(&self.repo), "wrong repository");
        let pr = about.pr.context("missing PR")?;
        let head = about.head.as_ref().context("missing head")?;
        // Until the queue contract can retain the task, never lose it on restart.
        ensure!(
            about.issue.is_none_or(|issue| issue == pr),
            "queue cannot retain a distinct task yet"
        );
        ensure!(
            !self.asks.iter().any(|a| a.under_way),
            "settle the pending push first"
        );
        if let Some(current) = self.asks.iter_mut().find(|a| a.pr == pr && a.head == *head) {
            return current.bump();
        }
        self.asks.retain(|ask| ask.pr != pr);
        self.asks.push(LandAsk {
            repo: self.repo.clone(),
            pr,
            head: head.clone(),
            asked_at: env.time,
            request: env.id.clone(),
            revision: 1,
            under_way: false,
        });
        self.asks
            .sort_by(|a, b| (a.asked_at, &a.repo, a.pr).cmp(&(b.asked_at, &b.repo, b.pr)));
        Ok(())
    }

    pub fn begin(&mut self, expected: &LandAsk) -> Result<()> {
        let first = self.asks.first_mut().context("empty queue")?;
        ensure!(first == expected && !first.under_way, "queue front changed");
        first.bump()?;
        first.under_way = true;
        Ok(())
    }

    pub fn settle(&mut self, expected: &LandAsk, landed: bool) -> Result<()> {
        ensure!(
            expected.under_way && self.asks.first() == Some(expected),
            "attempt changed"
        );
        if landed {
            self.asks.remove(0);
        } else {
            let first = &mut self.asks[0];
            first.bump()?;
            first.under_way = false;
        }
        Ok(())
    }

    /// Only after fencing and reconciling the attempt. A landed attempt
    /// follows settle instead. A miss is dropped without a retry.
    pub fn withdraw_missed(&mut self, expected: &LandAsk, item: &Value) -> Result<()> {
        ensure!(
            expected.under_way
                && expected.matches_item(item)
                && self.asks.first() == Some(expected),
            "attempt changed"
        );
        self.asks.remove(0);
        Ok(())
    }

    /// Ordinary withdrawal never displaces an unresolved push.
    pub fn withdraw(&mut self, item: &Value) -> Result<()> {
        let i = self
            .asks
            .iter()
            .position(|a| a.matches_item(item))
            .context("entry changed")?;
        ensure!(!self.asks[i].under_way, "settle the pending push first");
        self.asks.remove(i);
        Ok(())
    }

    pub fn pending(&self, now: Time) -> Vec<PendingLandAsk<'_>> {
        self.asks
            .iter()
            .map(|entry| {
                let age_seconds = (now - entry.asked_at).num_seconds().max(0) as u64;
                PendingLandAsk {
                    entry,
                    age_seconds,
                    overdue: age_seconds > OVERDUE_AFTER,
                }
            })
            .collect()
    }

    pub fn check(&self, repo: &str) -> Result<()> {
        ensure!(
            self.repo == repo && hub::is_repo(repo),
            "invalid queue repository"
        );
        let mut seen = std::collections::BTreeSet::new();
        for (i, a) in self.asks.iter().enumerate() {
            ensure!(
                a.repo == repo
                    && a.pr > 0
                    && seen.insert(a.pr)
                    && hub::is_head(&a.head)
                    && hub::is_id(&a.request)
                    && a.revision > 0
                    && (!a.under_way || i == 0),
                "invalid queue entry"
            );
        }
        ensure!(
            self.asks.is_sorted_by_key(|a| (a.asked_at, a.pr)),
            "unsorted queue"
        );
        Ok(())
    }
}
