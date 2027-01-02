//! A process can be healthy and still not serve: it stands by until the one that it replaces
//! hands over (hgl-ai#8557). The roll, or the roll-back, is over only once it serves.
use super::*;

/// The units of which an answer without `standby` proves no takeover (`health.v1`). Of any
/// other unit the field counts where it is there.
pub(crate) const UNITS: &[&str] = &["state"];

/// How the detail of an OK check begins while a process without the field waits for the
/// writer's lease.
const STANDBY: &str = "standby: ";

/// What a healthy answer says of the takeover.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Word {
    /// `standby` is true: it has not taken over, whatever became of the old process.
    Waits,
    /// It has no such field, and a check says that it stands by.
    WaitsByText,
    /// `standby` is false.
    Took,
    /// Nothing.
    Nothing,
}

/// A healthy answer of the process to verify.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Answer {
    /// Empty where the answer does not say.
    pub process: String,
    pub word: Word,
    /// The same for a person.
    pub says: String,
}
impl Answer {
    pub(crate) fn of(health: &Value) -> Self {
        let checks = health["checks"].as_array().into_iter().flatten();
        let text = checks
            .filter(|check| check["level"] == "ok")
            .map(|check| string(&check["detail"]))
            .find(|detail| detail.starts_with(STANDBY));
        let (word, plain) = match (health["standby"].as_bool(), text) {
            (Some(true), _) => (Word::Waits, "stands by"),
            (Some(false), _) => (Word::Took, "has taken over"),
            (None, Some(_)) => (Word::WaitsByText, ""),
            (None, None) => (Word::Nothing, "does not say whether it has taken over"),
        };
        let text = text.filter(|_| word != Word::Took);
        Self {
            process: string(&health["id"]).into(),
            word,
            says: hgl_ai_kit::redact::single_line(text.unwrap_or(plain), 110),
        }
    }

    /// It has the field.
    pub(crate) fn tells(&self) -> bool {
        matches!(self.word, Word::Waits | Word::Took)
    }

    /// It says that it stands by.
    pub(crate) fn waits(&self) -> bool {
        matches!(self.word, Word::Waits | Word::WaitsByText)
    }

    /// The process holds what it needs. One that was put back (`before`) can be of a version
    /// from before the field, which then can never say it: there it is enough that its text
    /// no longer says that it stands by.
    pub(crate) fn took_over(&self, before: bool) -> bool {
        self.word == Word::Took || (before && self.word == Word::Nothing)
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
    /// What it said at its last healthy answer.
    #[serde(default)]
    pub says: String,
    /// For a person, with why a handoff failed.
    pub shown: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
}

fn spent(since_us: i64, now_us: i64) -> Duration {
    Duration::from_micros(now_us.saturating_sub(since_us).max(0) as u64)
}

impl Takeover {
    pub(crate) fn new(standby: &Answer, now_us: i64) -> Self {
        Self {
            since_us: now_us,
            answered_us: now_us,
            process: standby.process.clone(),
            says: standby.says.clone(),
            shown: format!("waits to take over: {}", standby.says),
            failed: None,
        }
    }

    /// What is left of `takeover_seconds`.
    pub(crate) fn left(&self, now_us: i64, limits: &limits::Limits) -> Duration {
        Duration::from_secs(limits.takeover_seconds).saturating_sub(spent(self.since_us, now_us))
    }

    fn fails(&mut self, why: String) {
        if self.failed.as_ref() != Some(&why) {
            tracing::warn!(%why, "a handoff failed, and the old process serves on");
            self.failed = Some(why);
        }
    }

