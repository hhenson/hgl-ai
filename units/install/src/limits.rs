//! `[limits]` of the file of `install landing` (#3364): how long its commands and its
//! questions to the forge may take, and how large an answer may be. They go with each
//! request to the steps that other users run.
use crate::sys::{RealSystem, System, Within};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Each command that has no limit of its own.
    pub command_seconds: u32,
    /// Each call to the forge.
    pub call_seconds: u32,
    /// Between two looks at the forge: whether it answers, and whether a push still runs.
    pub retry_seconds: u32,
    /// How long the snapshot waits for a lock on the forge's database.
    pub lock_seconds: u32,
    /// The largest answer of the forge or of its database.
    pub answer_mib: u32,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            command_seconds: crate::sys::TIME_LIMIT.as_secs() as u32,
            call_seconds: 30,
            retry_seconds: 1,
            lock_seconds: 30,
            answer_mib: 4,
        }
    }
}

impl Limits {
    fn all(&self) -> [(&'static str, u32); 5] {
        [
            ("command_seconds", self.command_seconds),
            ("call_seconds", self.call_seconds),
            ("retry_seconds", self.retry_seconds),
            ("lock_seconds", self.lock_seconds),
            ("answer_mib", self.answer_mib),
        ]
    }

    /// Those of doctor's own questions to the forge, whose commands have `seconds`.
    pub fn of_doctor(seconds: u32) -> Self {
        Self {
            command_seconds: seconds,
            call_seconds: (seconds / 2).max(1),
            ..Self::default()
        }
    }

    pub fn validate(&self) -> Result<()> {
        for (name, figure) in self.all() {
            ensure!(figure > 0, "limits.{name} must be at least 1");
        }
        Ok(())
    }

    /// The figures in force, for the owner.
    pub fn shown(&self) -> String {
        let all = self.all().map(|(name, figure)| format!("{name} {figure}"));
        format!("[limits] in force: {}", all.join(", "))
    }

    pub fn within<S: System>(&self, system: S) -> Within<'static, S> {
        Within {
            system,
            limit: Duration::from_secs(self.command_seconds.into()),
            setting: "limits.command_seconds",
            expired: None,
        }
    }

    pub fn system(&self) -> Within<'static> {
        self.within(RealSystem)
    }

    /// For a command that ends its call itself, so that its own message is seen.
    pub fn call(&self) -> Duration {
        Duration::from_secs(u64::from(self.call_seconds) * 2)
    }

    pub fn answer(&self) -> u64 {
        u64::from(self.answer_mib) << 20
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_figure_that_the_file_leaves_out_has_its_default_and_none_is_zero() {
        let read = |text: &str| toml::from_str::<Limits>(text).unwrap();
        assert_eq!(read(""), Limits::default());
        let own = read("lock_seconds = 300");
        own.validate().unwrap();
        assert_eq!(
            own.shown(),
            "[limits] in force: command_seconds 60, call_seconds 30, retry_seconds 1, \
             lock_seconds 300, answer_mib 4"
        );
        for (name, _) in own.all() {
            let why = read(&format!("{name} = 0")).validate().unwrap_err();
            assert!(why.to_string().contains(name), "{why}");
        }
        for bad in ["lock_seconds = '5m'", "call_seconds = -1", "calls = 3"] {
            assert!(toml::from_str::<Limits>(bad).is_err(), "{bad}");
        }
        assert_eq!(Limits::of_doctor(60), Limits::default());
    }
}
