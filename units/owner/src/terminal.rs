//! The operator's side of the terminal's words (`hgl-ai thread record`). Each message is a
//! file of the caller's own from before it is sent until the unit has it, so words that are
//! said while the hub is away go with the next call, under their first id and day.

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder, File},
    io::{ErrorKind, Write as _},
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use chrono::{DateTime, Duration, TimeZone, Utc};
use hgl_ai_kit::{
    Check, Hub, HubError, State,
    command::{Done, Usage, WithValue},
    hub::{new_id, relay::RELAY_ENV},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{model::Speaker, schema, store, way::Order};

/// One message of the terminal, as the command has it.
#[derive(Debug, Clone, PartialEq)]
pub struct Words {
    pub of: Speaker,
    /// Without one it is the day on which the command is given, on its machine.
    pub day: Option<String>,
    pub body: String,
    pub left_out: bool,
    pub user: String,
    pub handle: Option<String>,
    pub id: Option<String>,
}

/// One message in its file: the request, with its secrets masked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Waiting {
    id: String,
    body: Value,
}

impl Waiting {
    fn new<Z: TimeZone>(words: Words, now: DateTime<Z>) -> Result<Self> {
        let day = words
            .day
            .unwrap_or_else(|| now.date_naive().format("%Y-%m-%d").to_string());
        let mut body = json!({ "type": "record", "relayed": true, "of": words.of, "day": day,
            "user": words.user, "body": words.body });
        if let Some(handle) = words.handle {
            body["handle"] = json!(handle);
        }
        if words.left_out {
            body["left_out"] = json!(true);
        }
        let waiting = Self {
            id: words.id.unwrap_or_else(new_id),
            body: store::masked(body).map_err(|e| Usage(e.0))?,
        };
        if !waiting.valid() {
            return Err(Usage("record does not match req.owner.answer.v1".into()).into());
        }
        Ok(waiting)
    }

    fn valid(&self) -> bool {
        self.body["type"] == "record" && schema::accepts("req.owner.answer.v1", &self.body)
    }

    fn order(self) -> Order {
        let field = |name: &str| self.body[name].as_str().unwrap_or_default();
        Order {
            kind: "req.owner.answer",
            what: format!("record {} {}", field("of"), field("day")),
            id: Some(self.id),
            body: self.body,
        }
    }
}

/// The messages that are not recorded yet, as far as this machine knows: one file each, in
/// the order of their time.
pub struct Outbox {
    dir: PathBuf,
}

impl Outbox {
    /// `hgl-ai/owner/terminal` of the caller's `$XDG_STATE_HOME`, else of `.local/state` at home.
    pub fn of(env: &BTreeMap<OsString, OsString>) -> Result<Self> {
        let absolute = |name: &str| {
            let path = env.get(OsStr::new(name)).map(PathBuf::from);
            path.filter(|p| p.is_absolute())
        };
        let state = absolute("XDG_STATE_HOME")
            .or_else(|| absolute("HOME").map(|p| p.join(".local/state")))
            .context("neither XDG_STATE_HOME nor HOME names a directory")?;
        Ok(Self::at(state.join("hgl-ai/owner/terminal")))
    }

