//! Plays every other unit from the contract examples. It gives a unit the `ok` and `bad`
//! examples of what it consumes, and checks all that the unit publishes against the
//! schemas of what it provides.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::clock::utc_stamp;
use crate::hub::memory::MemoryHub;
use crate::hub::{Hub, Message, Place};
use crate::testing::schema::Schemas;
use crate::{Clock, ScriptedClock, Time};

/// The identity the player sends as. The hub accepts an override from it alone.
pub const OPERATOR: &str = "operator";

/// The field that the player adds to an `ok` example: one a reader does not know.
pub const UNKNOWN: &str = "x-kit-unknown";

/// `units/<unit>/unit.toml` (`contracts/common/file.unit.v1`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct UnitToml {
    pub name: String,
    #[serde(default)]
    pub job: String,
    #[serde(default)]
    pub platforms: Vec<String>,
    #[serde(default)]
    pub provides: Vec<String>,
    #[serde(default)]
    pub consumes: Vec<String>,
    #[serde(default)]
    pub commands: Vec<String>,
}

impl UnitToml {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// One example: its file and its value.
#[derive(Debug, Clone)]
pub struct Example {
    pub file: PathBuf,
    pub value: Value,
}

/// Every contract under the `contracts/` directories given, by id.
pub struct Contracts {
    roots: Vec<PathBuf>,
    ids: BTreeMap<String, PathBuf>,
    pub schemas: Schemas,
}

impl Contracts {
    /// Every `<id>.schema.json` under `roots`. An id is in one place only.
    pub fn open(roots: &[PathBuf]) -> Result<Self, String> {
        let mut ids = BTreeMap::new();
        let mut dirs = roots.to_vec();
        while let Some(dir) = dirs.pop() {
            let entries = std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            for entry in entries {
                let path = entry.map_err(|e| e.to_string())?.path();
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default();
                if path.is_dir() {
                    dirs.push(path.clone());
                } else if let Some(id) = name.strip_suffix(".schema.json")
                    && let Some(first) = ids.insert(id.to_owned(), path.clone())
                {
                    return Err(format!(
                        "{id} is in {} and {}",
                        first.display(),
                        path.display()
                    ));
                }
            }
        }
        Ok(Self {
            roots: roots.to_vec(),
            ids,
            schemas: Schemas::new(roots),
        })
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.ids.keys().map(String::as_str)
    }

    pub fn schema(&self, id: &str) -> Option<&Path> {
        self.ids.get(id).map(PathBuf::as_path)
    }

    /// `<id>.examples/ok` and `<id>.examples/bad`, each in the order of its file names.
    pub fn examples(&self, id: &str) -> Result<(Vec<Example>, Vec<Example>), String> {
        let schema = self.schema(id).ok_or_else(|| format!("no contract {id}"))?;
        let dir = schema.with_file_name(format!("{id}.examples"));
        let read = |kind: &str| -> Result<Vec<Example>, String> {
            let d = dir.join(kind);
            let Ok(entries) = std::fs::read_dir(&d) else {
                return Ok(Vec::new());
            };
            let mut files: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "json"))
                .collect();
            files.sort();
            files
                .into_iter()
                .map(|file| {
                    let text = std::fs::read_to_string(&file)
                        .map_err(|e| format!("{}: {e}", file.display()))?;
                    let value = serde_json::from_str(&text)
                        .map_err(|e| format!("{}: {e}", file.display()))?;
                    Ok(Example { file, value })
                })
                .collect()
        };
        Ok((read("ok")?, read("bad")?))
    }

    /// Check one value as an example of `id`: a message's envelope against
    /// `envelope.v1` and its body against the schema; anything else whole.
    pub fn check(&mut self, id: &str, v: &Value) -> Vec<String> {
        let Some(schema) = self.schema(id).map(Path::to_owned) else {
            return vec![format!("no contract {id}")];
        };
        if !is_message(id, v) {
            return self.schemas.validate(&schema, v);
        }
        let (Some(env), Some(body)) = (v.get("env"), v.get("body")) else {
            return vec![format!(
                "a message of {id} is {{\"env\": ..., \"body\": ...}}"
            )];
        };
        let mut errors = match self.schema("envelope.v1").map(Path::to_owned) {
            Some(e) => self.schemas.validate(&e, env),
            None => vec!["no contract envelope.v1".to_owned()],
        };
        errors.extend(
            self.schemas
                .validate(&schema, body)
                .into_iter()
                .map(|e| format!("body{e}")),
        );
        errors
    }
}

