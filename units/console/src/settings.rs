//! The unit's settings: `[console]` of the host file. The file is read again at each check
//! of the hub and each health check, so a change needs no restart, but for `port`. A bad
//! value keeps the last good one of its own key, and the health check names both. After
//! the notifier's `settings.rs`.

use std::{
    ops::RangeInclusive,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use hgl_ai_kit::{Check, redact::single_line, settings};
use serde_json::Value as RulesValue;
use toml::{Table, Value};

use crate::signin::{Unguarded, guarded, settings::SignIn};

const FIX: &str = "correct [console] in the host file, no restart is needed";
/// While others can write the host file. What they wrote is still in it once it is closed, and
/// who had it open can go on writing: a mode ends no open file.
pub(crate) const OPEN_FIX: &str = "stop the console; let only root or its login write the \
    directories that lead to the host file; put a copy in the file's place as a new file, with \
    [console.sign_in] read and corrected; look for a strange one in `hgl-ai console passkeys`; \
    then start the console";

/// `[console.tuning]`, each figure with a default and a range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tuning {
    /// Hours for which a task that landed is shown.
    pub landed_hours: u32,
    /// Seconds between two checks that the hub answers, and until a failed read is tried
    /// again.
    pub hub_check_seconds: u32,
    /// Seconds in which the hub answers such a check. Later than that it is lost.
    pub hub_answer_seconds: u32,
    /// Seconds without a change after which the page is told that all is well. It takes
    /// the console for lost after three of them.
    pub beat_seconds: u32,
    /// Document changes kept for readers between updates.
    pub feed_changes: u32,
    /// Concurrent thread reads for filtering answered questions.
    pub question_reads: u32,
    /// Seconds for which unit owner's reply to an answer, a message or a search is awaited.
    pub answer_seconds: u32,
    /// Milliseconds for which the page gathers changes before it draws again.
    pub draw_ms: u32,
    /// Milliseconds that a movement on the page takes. 0: nothing moves.
    pub glide_ms: u32,
    /// Days from now within which a time on another day has its weekday, not its date.
    /// At most 6: a week away the weekday is today's.
    pub weekday_days: u32,
    /// Hours without a word after which a message from the first screen starts a new thread.
    pub quiet_hours: u32,
    /// Minutes for which unit owner may still take a message of the chat, as after a stop. The
    /// page itself is told after `answer_seconds` that no reply has come.
    pub message_minutes: u32,
    /// Minutes that the model of a turn may run, as unit roles has it. No document states that
    /// limit, so the page has it from here, only shows it, and names it as a setting.
    pub turn_minutes: u32,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            landed_hours: 168,
            hub_check_seconds: 5,
            hub_answer_seconds: 5,
            beat_seconds: 10,
            feed_changes: 4096,
            question_reads: 4,
            answer_seconds: 15,
            draw_ms: 1000,
            glide_ms: 300,
            weekday_days: 6,
            quiet_hours: 4,
            message_minutes: 60,
            turn_minutes: 120,
        }
    }
}

struct Key {
    name: &'static str,
    range: RangeInclusive<u32>,
    slot: fn(&mut Tuning) -> &mut u32,
}

const KEYS: [Key; 13] = [
    Key {
        name: "landed_hours",
        range: 1..=720,
        slot: |t| &mut t.landed_hours,
    },
    Key {
        name: "hub_check_seconds",
        range: 1..=300,
        slot: |t| &mut t.hub_check_seconds,
    },
    Key {
        name: "hub_answer_seconds",
        range: 1..=60,
        slot: |t| &mut t.hub_answer_seconds,
    },
    Key {
        name: "beat_seconds",
        range: 1..=300,
        slot: |t| &mut t.beat_seconds,
    },
    Key {
        name: "feed_changes",
        range: 1..=1_000_000,
        slot: |t| &mut t.feed_changes,
    },
    Key {
        name: "question_reads",
        range: 1..=32,
        slot: |t| &mut t.question_reads,
    },
    Key {
        name: "answer_seconds",
        range: 1..=120,
        slot: |t| &mut t.answer_seconds,
    },
    Key {
        name: "draw_ms",
        range: 0..=60_000,
        slot: |t| &mut t.draw_ms,
    },
    Key {
        name: "glide_ms",
        range: 0..=2000,
        slot: |t| &mut t.glide_ms,
    },
    Key {
        name: "weekday_days",
        range: 0..=6,
        slot: |t| &mut t.weekday_days,
    },
    Key {
        name: "quiet_hours",
        range: 1..=168,
        slot: |t| &mut t.quiet_hours,
    },
    Key {
        name: "message_minutes",
        range: 1..=600,
        slot: |t| &mut t.message_minutes,
    },
    Key {
        name: "turn_minutes",
        range: 1..=1440,
        slot: |t| &mut t.turn_minutes,
    },
];

