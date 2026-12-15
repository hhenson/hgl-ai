use super::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum State {
    Waiting,
    Refused,
    Partial,
    Landed,
    Closed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Record {
    pub stream: String,
    pub seq: u64,
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub state: State,
    pub reason: String,
    pub main: Option<String>,
    pub first_check: DateTime<Utc>,
    pub last_check: DateTime<Utc>,
    partial_since: Option<DateTime<Utc>>,
    // A crash can leave the ask out of the fold (landed notes already sent)
    // while the landing journal still owes a comment or pins.
    pub active: bool,
    notified: BTreeSet<String>,
    #[serde(skip)]
    revision: u64,
}

impl Record {
    pub fn new(stream: &str, ask: &LandAsk, now: DateTime<Utc>) -> Self {
        Self {
            stream: stream.into(),
            seq: ask.seq,
            repo: ask.repo.clone(),
            pr: ask.pr,
            head: ask.head.clone(),
            state: State::Waiting,
            reason: String::new(),
            main: None,
            first_check: now,
            last_check: now,
            partial_since: None,
            active: false,
            notified: BTreeSet::new(),
            revision: 0,
        }
    }

    pub fn key(&self) -> String {
        format!("lander.ask.{}.{}", self.stream, self.seq)
    }

    pub fn matches(&self, ask: &LandAsk) -> bool {
        self.seq == ask.seq && self.repo == ask.repo && self.pr == ask.pr && self.head == ask.head
    }

    pub fn done(&self) -> bool {
        matches!(self.state, State::Closed | State::Landed)
    }

    pub async fn reload(&mut self, bus: &Bus) -> Result<()> {
        let (entry, rev) = bus.state_last(&self.key()).await?;
        if let Some(entry) = entry {
            let saved: Self = serde_json::from_str(&entry.value)
                .map_err(|_| crate::invalid("invalid lander record"))?;
            if saved.key() != self.key()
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
        self.state = state;
        self.reason = status_line(reason);
        self.active = state == State::Partial;
        if self.active {
            self.partial_since.get_or_insert(now);
        } else {
            self.partial_since = None;
        }
        self.save(bus).await?;
        self.notify(s, bus, now).await
    }

    pub async fn notify(&mut self, s: &Settings, bus: &Bus, now: DateTime<Utc>) -> Result<()> {
        let message = match self.state {
            State::Refused => format!("refused ({})", self.reason),
            State::Partial
                if self
                    .partial_since
                    .is_some_and(|t| now - t >= chrono::Duration::minutes(10)) =>
            {
                "still partial after ten minutes".to_string()
            }
            _ => return Ok(()),
        };
        let digest = hex::encode(Sha256::digest(message.as_bytes()));
        if self.notified.contains(&digest) {
            return Ok(());
        }
        let id = format!("{}/{digest}", self.key());
        // The retained id closes the publish/checkpoint gap past broker deduplication.
        if bus
            .retained_note(Some(&s.controller), self.seq, &id)
            .await?
            .is_none()
        {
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
        self.save(bus).await
    }
}
