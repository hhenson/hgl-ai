//! The unit's settings: `[owner]` of the host file, read again before each message, each
//! request and each health check, so a change needs no restart. A bad value keeps the last
//! good one of its own key, and the health check names both. After the notifier's
//! `settings.rs`.

use std::{
    ops::RangeInclusive,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};

use hgl_ai_kit::{Check, hub::nats::MAX_MESSAGE_BYTES, settings};
use toml::{Table, Value};

use crate::{find::Bounds, model::Limits, store::ENVELOPE_ROOM};

/// The console's address, for the link to a thread in a task that the deputy files.
const CONSOLE: &str = "console_url";
/// The forge's address, with the owner of its repositories, for the links to issues.
const FORGE: &str = "forge_url";
const FIX: &str = "correct [owner] in the host file, no restart is needed";

/// `[owner.tuning]`, each figure with a default and a range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tuning {
    /// The newest messages that a thread's record keeps.
    pub messages_kept: u32,
    /// The decisions, and the changes, that a thread's record keeps: those written last.
    pub decisions_kept: u32,
    pub changes_kept: u32,
    /// The proposals that a thread's record keeps, and the most that can be open in it.
    pub proposals_kept: u32,
    /// KiB of one text in a record: a message, the context, the question. A release question's
    /// context uses `record_kib` instead.
    pub text_kib: u32,
    /// KiB of a whole record.
    pub record_kib: u32,
    /// KiB of the question, and of the chosen option, that a note quotes.
    pub quote_kib: u32,
    /// Seconds for which a command waits for the unit's answer.
    pub answer_wait_seconds: u32,
    /// KiB of the terminal's words that the operator's machine keeps while they are not
    /// recorded.
    pub waiting_kib: u32,
    /// The rows of one answer to a search, where it names no number, and at most.
    pub find_rows: u32,
    /// The hits of one thread in it.
    pub find_hits: u32,
    /// Characters of a hit's sentence on each side of it.
    pub find_side_chars: u32,
    /// The messages on each side of a place in a thread, as `find_rows`.
    pub find_messages: u32,
    /// Milliseconds of a search from which the health check warns.
    pub find_slow_ms: u32,
    /// The lines of `hgl-ai thread since` at most.
    pub since_lines: u32,
    /// Seconds until the lines of the day are followed again, where the hub ended that, and until the
    /// first read of the threads goes on, where the hub gave no answer.
    pub days_again_seconds: u32,
    /// Seconds for which the unit waits for the reply to an act's request, and until it asks
    /// again.
    pub act_wait_seconds: u32,
    /// Seconds for which a touch of the passkey counts, for a change of `powers`.
    pub touch_seconds: u32,
    /// The last cards of an act that are counted, and that are enough where all were taken.
    pub acts_cards: u32,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            messages_kept: 50,
            decisions_kept: 50,
            changes_kept: 50,
            proposals_kept: 50,
            text_kib: 16,
            record_kib: 256,
            quote_kib: 256,
            answer_wait_seconds: 300,
            waiting_kib: 4096,
            find_rows: 50,
            find_hits: 10,
            find_side_chars: 200,
            find_messages: 20,
            find_slow_ms: 500,
            since_lines: 20,
            days_again_seconds: 30,
            act_wait_seconds: 60,
            touch_seconds: 60,
            acts_cards: 20,
        }
    }
}

struct Key {
    name: &'static str,
    range: RangeInclusive<u32>,
    slot: fn(&mut Tuning) -> &mut u32,
}