/// A message on the hub is `{"env": ..., "body": ...}`; its schema describes `body`.
fn is_message(id: &str, v: &Value) -> bool {
    ["evt.", "req.", "note."].iter().any(|p| id.starts_with(p))
        || (id != "envelope.v1" && v.get("env").is_some() && v.get("body").is_some())
}

/// The contract of a message that `unit` published, by its kind and version. The kit's
/// own are the common shapes.
pub fn contract_of(unit: &str, kind: &str, v: u32) -> String {
    match kind.strip_prefix(&format!("evt.{unit}.")) {
        Some("up") => format!("up.v{v}"),
        Some("override") => format!("override-record.v{v}"),
        _ => format!("{kind}.v{v}"),
    }
}

/// The contract of a document that `unit` wrote, from those it provides.
pub fn doc_contract_of(unit: &UnitToml, name: &str) -> Option<String> {
    let own = format!("doc.{}.", unit.name);
    match name.strip_prefix(&own)?.split('.').next()? {
        "aside" => return Some("aside.v1".into()),
        "override" => return Some("override-record.v1".into()),
        _ => {}
    }
    unit.provides
        .iter()
        .filter(|id| id.starts_with("doc."))
        .filter_map(|id| Some((id, id.rsplit_once(".v")?.0)))
        // `doc.rules.v1` names every key of the unit, `doc.tester.run.v1` those of a run.
        .filter(|(_, stem)| name == *stem || name.starts_with(&format!("{stem}.")))
        .max_by_key(|(_, stem)| stem.len())
        .map(|(id, _)| id.clone())
}

/// The hub in memory with the contracts at hand.
pub struct Player {
    pub hub: MemoryHub,
    pub clock: ScriptedClock,
    pub contracts: Contracts,
    /// The seat a note is given to.
    pub seat: String,
    given: u64,
}

impl Player {
    pub fn new(contracts: &[PathBuf]) -> Result<Self, String> {
        let (hub, clock) = MemoryHub::scripted();
        hub.only("req.*.override", &[OPERATOR]);
        Ok(Self {
            hub,
            clock,
            contracts: Contracts::open(contracts)?,
            seat: "seat".into(),
            given: 0,
        })
    }

    pub fn connect(&self, identity: &str) -> Arc<dyn Hub> {
        Arc::new(self.hub.connect(identity))
    }

    fn until(&self) -> Time {
        self.clock.now() + chrono::Duration::hours(1)
    }

    /// Give one example message to whoever reads its subject. It gets a fresh id; a
    /// request gets an `until` ahead of the clock and a reply to the player. With
    /// `unknown`, the envelope and the body gain a field the reader does not know.
    /// Returns the id and the place.
    pub fn give(&mut self, example: &Value, unknown: bool) -> Result<(String, Place), String> {
        self.given += 1;
        let mut v = example.clone();
        let id = format!("played-{}", self.given);
        let env = v
            .get_mut("env")
            .and_then(Value::as_object_mut)
            .ok_or("an example message has an env")?;
        let kind = env
            .get("kind")
            .and_then(Value::as_str)
            .ok_or("an example's env has a kind")?
            .to_owned();
        env.insert("id".into(), id.clone().into());
        let subject = match kind.split('.').next() {
            Some("note") => {
                env.insert("to".into(), self.seat.clone().into());
                format!("note.{}", self.seat)
            }
            Some("req") => {
                env.insert("until".into(), utc_stamp(self.until()).into());
                env.insert("reply".into(), format!("_INBOX.{OPERATOR}.{id}").into());
                kind.clone()
            }
            Some("evt") => kind.clone(),
            _ => return Err(format!("{kind} is not given on the hub")),
        };
        if unknown {
            env.insert(UNKNOWN.into(), json!({ "later": true }));
            if let Some(body) = v.get_mut("body").and_then(Value::as_object_mut) {
                body.insert(UNKNOWN.into(), json!(1));
            }
        }
        let bytes = serde_json::to_vec(&v).map_err(|e| e.to_string())?;
        Ok((id, self.hub.inject(&subject, bytes)))
    }