impl Tuning {
    /// Take each good value of the table, and the default of each key it leaves out.
    fn apply(&mut self, table: Option<&Value>, bad: &mut Vec<String>) {
        let empty = Table::new();
        let table = match table {
            None => &empty,
            Some(Value::Table(t)) => t,
            Some(_) => return bad.push("tuning is not a table".into()),
        };
        for Key { name, range, slot } in &KEYS {
            let given = match table.get(*name) {
                None => {
                    *slot(self) = *slot(&mut Self::default());
                    continue;
                }
                Some(Value::Integer(n)) => {
                    if let Some(n) = u32::try_from(*n).ok().filter(|n| range.contains(n)) {
                        *slot(self) = n;
                        continue;
                    }
                    n.to_string()
                }
                Some(other) => format!("a {}", other.type_str()),
            };
            bad.push(format!(
                "{name} is {given}, not an integer from {} to {}",
                range.start(),
                range.end()
            ));
        }
        unknown(table, |name| KEYS.iter().any(|k| k.name == name), bad);
    }

    pub fn hub_check(&self) -> Duration {
        Duration::from_secs(self.hub_check_seconds.into())
    }

    pub fn hub_answer(&self) -> Duration {
        Duration::from_secs(self.hub_answer_seconds.into())
    }

    pub fn beat(&self) -> Duration {
        Duration::from_secs(self.beat_seconds.into())
    }

    pub fn answer(&self) -> Duration {
        Duration::from_secs(self.answer_seconds.into())
    }

    pub fn message(&self) -> Duration {
        Duration::from_secs(u64::from(self.message_minutes) * 60)
    }

    fn shown(mut self) -> String {
        let mut default = Self::default();
        KEYS.iter()
            .map(|k| {
                let (now, default) = (*(k.slot)(&mut self), *(k.slot)(&mut default));
                format!("{} {now} (default {default})", k.name)
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

pub(crate) fn unknown(table: &Table, known: impl Fn(&str) -> bool, bad: &mut Vec<String>) {
    for name in table.keys().filter(|name| !known(name)) {
        bad.push(format!("unknown key {}", single_line(name, 64)));
    }
}

/// The values in force.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    /// The page's port on loopback, read at the start alone. 0: the host chooses it.
    /// Which one is free is the host's to know, so it has no default.
    pub port: Option<u16>,
    /// The page's origin, where a TLS proxy gives it another name than the loopback one.
    pub url: Option<String>,
    /// Where an issue is read, with `{repo}` and `{n}`.
    pub issue_url: Option<String>,
    /// Where a pull request is read, with `{repo}` and `{n}`.
    pub pr_url: Option<String>,
    pub tuning: Tuning,
    /// Who may sign in, and how.
    pub sign_in: SignIn,
}

/// Limits with no host-file setting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub first_days: u32,
    pub reads: usize,
    pub kept: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            first_days: 8,
            reads: 16,
            kept: 20_000,
        }
    }
}

pub(crate) const RULES: &str = "doc.rules.rules";

fn number(table: &RulesValue, key: &str) -> Option<u32> {
    table[key].as_u64().and_then(|n| n.try_into().ok())
}

fn link(name: &str, v: &Value, holds: &[&str]) -> Result<String, String> {
    v.as_str()
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
        .filter(|s| holds.iter().all(|part| s.contains(part)))
        .map(|s| s.trim_end_matches('/').to_owned())
        .ok_or_else(|| {
            let holds: String = holds.iter().map(|part| format!(" with {part}")).collect();
            format!("{name} is not an http(s) address{holds}")
        })
}