const KEYS: [Key; 19] = [
    Key {
        name: "messages_kept",
        range: 1..=500,
        slot: |t| &mut t.messages_kept,
    },
    Key {
        name: "decisions_kept",
        range: 1..=500,
        slot: |t| &mut t.decisions_kept,
    },
    Key {
        name: "changes_kept",
        range: 1..=500,
        slot: |t| &mut t.changes_kept,
    },
    Key {
        name: "proposals_kept",
        range: 1..=500,
        slot: |t| &mut t.proposals_kept,
    },
    Key {
        name: "text_kib",
        // The least is `model::TEXT_MIN`.
        range: 1..=64,
        slot: |t| &mut t.text_kib,
    },
    Key {
        name: "record_kib",
        // An override's record holds the thread twice, and the hub takes 1 MiB.
        range: 64..=384,
        slot: |t| &mut t.record_kib,
    },
    Key {
        name: "quote_kib",
        // The question and the option, and the owner's own words beside them.
        range: 1..=384,
        slot: |t| &mut t.quote_kib,
    },
    Key {
        name: "answer_wait_seconds",
        range: 5..=3600,
        slot: |t| &mut t.answer_wait_seconds,
    },
    Key {
        name: "waiting_kib",
        // One message is up to 1 MiB.
        range: 1024..=65536,
        slot: |t| &mut t.waiting_kib,
    },
    Key {
        name: "find_rows",
        range: 1..=1000,
        slot: |t| &mut t.find_rows,
    },
    Key {
        name: "find_hits",
        range: 1..=100,
        slot: |t| &mut t.find_hits,
    },
    Key {
        name: "find_side_chars",
        range: 1..=2000,
        slot: |t| &mut t.find_side_chars,
    },
    Key {
        name: "find_messages",
        range: 1..=1000,
        slot: |t| &mut t.find_messages,
    },
    Key {
        name: "find_slow_ms",
        range: 1..=60000,
        slot: |t| &mut t.find_slow_ms,
    },
    Key {
        name: "since_lines",
        range: 1..=500,
        slot: |t| &mut t.since_lines,
    },
    Key {
        name: "days_again_seconds",
        range: 1..=3600,
        slot: |t| &mut t.days_again_seconds,
    },
    Key {
        name: "act_wait_seconds",
        range: 5..=3600,
        slot: |t| &mut t.act_wait_seconds,
    },
    Key {
        name: "touch_seconds",
        range: 5..=600,
        slot: |t| &mut t.touch_seconds,
    },
    Key {
        name: "acts_cards",
        range: 1..=500,
        slot: |t| &mut t.acts_cards,
    },
];

impl Tuning {
    /// Take each good value of the table, and the default of each key it leaves out.
    fn apply(&mut self, table: &Table) -> Vec<String> {
        let mut bad = Vec::new();
        for name in table
            .keys()
            .filter(|k| !["hub", "tuning", CONSOLE, FORGE].contains(&k.as_str()))
        {
            bad.push(format!("unknown key {name:?}"));
        }
        let empty = Table::new();
        let table = match table.get("tuning") {
            None => &empty,
            Some(Value::Table(t)) => t,
            Some(_) => {
                bad.push("tuning is not a table".into());
                return bad;
            }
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
        for name in table.keys().filter(|n| !KEYS.iter().any(|k| k.name == *n)) {
            bad.push(format!("unknown key {name:?}"));
        }
        bad
    }

    pub fn limits(&self) -> Limits {
        let kib = |n: u32| (n as usize) << 10;
        Limits {
            messages: self.messages_kept as usize,
            decisions: self.decisions_kept as usize,
            changes: self.changes_kept as usize,
            proposals: self.proposals_kept as usize,
            text: kib(self.text_kib),
            record: kib(self.record_kib),
            quote: kib(self.quote_kib),
            touch: self.touch_seconds.into(),
        }
    }

    pub fn answer_wait(&self) -> chrono::Duration {
        chrono::Duration::seconds(self.answer_wait_seconds.into())
    }

    /// Bytes of the terminal's words that wait on the operator's machine at most.
    pub fn waiting(&self) -> usize {
        (self.waiting_kib as usize) << 10
    }

    /// The bounds of an answer to `req.owner.find`.
    pub fn found(&self) -> Bounds {
        Bounds {
            rows: self.find_rows as usize,
            hits: self.find_hits as usize,
            side: self.find_side_chars as usize,
            around: self.find_messages as usize,
            size: MAX_MESSAGE_BYTES - ENVELOPE_ROOM,
        }
    }

    pub fn slow(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.find_slow_ms.into())
    }

    pub fn days_again(&self) -> chrono::Duration {
        chrono::Duration::seconds(self.days_again_seconds.into())
    }

