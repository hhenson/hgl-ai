use super::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    Waiting,
    Refused,
    Partial,
    HeadMoved,
    Landed,
    Closed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<Box<super::super::owner::Authority>>,
    pub stream: String,
    pub seq: u64,
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub state: State,
    pub reason: String,
    pub main: Option<String>,
    /// Positive evidence from the push or a later primary history read.
    /// A partial verdict alone can also mean that a ref was unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_merge: Option<String>,
    pub first_check: DateTime<Utc>,
    pub last_check: DateTime<Utc>,
    /// First observed refusal in this episode. Older records start the
    /// clock on the next confirmed refusal, never from the age of the ask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused_since: Option<DateTime<Utc>>,
    partial_since: Option<DateTime<Utc>>,
    // A crash can leave the ask out of the fold (landed notes already sent)
    // while the landing journal still owes a comment or pins.
    pub active: bool,
    // Save the obligation in the same CAS as the outcome. A withdrawal
    // or changed result must not replace it before the send is confirmed.
    #[serde(default)]
    pub owed: bool,
    // A head move can be reported even when the per-PR checkpoint failed.
    // Retain the ask until its push proof has also been saved.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub repair_move: bool,
    notified: BTreeSet<String>,
    #[serde(skip)]
    revision: u64,
}

pub(super) fn key(stream: &str, seq: u64) -> String {
    format!("{}{stream}.{seq}", hgl_ai_proto::LANDER_ASK_PREFIX)
}

impl Record {
    pub(super) fn decode(key: &str, value: &[u8]) -> Result<Self> {
        let record: Self =
            serde_json::from_slice(value).map_err(|_| crate::invalid("invalid lander record"))?;
        if key != record.key()
            || record.seq == 0
            || !record
                .stream
                .parse::<i128>()
                .is_ok_and(|n| n > 0 && n.to_string() == record.stream)
            || hgl_ai_proto::check_task_repo(&record.repo).is_err()
            || hgl_ai_proto::repo_key(&record.repo) != record.repo
            || record.pr == 0
            || hgl_ai_proto::check_head(&record.head).is_err()
        {
            return Err(crate::invalid("invalid lander record identity"));
        }
        Ok(record)
    }

    /// The provider verified that neither main contains the staged merge.
    /// Waiting for another verdict no longer owns the repository.
    pub fn staging_only(&mut self) {
        self.active = false;
        // Releasing a dispatch ends a partial push, not a prior refusal.
        // Keep that verdict until a new check replaces it.
        if self.state == State::Partial {
            self.state = State::Waiting;
            self.partial_since = None;
        }
    }

    pub fn new(ask: &LandAsk, now: DateTime<Utc>) -> Self {
        Self {
            owner: ask.owner.clone(),
            stream: ask.stream.clone(),
            seq: ask.seq,
            repo: ask.repo.clone(),
            pr: ask.pr,
            head: ask.head.clone(),
            state: State::Waiting,
            reason: String::new(),
            main: None,
            primary_merge: None,
            first_check: now,
            last_check: now,
            refused_since: None,
            partial_since: None,
            active: false,
            owed: false,
            repair_move: false,
            notified: BTreeSet::new(),
            revision: 0,
        }
    }

    pub fn key(&self) -> String {
        key(&self.stream, self.seq)
    }

    pub fn matches(&self, ask: &LandAsk) -> bool {
        self.owner == ask.owner
            && self.stream == ask.stream
            && self.seq == ask.seq
            && self.repo == ask.repo
            && self.pr == ask.pr
            && self.head == ask.head
    }

    pub fn done(&self) -> bool {
        matches!(self.state, State::Closed | State::Landed | State::HeadMoved)
            || (self.owner.is_some() && self.state == State::Refused)
    }

    pub fn outstanding(&self) -> bool {
        self.active || self.owed || self.repair_move
    }

