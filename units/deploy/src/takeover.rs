//! A process can be healthy and still not serve: it stands by until the one that it replaces
//! hands over (hgl-ai#8557). The roll, or the roll-back, is over only once it serves.
use super::*;

/// How the detail of an OK check begins while its process waits for the other one to hand
/// over what both need, as the writer of state does. A standby that only waits for the end
/// of the old one's work, such as a bridge, does not say it: nobody waits for that.
const STANDBY: &str = "standby: ";

/// The process of a healthy answer that stands by, with what it says of that.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Standby {
    pub process: String,
    pub says: String,
}
impl Standby {
    pub(crate) fn of(health: &Value) -> Option<Self> {
        let checks = health["checks"].as_array()?;
        let mut ok = checks.iter().filter(|check| check["level"] == "ok");
        let says = ok.find_map(|check| {
            let detail = string(&check["detail"]);
            detail.starts_with(STANDBY).then_some(detail)
        })?;
        Some(Self {
            process: string(&health["id"]).into(),
            says: hgl_ai_kit::redact::single_line(says, 110),
        })
    }
}

/// The wait for a process that stood by at the last look, while the old one serves on. It
/// ends with the stage.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Takeover {
    /// Unix microseconds.
    pub since_us: i64,
    /// When it last gave a healthy answer, Unix microseconds.
    pub answered_us: i64,
    pub process: String,
    /// For a person, with why a handoff failed.
    pub shown: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
}

fn spent(since_us: i64, now_us: i64) -> Duration {
    Duration::from_micros(now_us.saturating_sub(since_us).max(0) as u64)
}

impl Takeover {
    pub(crate) fn new(standby: &Standby, now_us: i64) -> Self {
        Self {
            since_us: now_us,
            answered_us: now_us,
            process: standby.process.clone(),
            shown: format!("waits to take over: {}", standby.says),
            failed: None,
        }
    }

    /// Take the next look: a healthy process that still stands by, or none that is healthy.
    /// An error is why the wait is over without a takeover.
    pub(crate) fn look(
        &mut self,
        standby: Option<&Standby>,
        now_us: i64,
        limits: &limits::Limits,
    ) -> Result<(), String> {
        let mut says = "no healthy answer";
        if let Some(standby) = standby {
            if standby.process != self.process {
                self.failed = Some("the new process started again".into());
                self.process.clone_from(&standby.process);
            }
            self.answered_us = now_us;
            says = &standby.says;
        } else if spent(self.answered_us, now_us).as_secs() >= limits.health_seconds {
            return Err("was not healthy any more while it waited to take over".into());
        }
        let last = self.failed.as_ref();
        let last = last.map_or(String::new(), |why| format!(", last handoff failed: {why}"));
        self.shown = format!("waits to take over: {says}{last}");
        let most = limits.takeover_seconds;
        if spent(self.since_us, now_us).as_secs() >= most {
            return Err(format!(
                "did not take over in {most} s (takeover_seconds): {says}{last}"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: i64 = 1_000_000;

    fn standby(process: &str) -> Standby {
        let health = json!({"id":process,"checks":[
            {"name":"settings","level":"ok"},
            {"name":"picture","level":"ok","detail":"standby: reading"},
        ]});
        Standby::of(&health).unwrap()
    }

    #[test]
    fn only_a_process_that_waits_for_a_handoff_stands_by() {
        assert_eq!(standby("new").says, "standby: reading");
        for check in [
            // A bridge, a builder or a forge adaptor: its old process only ends its work.
            json!({"name":"standby","level":"ok","detail":"no work until the other bridge ends"}),
            json!({"name":"picture","level":"ok","detail":"history read"}),
            json!({"name":"picture","level":"warn","detail":"standby: reading"}),
            json!({"name":"picture","level":"ok"}),
        ] {
            let health = json!({"id":"new","checks":[check]});
            assert_eq!(Standby::of(&health), None, "{health}");
        }
    }

    #[test]
    fn a_standby_waits_until_its_limit_and_then_says_why() {
        let limits = limits::Limits::default();
        let most = limits.takeover_seconds as i64 * SECOND;
        let mut wait = Takeover::new(&standby("new"), 0);
        wait.look(Some(&standby("new")), most - 1, &limits).unwrap();
        assert_eq!(wait.shown, "waits to take over: standby: reading");
        let why = wait.look(Some(&standby("new")), most, &limits);
        let why = why.unwrap_err();
        assert!(why.contains("takeover_seconds): standby: reading"), "{why}");
    }

    #[test]
    fn a_handoff_that_failed_is_shown_with_its_reason_and_does_not_end_the_wait() {
        let limits = limits::Limits::default();
        let mut wait = Takeover::new(&standby("new"), 0);
        for at in [1, 2] {
            wait.look(Some(&standby("again")), at * SECOND, &limits)
                .unwrap();
            assert!(
                wait.shown
                    .ends_with("last handoff failed: the new process started again")
            );
        }
    }

    #[test]
    fn a_standby_that_is_gone_ends_the_wait_after_the_health_limit() {
        let limits = limits::Limits::default();
        let most = limits.health_seconds as i64 * SECOND;
        let mut wait = Takeover::new(&standby("new"), 0);
        wait.look(Some(&standby("new")), 10 * SECOND, &limits)
            .unwrap();
        // It counts from the last healthy answer.
        wait.look(None, most, &limits).unwrap();
        assert!(wait.shown.contains("no healthy answer"), "{}", wait.shown);
        wait.look(None, 10 * SECOND + most, &limits).unwrap_err();
        // The clock was set back.
        wait.look(None, 0, &limits).unwrap();
    }
}
