//! Work that was not run: a gate that the lander refused so, and a worker's
//! own build or test run. No result comes, and no event says so again, so the
//! coordinator asks once more by itself, after a wait that doubles and a
//! number of times. Then the controller is told once.
use crate::{Rules, Tuning, again};
use hgl_ai_kit::{Check, Hub, Time, settings::parse_duration};

/// No wait grows past a year, so that its end is always a time.
const LONGEST: u64 = 31_536_000;

/// How often, and after what wait, such work is asked for again.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// Seconds before the first new try. Each later one waits twice as long.
    wait: u64,
    pub tries: usize,
}

impl Limits {
    pub fn new(rules: &Rules, tuning: &Tuning) -> Self {
        let stall = &rules.stall_limits;
        let wait = stall.not_run_wait.as_deref();
        Self {
            wait: wait
                .and_then(parse_duration)
                .map_or(tuning.not_run_wait_seconds as u64, |wait| wait.as_secs()),
            tries: stall.not_run_tries.unwrap_or(tuning.not_run_tries),
        }
    }

    /// When work that was asked for again this often is due once more, if it is.
    pub fn due(&self, now: Time, done: usize) -> Option<Time> {
        let doubled = u32::try_from(done).ok().and_then(|n| 2u64.checked_pow(n));
        let wait = self.wait.saturating_mul(doubled.unwrap_or(u64::MAX));
        let wait = chrono::Duration::seconds(wait.min(LONGEST) as i64);
        (done < self.tries).then(|| now + wait)
    }

    /// What `why` shows of the wait.
    pub fn waits(&self, what: &str, due: Time, done: usize) -> String {
        format!(
            "nothing runs: {what}; it is asked for again at {}, try {} of {}",
            due.format("%FT%TZ"),
            done + 1,
            self.tries
        )
    }
}

/// The figures in force, and the tasks for which nothing runs. The wait ends
/// by itself, so it is no failure.
pub(crate) async fn check(hub: &dyn Hub, rules: Option<&Rules>, tuning: &Tuning) -> Check {
    const NAME: &str = "not-run";
    let Some(rules) = rules else {
        return Check::warn(NAME, "no readable rules", "check doc.rules.rules");
    };
    let Limits { wait, tries } = Limits::new(rules, tuning);
    let figures =
        format!("asked again after {wait} s, then twice as long each time, {tries} tries");
    match again::unrun(hub).await {
        Ok(tasks) if tasks.is_empty() => Check::ok(NAME, figures),
        Ok(tasks) => Check::ok(
            NAME,
            format!("{figures}; nothing runs for {}", tasks.join(", ")),
        ),
        Err(_) => Check::warn(
            NAME,
            "the lists of what is asked again cannot be read",
            "check the hub and the coordinator's documents",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn limits(wait: Option<&str>, tries: usize) -> Limits {
        let stall = wait.map_or(json!({}), |w| json!({"not_run_wait":w}));
        let rules = serde_json::from_value(json!({"stall_limits":stall})).unwrap();
        let tuning = Tuning {
            not_run_tries: tries,
            ..Tuning::default()
        };
        Limits::new(&rules, &tuning)
    }

    #[test]
    fn each_try_waits_twice_as_long_and_the_last_has_no_next() {
        let now: Time = "2026-12-23T12:00:00Z".parse().unwrap();
        let waits = |l: Limits| {
            let each = (0..).map_while(|done| l.due(now, done));
            each.map(|at| (at - now).num_seconds()).collect::<Vec<_>>()
        };
        assert_eq!(waits(limits(None, 3)), [60, 120, 240]);
        assert_eq!(waits(limits(Some("5m"), 2)), [300, 600]);
        assert!(waits(limits(None, 0)).is_empty());
        // The rules unit refuses such a value. It is not read as no wait.
        assert_eq!(waits(limits(Some("soon"), 1)), [60]);
        let long = waits(limits(Some("9999999999999d"), 100));
        assert_eq!((long.len(), long[99]), (100, LONGEST as i64));
    }

    #[test]
    fn the_wait_of_the_rules_goes_before_the_host_files() {
        let tuning = Tuning {
            not_run_wait_seconds: 7,
            ..Tuning::default()
        };
        let wait = |stall| {
            let rules = serde_json::from_value(json!({"stall_limits":stall})).unwrap();
            Limits::new(&rules, &tuning).wait
        };
        assert_eq!(wait(json!({"not_run_wait":"5m"})), 300);
        assert_eq!(wait(json!({})), 7);
    }

    #[test]
    fn the_tries_of_the_rules_go_before_the_host_files() {
        let tuning = Tuning {
            not_run_tries: 4,
            ..Tuning::default()
        };
        let tries = |stall| {
            let rules = serde_json::from_value(json!({"stall_limits":stall})).unwrap();
            Limits::new(&rules, &tuning).tries
        };
        assert_eq!(tries(json!({"not_run_tries":5})), 5);
        assert_eq!(tries(json!({"not_run_tries":0})), 0);
        assert_eq!(tries(json!({})), 4);
    }
}