impl Settings {
    /// `open`: why who may sign in is not taken from this file. The last good list stays,
    /// and nobody is let in meanwhile (`Auth::files`).
    fn apply(&mut self, table: &Table, open: Option<String>) -> Vec<String> {
        let mut bad = Vec::new();
        match table.get("port") {
            None => {
                self.port = None;
                bad.push("port is not set".into());
            }
            Some(v) => match v.as_integer().and_then(|n| u16::try_from(n).ok()) {
                Some(port) => self.port = Some(port),
                None => bad.push("port is not an integer from 0 to 65535".into()),
            },
        }
        for (name, holds, slot) in [
            ("url", &[][..], &mut self.url),
            ("issue_url", &["{repo}", "{n}"][..], &mut self.issue_url),
            ("pr_url", &["{repo}", "{n}"][..], &mut self.pr_url),
        ] {
            match table.get(name).map(|v| link(name, v, holds)) {
                None => *slot = None,
                Some(Ok(url)) => *slot = Some(url),
                Some(Err(why)) => bad.push(why),
            }
        }
        self.tuning.apply(table.get("tuning"), &mut bad);
        match open {
            None => self.sign_in.apply(table.get("sign_in"), &mut bad),
            Some(why) => bad.push(format!("sign_in is not read: {}", single_line(&why, 300))),
        }
        let known = [
            "hub",
            "port",
            "url",
            "issue_url",
            "pr_url",
            "tuning",
            "sign_in",
        ];
        unknown(table, |name| known.contains(&name), &mut bad);
        bad
    }

    fn shown(&self, limits: Limits) -> String {
        let url = |v: &Option<String>| v.clone().unwrap_or_else(|| "none".into());
        format!(
            "port {}, url {}, issue_url {}, pr_url {}, {}, {}, first_days {} (default 8), reads {} (default 16), kept {} (default 20000)",
            self.port.map_or("none".into(), |port| port.to_string()),
            url(&self.url),
            url(&self.issue_url),
            url(&self.pr_url),
            self.tuning.shown(),
            self.sign_in.shown(),
            limits.first_days,
            limits.reads,
            limits.kept,
        )
    }
}

/// The settings in force, kept with the file that they come from.
#[derive(Default)]
pub struct Live {
    path: Option<PathBuf>,
    /// Where the look at who can change the file begins: the root, but for a test.
    top: PathBuf,
    state: Mutex<InForce>,
}

#[derive(Default)]
struct InForce {
    settings: Settings,
    rules: RulesValue,
    bad: Vec<String>,
    /// Others can write the file.
    open: bool,
}

impl InForce {
    fn effective(&self) -> Settings {
        let mut settings = self.settings.clone();
        let fields = &crate::schema::of("doc.rules.v2")["properties"]["console"]["properties"];
        for key in &KEYS {
            if fields.get(key.name).is_some()
                && let Some(value) = number(&self.rules, key.name)
            {
                *(key.slot)(&mut settings.tuning) = value;
            }
        }
        settings
            .sign_in
            .figures
            .override_with(&self.rules["sign_in"]["figures"]);
        settings
    }

    fn limits(&self) -> Limits {
        let mut limits = Limits::default();
        if let Some(value) = number(&self.rules, "first_days") {
            limits.first_days = value;
        }
        if let Some(value) = number(&self.rules, "reads") {
            limits.reads = value as usize;
        }
        if let Some(value) = number(&self.rules, "kept") {
            limits.kept = value as usize;
        }
        limits
    }
}

impl Live {
    /// Each directory on the way to the file counts, from the root on.
    pub fn at(path: PathBuf) -> Self {
        Self::below(Path::new("/"), path)
    }

    /// For a test alone, whose temporary directory can lie below one that others can write:
    /// what is above `top`, a path without links, is not judged.
    #[doc(hidden)]
    pub fn below(top: &Path, path: PathBuf) -> Self {
        let live = Self {
            path: Some(path),
            top: top.to_owned(),
            state: Mutex::default(),
        };
        live.refresh();
        live
    }

    /// Without a file: for a test.
    pub fn fixed(settings: Settings) -> Self {
        let state = InForce {
            settings,
            ..InForce::default()
        };
        Self {
            state: Mutex::new(state),
            ..Self::default()
        }
    }

    fn state(&self) -> MutexGuard<'_, InForce> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether nobody else can change the host file. A test without one has nothing to guard.
    pub(crate) fn guarded(&self) -> Result<(), Unguarded> {
        (self.path.as_ref()).map_or(Ok(()), |path| guarded(&self.top, path))
    }