    pub fn act_wait(&self) -> chrono::Duration {
        chrono::Duration::seconds(self.act_wait_seconds.into())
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

/// The address `key` of `[owner]`, without a trailing slash. As the notifier reads its own.
fn address(table: &Table, key: &str) -> Result<Option<String>, String> {
    let Some(value) = table.get(key) else {
        return Ok(None);
    };
    let url = value.as_str().filter(|s| {
        (s.starts_with("https://") || s.starts_with("http://"))
            && !s.contains(|c: char| c.is_whitespace() || "<>".contains(c))
            // It stands in the parentheses of a link.
            && !(key == FORGE && s.contains(['(', ')']))
    });
    url.map(|s| Some(s.trim_end_matches('/').to_owned()))
        .ok_or_else(|| format!("{key} is not an http(s) address"))
}

/// The settings in force, kept with the file that they come from.
#[derive(Default)]
pub struct Live {
    path: Option<PathBuf>,
    state: Mutex<(Tuning, Vec<String>)>,
    console: Mutex<Option<String>>,
    forge: Mutex<Option<String>>,
}

impl Live {
    pub fn at(path: &Path) -> Self {
        Self {
            path: Some(path.to_owned()),
            ..Self::default()
        }
    }

    /// Without a file: for a test.
    pub fn fixed(tuning: Tuning) -> Self {
        Self {
            state: Mutex::new((tuning, Vec::new())),
            ..Self::default()
        }
    }

    fn state(&self) -> MutexGuard<'_, (Tuning, Vec<String>)> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The console's address, as the last [`Live::refresh`] read it.
    pub fn console(&self) -> Option<String> {
        let url = self.console.lock();
        url.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The forge's address, as the last [`Live::refresh`] read it.
    pub fn forge(&self) -> Option<String> {
        let url = self.forge.lock();
        url.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Read the file again. One that cannot be read whole, such as one half written,
    /// changes nothing.
    pub fn refresh(&self) -> Tuning {
        let read = self
            .path
            .as_ref()
            .map(|path| settings::load_from::<Table>(path, "owner"));
        let mut state = self.state();
        match read {
            None => {}
            Some(Ok(table)) => {
                state.1 = state.0.apply(&table);
                for (key, slot) in [(CONSOLE, &self.console), (FORGE, &self.forge)] {
                    match address(&table, key) {
                        Ok(url) => *slot.lock().unwrap_or_else(PoisonError::into_inner) = url,
                        Err(why) => state.1.push(why),
                    }
                }
            }
            // The parser's error can quote the file, so it is not shown.
            Some(Err(_)) => {
                state.1 = vec!["the host file does not hold a readable [owner]".into()];
            }
        }
        state.0
    }

    /// The values in force, and what the file asks for in vain.
    pub fn check(&self) -> Check {
        let shown = self.refresh().shown();
        match &self.state().1[..] {
            [] => Check::ok("settings", shown),
            bad => Check::warn(
                "settings",
                format!("{}; in force: {shown}", bad.join("; ")),
                FIX,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bad_value_keeps_the_last_good_one_of_its_key() {
        let mut t = Tuning::default();
        let apply = |t: &mut Tuning, text: &str| t.apply(&toml::from_str(text).unwrap());
        assert!(apply(&mut t, "[tuning]\nmessages_kept = 7\ntext_kib = 2").is_empty());
        let bad =
            "other = 1\n[tuning]\nmessages_kept = 0\ntext_kib = 3\nrecord_kib = \"x\"\nmore = 1";
        assert_eq!(
            apply(&mut t, bad),
            [
                "unknown key \"other\"",
                "messages_kept is 0, not an integer from 1 to 500",
                "record_kib is a string, not an integer from 64 to 384",
                "unknown key \"more\"",
            ]
        );
        let want = Tuning {
            messages_kept: 7,
            text_kib: 3,
            ..Tuning::default()
        };
        assert_eq!(t, want);
        for k in &KEYS {
            assert!(k.range.contains((k.slot)(&mut Tuning::default())));
        }
        // Taken out of the file, a value is the default again.
        assert!(apply(&mut t, "").is_empty());
        assert_eq!(t, Tuning::default());
    }

    #[test]
    fn a_file_changed_or_broken_while_the_unit_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.toml");
        let write = |text: &str| std::fs::write(&path, text).unwrap();
        write("[owner.tuning]\nmessages_kept = 40\n[other]\nx = 1");
        let live = Live::at(&path);
        assert_eq!(live.refresh().messages_kept, 40);
        write("[owner.tuning]\nmessages_kept = 41");
        assert_eq!(live.refresh().messages_kept, 41);
        write("[owner]\nconsole_url = \"https://console.example/\"");
        live.refresh();
        let url = Some("https://console.example".to_owned());
        assert_eq!(live.console(), url);
        write("[owner]\nconsole_url = \"console\"\n[owner.tuning]\nmessages_kept = 41");
        assert!(live.check().detail.contains("console_url is not"));
        assert_eq!(live.console(), url);
        assert_eq!(live.forge(), None);
        write("[owner]\nforge_url = \"https://forge.example/team/\"");
        live.refresh();
        let forge = Some("https://forge.example/team".to_owned());
        assert_eq!((live.forge(), live.console()), (forge.clone(), None));
        for bad in [
            "\"forge\"",
            "7",
            "\"https://forge.example/a b\"",
            "\"https://forge.example/(a\"",
        ] {
            write(&format!(
                "[owner]\nforge_url = {bad}\n[owner.tuning]\nmessages_kept = 41"
            ));
            assert!(live.check().detail.contains("forge_url is not"), "{bad}");
            assert_eq!(live.forge(), forge);
        }
        write("[owner\ntoken = \"SECRET\"");
        let check = live.check();
        assert_eq!(check.level, hgl_ai_kit::Level::Warn);
        assert!(check.detail.contains("messages_kept 41 (default 50)"));
        assert!(!check.detail.contains("SECRET"));
    }
}