    /// Take the next look: a healthy process that is not known to serve, or none. `failed` is what
    /// the old process says of its last handoff. An error is why the wait is over without a
    /// takeover.
    pub(crate) fn look(
        &mut self,
        standby: Option<&Answer>,
        failed: Option<String>,
        now_us: i64,
        limits: &limits::Limits,
    ) -> Result<(), String> {
        let mut says = "no healthy answer";
        if let Some(standby) = standby {
            if standby.process != self.process {
                self.fails("the new process started again".into());
                self.process.clone_from(&standby.process);
            }
            self.answered_us = now_us;
            self.says.clone_from(&standby.says);
            says = &standby.says;
        }
        if let Some(why) = failed {
            self.fails(why);
        }
        let last = self.failed.as_ref();
        let last = last.map_or(String::new(), |why| format!(", last handoff failed: {why}"));
        self.shown = format!("waits to take over: {says}{last}");
        if self.left(now_us, limits).is_zero() {
            // What it said comes last, where a long text is cut.
            return Err(format!(
                "did not take over in {} s (takeover_seconds){last}: {}",
                limits.takeover_seconds, self.says
            ));
        }
        if spent(self.answered_us, now_us).as_secs() >= limits.health_seconds {
            return Err(format!(
                "was not healthy any more while it waited to take over{last}"
            ));
        }
        Ok(())
    }
}

/// Why the last handoff failed, as the old process says: a check `handoff` that is not OK.
pub(crate) fn failed_handoff(health: &Value) -> Option<String> {
    let checks = health["checks"].as_array()?;
    let check = checks
        .iter()
        .find(|check| check["name"] == "handoff" && check["level"] != "ok")?;
    let detail = string(&check["detail"]);
    (!detail.is_empty()).then(|| hgl_ai_kit::redact::single_line(detail, 90))
}

/// A whole reason. Rules takes a pin with one of at most 200 bytes, and refuses a longer one
/// each time.
pub(crate) fn reason(who: &str, why: &str) -> String {
    hgl_ai_kit::redact::single_line(&format!("{who} {why}"), 200)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: i64 = 1_000_000;

    fn standby(process: &str) -> Answer {
        let health = json!({"id":process,"checks":[
            {"name":"settings","level":"ok"},
            {"name":"picture","level":"ok","detail":"standby: reading"},
        ]});
        Answer::of(&health)
    }

    #[test]
    fn only_a_process_that_waits_for_a_handoff_stands_by() {
        let waits = standby("new");
        assert_eq!(
            (waits.word, waits.says.as_str()),
            (Word::WaitsByText, "standby: reading")
        );
        for check in [
            // A bridge, a builder or a forge adaptor: its old process only ends its work.
            json!({"name":"standby","level":"ok","detail":"no work until the other bridge ends"}),
            json!({"name":"picture","level":"ok","detail":"history read"}),
            json!({"name":"picture","level":"warn","detail":"standby: reading"}),
            json!({"name":"picture","level":"ok"}),
        ] {
            let health = json!({"id":"new","checks":[check]});
            assert_eq!(Answer::of(&health).word, Word::Nothing, "{health}");
        }
    }

    /// hgl-ai#8676: no text is read where the field is there.
    #[test]
    fn the_field_decides_before_the_text_of_a_check() {
        let reading = json!({"name":"picture","level":"ok","detail":"standby: reading"});
        for (field, checks, word, says) in [
            (true, json!([]), Word::Waits, "stands by"),
            (true, json!([reading]), Word::Waits, "standby: reading"),
            (false, json!([reading]), Word::Took, "has taken over"),
        ] {
            let answer = Answer::of(&json!({"id":"new","standby":field,"checks":checks}));
            assert_eq!((answer.word, answer.says.as_str()), (word, says));
        }
    }

    #[test]
    fn only_a_version_from_before_the_field_may_leave_it_out() {
        let of = |word| Answer {
            word,
            ..standby("new")
        };
        for (word, new, before) in [
            (Word::Took, true, true),
            (Word::Nothing, false, true),
            (Word::WaitsByText, false, false),
            (Word::Waits, false, false),
        ] {
            let answer = of(word);
            assert_eq!(
                (answer.took_over(false), answer.took_over(true)),
                (new, before)
            );
        }
    }

    #[test]
    fn a_standby_waits_until_its_limit_and_then_says_why() {
        let limits = limits::Limits::default();
        let most = limits.takeover_seconds as i64 * SECOND;
        let mut wait = Takeover::new(&standby("new"), 0);
        wait.look(Some(&standby("new")), None, most - 1, &limits)
            .unwrap();
        assert_eq!(wait.shown, "waits to take over: standby: reading");
        let why = wait.look(Some(&standby("new")), None, most, &limits);
        let why = why.unwrap_err();
        assert!(
            why.contains("(takeover_seconds): standby: reading"),
            "{why}"
        );
    }

    #[test]
    fn a_handoff_that_failed_is_shown_with_its_reason_and_does_not_end_the_wait() {
        let limits = limits::Limits::default();
        let mut wait = Takeover::new(&standby("new"), 0);
        for at in [1, 2] {
            wait.look(Some(&standby("again")), None, at * SECOND, &limits)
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
        wait.look(Some(&standby("new")), None, 10 * SECOND, &limits)
            .unwrap();
        // It counts from the last healthy answer.
        wait.look(None, None, most, &limits).unwrap();
        assert!(wait.shown.contains("no healthy answer"), "{}", wait.shown);
        wait.look(None, None, 10 * SECOND + most, &limits)
            .unwrap_err();
        // The clock was set back.
        wait.look(None, None, 0, &limits).unwrap();
    }

    /// The reader stays healthy, and only the old process knows that its wait was over.
    #[test]
    fn a_handoff_that_timed_out_is_told_by_the_old_process() {
        let why = "standby did not catch up in time";
        let check = |name, level| json!({"checks":[{"name":name,"level":level,"detail":why}]});
        assert_eq!(failed_handoff(&check("handoff", "ok")), None);
        assert_eq!(failed_handoff(&check("picture", "warn")), None);
        let failed = failed_handoff(&check("handoff", "warn"));
        assert_eq!(failed.as_deref(), Some(why));
        let (limits, new) = (limits::Limits::default(), standby("new"));
        let mut wait = Takeover::new(&new, 0);
        wait.look(Some(&new), failed, SECOND, &limits).unwrap();
        // It stays shown while the next try runs.
        wait.look(Some(&new), None, 2 * SECOND, &limits).unwrap();
        let shown = format!("waits to take over: standby: reading, last handoff failed: {why}");
        assert_eq!(wait.shown, shown);
    }

    #[test]
    fn the_longest_reason_fits_a_pin_and_keeps_why_the_handoff_failed() {
        let long = format!("standby: {}", "\u{e9}".repeat(300));
        let check = json!({"name":"picture","level":"ok","detail":long});
        let long = Answer::of(&json!({"id":"new","checks":[check]}));
        let limits = limits::Limits::default();
        let mut wait = Takeover::new(&long, 0);
        let most = limits.takeover_seconds as i64 * SECOND;
        let failed = Some("the new process started again".into());
        let why = wait.look(Some(&long), failed, most, &limits).unwrap_err();
        for who in ["the new version", "the version put back"] {
            let reason = reason(who, &why);
            assert!(reason.len() <= 200, "{} {reason}", reason.len());
            assert!(reason.contains("the new process started again"), "{reason}");
        }
    }
}