    /// Ask `unit` a request in the operator's name: `req.<unit>.<name>` with `body`.
    pub fn ask(&mut self, unit: &str, name: &str, body: Value) -> Result<String, String> {
        let example = json!({
            "env": {
                "id": "", "kind": format!("req.{unit}.{name}"), "v": 1,
                "time": utc_stamp(self.clock.now()), "sender": OPERATOR,
            },
            "body": body,
        });
        self.give(&example, false).map(|(id, _)| id)
    }

    /// The reply to the request `id`, if one was sent.
    pub fn reply(&self, id: &str) -> Option<Message> {
        self.hub
            .replies()
            .into_iter()
            .find(|(_, m)| m.body.get("id").and_then(Value::as_str) == Some(id))
            .map(|(_, m)| m)
    }

    /// Check all that `unit` published, sent, answered and wrote against the contracts.
    /// Each finding names what and why.
    pub fn check_published(&mut self, unit: &UnitToml) -> Vec<String> {
        let mut findings = Vec::new();
        let named = |id: &String| unit.provides.contains(id) || unit.consumes.contains(id);
        let stored = self.hub.stored();
        let requests: BTreeMap<String, String> = stored
            .iter()
            .filter(|s| s.subject.starts_with("req."))
            .filter_map(|s| s.decode().ok())
            .map(|m| (m.env.id, m.env.kind))
            .collect();
        for s in &stored {
            let Ok(m) = s.decode() else { continue };
            if m.env.sender != unit.name {
                continue;
            }
            let id = contract_of(&unit.name, &m.env.kind, m.env.v);
            let common = id.starts_with("up.") || id.starts_with("override-record.");
            let listed = match m.env.kind.split('.').next() {
                Some("req") => named(&id),
                _ => unit.provides.contains(&id),
            };
            if !common && !listed {
                findings.push(format!(
                    "{} publishes {id}, which unit.toml does not name",
                    unit.name
                ));
            }
            self.check_into(&id, &m, &mut findings);
        }
        for (_, m) in self.hub.replies() {
            if m.env.sender != unit.name {
                continue;
            }
            self.check_into("reply.v1", &m, &mut findings);
            let asked = m
                .body
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| requests.get(id));
            let value = m.body.get("value");
            let shape = match asked.map(|k| k.rsplit('.').next().unwrap_or_default()) {
                Some("health") => Some("health.v1"),
                Some("override") => Some("override-record.v1"),
                _ => None,
            };
            if let (Some(shape), Some(value)) = (shape, value) {
                for e in self.contracts.check(shape, value) {
                    findings.push(format!(
                        "{}'s reply to {}: {shape}: {e}",
                        unit.name, m.body["id"]
                    ));
                }
            }
        }
        for w in self.hub.writes() {
            if w.writer != unit.name {
                continue;
            }
            match doc_contract_of(unit, &w.name) {
                Some(id) => {
                    for e in self.contracts.check(&id, &w.value) {
                        findings.push(format!("{} at {}: {id}: {e}", w.name, w.revision));
                    }
                }
                None => findings.push(format!(
                    "{} writes {}, which no contract it provides names",
                    unit.name, w.name
                )),
            }
        }
        findings
    }

    fn check_into(&mut self, id: &str, m: &Message, findings: &mut Vec<String>) {
        for e in self.contracts.check(id, &m.to_json()) {
            findings.push(format!("{} {} ({id}): {e}", m.env.kind, m.env.id));
        }
    }
}