    /// Take the console section of an already checked rules revision.
    pub(crate) fn set_rules(&self, console: RulesValue) -> (Settings, Limits) {
        let mut state = self.state();
        state.rules = console;
        (state.effective(), state.limits())
    }

    pub(crate) fn limits(&self) -> Limits {
        self.state().limits()
    }

    /// The values in force, with rules overriding the local figures.
    pub fn now(&self) -> Settings {
        self.state().effective()
    }

    /// Read the file again. One that cannot be read whole, such as one half written,
    /// changes nothing.
    pub fn refresh(&self) -> Settings {
        // Looked at first: a file that is closed between the two is not taken yet.
        let read = self.path.as_ref().map(|path| {
            let unguarded = self.guarded().err();
            settings::load_from::<Table>(path, "console").map(|table| (table, unguarded))
        });
        let mut state = self.state();
        match read {
            None => {}
            Some(Ok((table, unguarded))) => {
                state.open = unguarded.as_ref().is_some_and(|e| e.open);
                state.bad = (state.settings).apply(&table, unguarded.map(|e| e.to_string()));
            }
            // The parser's error can quote the file, so it is not shown.
            Some(Err(_)) => {
                state.open = false;
                state.bad = vec!["the host file does not hold a readable [console]".into()];
            }
        }
        state.effective()
    }

    /// The values in force, and what the file asks for in vain.
    pub fn check(&self) -> Check {
        self.refresh();
        let state = self.state();
        let shown = state.effective().shown(state.limits());
        match &state.bad[..] {
            [] => Check::ok("settings", shown),
            bad => Check::warn(
                "settings",
                format!("{}; in force: {shown}", bad.join("; ")),
                if state.open { OPEN_FIX } else { FIX },
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> Table {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn a_bad_value_keeps_the_last_good_one_of_its_key() {
        let mut s = Settings::default();
        let bad = s.apply(
            &table(
                "port = 9000\nissue_url = 'https://f.example/{repo}/issues/{n}'\n\
             [tuning]\nlanded_hours = 48\nbeat_seconds = 3\nfeed_changes = 2\nquestion_reads = 3",
            ),
            None,
        );
        assert_eq!(bad, Vec::<String>::new());
        let good = s.clone();
        assert_eq!(good.tuning.feed_changes, 2);
        assert_eq!(good.tuning.question_reads, 3);
        assert_eq!(
            (good.tuning.landed_hours, good.tuning.beat_seconds),
            (48, 3)
        );

        let bad = s.apply(
            &table(
                "port = 90000\nissue_url = 'https://f.example/issues'\nlisten = 1\n\
             [tuning]\nlanded_hours = 0\nbeat_seconds = 'x'\nfeed_changes = 0\nquestion_reads = 0",
            ),
            None,
        );
        assert_eq!(s, good);
        assert_eq!(bad.len(), 7, "{bad:?}");
        assert_eq!(bad[2], "landed_hours is 0, not an integer from 1 to 720");

        // A key that is gone has its default again.
        assert_eq!(s.apply(&Table::new(), None), ["port is not set"]);
        assert_eq!(s, Settings::default());
    }

    #[cfg(unix)]
    #[test]
    fn the_console_judges_each_directory_above_the_host_file_too() {
        use std::{fs, os::unix::fs::PermissionsExt as _};
        let (open, own) = crate::signin::below_open();
        let file = own.join("host.toml");
        fs::write(&file, "[console]\nport = 0\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        Live::below(&own, file.clone()).guarded().unwrap();

        let live = Live::at(file);
        let e = live.guarded().unwrap_err();
        assert!(e.open, "{e}");
        // It names the first such directory from the root on: this one, or one above it.
        let open = open.path().canonicalize().unwrap();
        let named = |dir: &Path| e.to_string().starts_with(&format!("{}: ", dir.display()));
        assert!(open.ancestors().any(named), "{e}");
        assert!(live.check().detail.contains("sign_in is not read"));
    }

    #[test]
    fn the_values_in_force_are_shown_with_their_defaults() {
        let live = Live::fixed(Settings {
            tuning: Tuning {
                landed_hours: 48,
                ..Tuning::default()
            },
            ..Settings::default()
        });
        let shown = live.check().detail;
        assert!(shown.contains("landed_hours 48 (default 168)"), "{shown}");
    }
}