    pub async fn reload(&mut self, bus: &Bus) -> Result<()> {
        let (entry, rev) = bus.state_last(&self.key()).await?;
        if let Some(entry) = entry {
            let saved: Self = serde_json::from_str(&entry.value)
                .map_err(|_| crate::invalid("invalid lander record"))?;
            if saved.key() != self.key()
                || saved.owner != self.owner
                || saved.repo != self.repo
                || saved.pr != self.pr
                || saved.head != self.head
            {
                return Err(crate::invalid("lander record target mismatch"));
            }
            *self = saved;
        }
        self.revision = rev;
        Ok(())
    }

    pub async fn save(&mut self, bus: &Bus) -> Result<()> {
        // Includes intermediate and error checkpoints outside finish().
        if self.state != State::Refused {
            self.refused_since = None;
        }
        let value = serde_json::to_string(self).map_err(|_| crate::invalid("lander record"))?;
        self.revision = bus
            .state_replace(&self.key(), &value, self.revision)
            .await?;
        Ok(())
    }

    pub async fn finish(
        &mut self,
        s: &Settings,
        bus: &Bus,
        now: DateTime<Utc>,
        state: State,
        reason: &str,
    ) -> Result<()> {
        self.last_check = now;
        // A hold during acknowledgement doesn't restart the partial alert clock.
        let state = if self.state == State::Partial && state == State::Waiting {
            State::Partial
        } else {
            state
        };
        if state == State::Refused && (self.state != State::Refused || self.refused_since.is_none())
        {
            self.refused_since = Some(now);
        }
        self.state = state;
        self.reason = status_line(reason);
        self.active = state == State::Partial || (self.active && state == State::Waiting);
        if state == State::Partial {
            self.partial_since.get_or_insert(now);
        } else {
            self.partial_since = None;
        }
        self.owed = matches!(state, State::Refused | State::HeadMoved)
            && !self.notified.contains(&self.notice_digest());
        // Each early return in the lease holder can finish a record.
        // Keep the checkpoint and Notes replay off its dispatch stack.
        Box::pin(async {
            self.save(bus).await?;
            self.notify(s, bus, now).await
        })
        .await
    }

    fn notice_digest(&self) -> String {
        hex::encode(Sha256::digest(self.message().as_bytes()))
    }

    fn message(&self) -> String {
        match self.state {
            State::HeadMoved => self.reason.clone(),
            State::Refused => format!("refused ({})", self.reason),
            _ => "still partial after ten minutes".to_string(),
        }
    }

    pub async fn notify(&mut self, s: &Settings, bus: &Bus, now: DateTime<Utc>) -> Result<()> {
        let alert = self.state == State::Partial
            && self
                .partial_since
                .is_some_and(|t| now - t >= chrono::Duration::minutes(10));
        if !(self.owed || alert) {
            return Ok(());
        }
        let message = self.message();
        let digest = self.notice_digest();
        if self.notified.contains(&digest) {
            return Ok(());
        }
        let id = format!("{}/{digest}", self.key());
        // The retained id closes the publish/checkpoint gap past broker deduplication.
        let (stream, first, _) = bus.notes_window().await?;
        let from = if stream == self.stream {
            self.seq
        } else {
            first.max(1)
        };
        let retained = bus.retained_note(Some(&s.controller), from, &id).await?;
        if bus.notes_tail().await?.0 != stream {
            return Err(crate::invalid("Notes stream changed during notice lookup"));
        }
        if retained.is_none() {
            let mut note = Note::new(
                s.controller.clone(),
                s.controller.clone(),
                NoteKind::Note,
                format!(
                    "[{}] Land ask {} for {}#{} at {} {message}",
                    s.controller_runtime, self.seq, self.repo, self.pr, self.head
                ),
            );
            note.repo = Some(self.repo.clone());
            note.issue = self.pr;
            note.head = Some(self.head.clone());
            bus.send_with_id(&note, &id).await?;
        }
        self.notified.insert(digest);
        self.owed = false;
        self.save(bus).await
    }
}