    pub fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The files, the oldest message first. A file half written has another name.
    fn files(&self) -> Result<Vec<PathBuf>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| self.dir.display().to_string()),
        };
        let mut files = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "json") {
                files.push(path);
            }
        }
        files.sort();
        Ok(files)
    }

    /// Keep `words`, said at `now`, before anything is sent: the id that they go under. No
    /// more than `most` bytes wait in all.
    pub fn keep<Z: TimeZone>(&self, words: Words, now: DateTime<Z>, most: usize) -> Result<String> {
        let at = now.with_timezone(&Utc).format("%Y%m%dT%H%M%S%9fZ");
        let waiting = Waiting::new(words, now.clone())?;
        let bytes = serde_json::to_vec(&waiting)?;
        let there: u64 = self
            .files()?
            .iter()
            .filter_map(|f| Some(f.metadata().ok()?.len()))
            .sum();
        ensure!(
            there as usize + bytes.len() <= most,
            "these words are not kept: {there} bytes wait in {} already, of {most} at most \
             ([owner.tuning] waiting_kib)",
            self.dir.display()
        );
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
            .with_context(|| self.dir.display().to_string())?;
        let path = self.dir.join(format!("{at}-{}.json", waiting.id));
        let part = path.with_extension("part");
        let written = || -> std::io::Result<()> {
            let mut file = File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&part)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&part, &path)
        };
        written()
            .inspect_err(|_| drop(fs::remove_file(&part)))
            .with_context(|| path.display().to_string())?;
        Ok(waiting.id)
    }

    /// Send every message that waits, the oldest first, and forget each that the unit has.
    /// The outcome is that of the message `own`.
    pub async fn send(&self, hub: &dyn Hub, wait: Duration, own: &str) -> Result<Done> {
        let mut outcome = None;
        for path in self.files()? {
            let read = match fs::read(&path) {
                Ok(bytes) => serde_json::from_slice::<Waiting>(&bytes).ok(),
                // Another call has sent it.
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| path.display().to_string()),
            };
            let Some(waiting) = read.filter(Waiting::valid) else {
                tracing::warn!("{} is no message of the terminal", path.display());
                continue;
            };
            let is_own = waiting.id == own;
            let order = waiting.order();
            let (id, reply) = match order.ask(hub, wait).await {
                Ok(asked) => asked,
                Err(e) => {
                    // Not the operator's words, so the operator's next call does not send them.
                    if matches!(e.downcast_ref(), Some(HubError::Denied { .. })) {
                        self.forget(own)?;
                        return Err(e);
                    }
                    return Err(self.waits(e));
                }
            };
            let Some(reply) = reply else {
                return Err(self.waits(anyhow!(
                    "no answer to {id} in {} seconds ([owner.tuning] answer_wait_seconds)",
                    wait.num_seconds()
                )));
            };
            if reply.state != State::Refused {
                remove(&path)?;
            }
            let answered = order.answered(&id, reply).map_err(|e| self.waits(e));
            match answered {
                answered if is_own => outcome = Some(answered),
                Ok(_) => {}
                Err(e) => tracing::warn!("{e:#}"),
            }
        }
        match outcome {
            Some(outcome) => outcome,
            None => Ok(Done::new(
                json!({ "message": own }),
                format!("another call has sent {own}\n"),
            )),
        }
    }

    /// `e`, with what becomes of the words: for a caller, the result's `kept`.
    pub fn waits(&self, e: anyhow::Error) -> anyhow::Error {
        let e = e.context(format!(
            "not recorded yet, kept in {} for the next `hgl-ai thread record`",
            self.dir.display()
        ));
        WithValue::new(e, json!({ "kept": true })).into()
    }

    fn forget(&self, id: &str) -> Result<()> {
        for path in self.files()? {
            let name = path.file_stem().and_then(OsStr::to_str);
            // The time before the id has no `-`.
            if name.and_then(|n| n.split_once('-')).map(|(_, n)| n) == Some(id) {
                remove(&path)?;
            }
        }
        Ok(())
    }

    pub fn check(&self) -> Check {
        let dir = self.dir.display();
        match self.files() {
            Ok(files) if files.is_empty() => {
                Check::ok("terminal", "no words of the terminal wait here")
            }
            Ok(files) => Check::warn(
                "terminal",
                format!(
                    "messages of the terminal that are not recorded yet: {}, in {dir}",
                    files.len()
                ),
                "the next hgl-ai thread record sends them and says why one is refused; nothing waits \
                 for one, so move the file of one that is always refused out of there",
            ),
            Err(e) => Check::warn("terminal", format!("{e:#}"), "make it readable"),
        }
    }
}

fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(e).with_context(|| path.display().to_string())
        }
        _ => Ok(()),
    }
}

/// Refused in a seat's turn: its words are not the terminal's, and none are kept.
pub fn check_caller(env: &BTreeMap<OsString, OsString>) -> Result<()> {
    if env.contains_key(OsStr::new(RELAY_ENV)) {
        bail!("only the operator's session records the terminal's words, and no seat's turn");
    }
    Ok(())
}
