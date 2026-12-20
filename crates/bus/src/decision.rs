//! Appending to `decisions.log` (OWN-8): compare-and-set appends that keep the
//! newest [`DECISIONS_KEEP`] lines within [`DECISIONS_MAX_BYTES`]. Lives here so
//! library writers — the capability table's write functions (hgl-ai#1069) — can
//! log a decision themselves; the owner crate re-exports the public calls.

use super::*;
use hgl_ai_proto::KEY_DECISIONS;

/// Most lines `decisions.log` keeps.
pub const DECISIONS_KEEP: usize = 2000;

/// The log's bytes kept at most: well inside the bucket's value limit.
pub const DECISIONS_MAX_BYTES: usize = 768 << 10;

/// The longest one decision line.
pub const DECISION_LINE_MAX: usize = 16 << 10;

/// `text` with `line` appended, then its newest lines only: at most
/// [`DECISIONS_KEEP`] of them and [`DECISIONS_MAX_BYTES`] in all.
fn appended(text: &str, line: &str) -> String {
    let mut lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines.push(line);
    let mut skip = lines.len().saturating_sub(DECISIONS_KEEP);
    let mut size: usize = lines[skip..].iter().map(|l| l.len() + 1).sum();
    while size > DECISIONS_MAX_BYTES && skip + 1 < lines.len() {
        size -= lines[skip].len() + 1;
        skip += 1;
    }
    let mut value = lines[skip..].join("\n");
    value.push('\n');
    value
}

async fn append_decision(
    bus: &Bus,
    line: &str,
    matches: Option<&(dyn Fn(&str) -> bool + Send + Sync)>,
) -> Result<()> {
    let line = line.replace(['\n', '\r'], " ");
    let line = line.trim();
    for _ in 0..64 {
        let cur = bus.decision_get().await?;
        let (text, rev) = cur.map_or((String::new(), 0), |e| (e.value, e.revision));
        if matches.is_some_and(|m| text.lines().any(m)) {
            return Ok(());
        }
        let value = appended(&text, line);
        match bus.decision_update(&value, rev).await {
            Err(BusError::Conflict { .. }) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            other => {
                other?;
                return Ok(());
            }
        }
    }
    Err(BusError::Nats(format!(
        "{KEY_DECISIONS}: other writers keep changing it"
    )))
}

impl Bus {
    /// Append one line to `decisions.log`, keeping its newest [`DECISIONS_KEEP`]
    /// lines in the same compare-and-set, so the value never outgrows the bucket.
    /// Newlines in `line` become spaces.
    pub async fn decision_append(&self, line: &str) -> Result<()> {
        if line.len() > DECISION_LINE_MAX {
            return Err(BusError::Nats(format!(
                "a decision line is at most {DECISION_LINE_MAX} bytes; this one is {}",
                line.len()
            )));
        }
        append_decision(self, line, None).await
    }

    /// [`Bus::decision_append`], unless the log already holds `line` (a fold done
    /// again). The check runs inside the compare-and-set loop, so concurrent
    /// writers of one identical line converge on one record.
    pub async fn decision_once(&self, line: &str) -> Result<()> {
        let matches: &(dyn Fn(&str) -> bool + Send + Sync) = &|l| l == line;
        append_decision(self, line, Some(matches)).await
    }

    /// [`Bus::decision_once`] for a review policy write (hgl-ai#2526): each attempt is
    /// fenced like the policy's own writes, on the review policy's marker (which only its
    /// writer may publish) and the stream `identity` captured before the write, so a
    /// refused writer appends nothing and a replaced bucket gets no stale line.
    pub async fn review_policy_decision(&self, line: &str, identity: i128) -> Result<()> {
        if line.len() > DECISION_LINE_MAX {
            return Err(BusError::Nats(format!(
                "a decision line is at most {DECISION_LINE_MAX} bytes; this one is {}",
                line.len()
            )));
        }
        let line = line.replace(['\n', '\r'], " ");
        let line = line.trim();
        for _ in 0..64 {
            let (entry, rev) = self.state_last(KEY_DECISIONS).await?;
            let text = entry.map(|e| e.value).unwrap_or_default();
            if text.lines().any(|l| l == line) {
                return Ok(());
            }
            let value = appended(&text, line);
            match self
                .fenced_cas(
                    hgl_ai_proto::review_policy::FENCE,
                    KEY_DECISIONS,
                    &value,
                    rev,
                    identity,
                )
                .await
            {
                Err(BusError::Conflict { .. }) => continue,
                other => return other,
            }
        }
        Err(BusError::Nats(format!(
            "{KEY_DECISIONS}: other writers keep changing it"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_stays_bounded() {
        let mut text = String::new();
        for i in 0..2100 {
            text = appended(&text, &format!("{i} short"));
        }
        assert_eq!(text.lines().count(), DECISIONS_KEEP);
        assert!(text.starts_with("100 short\n") && text.ends_with("2099 short\n"));
        let long = "x".repeat(4000);
        for _ in 0..400 {
            text = appended(&text, &long);
        }
        assert!(text.len() <= DECISIONS_MAX_BYTES, "{}", text.len());
        assert!(text.ends_with(&format!("{long}\n")));
    }
}
