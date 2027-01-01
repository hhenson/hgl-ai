//! A session's files in one: what `export` writes and `import` reads. JSON lines. The
//! first names the session and its place, each further one holds one file by its path.
//! Written new: `kimi export` (2.8.1) makes a ZIP for a bug report, with the logs, and no
//! command of the CLI reads that again.

use super::{MAX_BUNDLE, STATE, id_ok, read, workspace_ok};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs, io,
    ops::Bound,
    os::unix::fs::MetadataExt as _,
    path::{Component, Path, PathBuf},
};

/// The form of the bundle, in its first line.
const FORM: u64 = 1;
/// The record of the session's main agent, from which the CLI goes on.
const WIRE: &str = "agents/main/wire.jsonl";
/// The most files of a session.
const MAX_FILES: usize = 1 << 16;
/// The session's diagnostics: no part of its history.
const LOGS: &str = "logs";

pub(super) struct Bundle {
    /// `<workspace>/<id>`.
    pub place: String,
    files: Vec<(PathBuf, Vec<u8>)>,
}

/// The files of the session in `dir`. What a turn linked there is no part of it.
pub(super) fn pack(dir: &Path, place: &str) -> io::Result<Vec<u8>> {
    let (workspace, id) = place.split_once('/').unwrap_or_default();
    let head = json!({"kimi_session": FORM, "session_id": id, "workspace": workspace});
    let mut out = format!("{head}\n").into_bytes();
    add(dir, Path::new(""), &mut out, &mut 0)?;
    Ok(out)
}

fn add(root: &Path, relative: &Path, out: &mut Vec<u8>, files: &mut usize) -> io::Result<()> {
    let mut entries = fs::read_dir(root.join(relative))?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = relative.join(entry.file_name());
        let meta = entry.path().symlink_metadata()?;
        if meta.is_dir() {
            if path != Path::new(LOGS) {
                add(root, &path, out, files)?;
            }
        } else if meta.is_file() && meta.nlink() == 1 {
            let Some(name) = path.to_str() else {
                continue;
            };
            let bytes = read(&entry.path(), MAX_BUNDLE)?;
            let line = match String::from_utf8(bytes) {
                Ok(text) => json!({"path": name, "text": text}),
                Err(e) => json!({"path": name, "hex": hex(e.as_bytes())}),
            };
            out.extend(format!("{line}\n").bytes());
            *files += 1;
            if out.len() as u64 > MAX_BUNDLE || *files > MAX_FILES {
                return Err(io::Error::other("session too large"));
            }
        }
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let digits: Option<Vec<u32>> = text.chars().map(|c| c.to_digit(16)).collect();
    let digits = digits.filter(|digits| digits.len() % 2 == 0)?;
    digits
        .chunks(2)
        .map(|pair| u8::try_from(pair[0] * 16 + pair[1]).ok())
        .collect()
}

/// A file of the session below its directory, and nothing else.
fn path_ok(path: &Path) -> bool {
    path.components().all(|c| matches!(c, Component::Normal(_))) && !path.as_os_str().is_empty()
}

/// Whether `path` is in `paths`, or one of the two needs a directory where the other is a
/// file. Paths are in the order of their parts, so what is below `path` comes right after.
fn clashes(paths: &BTreeSet<PathBuf>, path: &Path) -> bool {
    path.ancestors().any(|above| paths.contains(above))
        || paths
            .range::<Path, _>((Bound::Excluded(path), Bound::Unbounded))
            .next()
            .is_some_and(|next| next.starts_with(path))
}

pub(super) fn unpack(bytes: &[u8]) -> Result<Bundle, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "the bundle is not UTF-8")?;
    let mut lines = text.lines().filter(|l| !l.trim().is_empty()).map(|line| {
        serde_json::from_str::<Value>(line).map_err(|_| "a line of the bundle is not JSON")
    });
    let head = lines.next().ok_or("the bundle is empty")??;
    if head["kimi_session"] != FORM {
        return Err("the bundle is no session of this adaptor".into());
    }
    let id = head["session_id"].as_str().filter(|id| id_ok(id));
    let id = id.ok_or("the bundle's session id is not an id")?;
    let workspace = head["workspace"].as_str().filter(|w| workspace_ok(w));
    let workspace = workspace.ok_or("the bundle's workspace is not one")?;
    let mut files: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut paths: BTreeSet<PathBuf> = BTreeSet::new();
    for line in lines {
        let line = line?;
        let path = line["path"].as_str().map(PathBuf::from);
        let path = path
            .filter(|path| path_ok(path))
            .ok_or("a path of the bundle is not one of a session")?;
        let data = match (&line["text"], &line["hex"]) {
            (Value::String(text), Value::Null) => Some(text.clone().into_bytes()),
            (Value::Null, Value::String(text)) => unhex(text),
            _ => None,
        };
        let data = data.ok_or("a file of the bundle has no content")?;
        if clashes(&paths, &path) {
            return Err("two files of the bundle have one path".into());
        }
        if files.len() == MAX_FILES {
            return Err("the bundle has too many files".into());
        }
        paths.insert(path.clone());
        files.push((path, data));
    }
    let bundle = Bundle {
        place: format!("{workspace}/{id}"),
        files,
    };
    if !bundle.state().is_some_and(|state| state.is_object()) {
        return Err("the bundle has no metadata of a session".into());
    }
    if bundle.file(WIRE).is_none_or(<[u8]>::is_empty) {
        return Err("the bundle has no record of a session".into());
    }
    Ok(bundle)
}

impl Bundle {
    pub fn id(&self) -> &str {
        self.place.split_once('/').unwrap_or_default().1
    }

    fn file(&self, path: &str) -> Option<&[u8]> {
        let found = self.files.iter().find(|(had, _)| had == Path::new(path));
        found.map(|(_, bytes)| bytes.as_slice())
    }

    fn state(&self) -> Option<Value> {
        serde_json::from_slice(self.file(STATE)?).ok()
    }

    /// Write the session as the new directory `dir`.
    pub fn write_to(&self, dir: &Path) -> io::Result<()> {
        for (path, bytes) in &self.files {
            let path = dir.join(path);
            super::private_dir(path.parent().unwrap())?;
            super::write(&path, bytes)?;
        }
        Ok(())
    }

    /// A new session `id` whose history is the text of this one: what the user and the
    /// assistant said, without reasoning, tools and every other record. In the form in
    /// which the CLI writes the sessions that it imports from other programs
    /// (2.8.1, `packages/migration-legacy`), which it migrates when it reads them.
    pub fn replay(&self, id: &str, now: DateTime<Utc>) -> Result<Self, String> {
        let wire = String::from_utf8_lossy(self.file(WIRE).unwrap_or_default());
        let said = said(&wire);
        if said.is_empty() {
            return Err("the bundle holds no text of a user or an assistant to replay".into());
        }
        let time = now.timestamp_millis();
        let mut records =
            vec![json!({"type": "metadata", "protocol_version": "1.0", "created_at": time})];
        let mut turn = 0;
        for (i, (role, text)) in said.iter().enumerate() {
            let content = json!([{"type": "text", "text": text}]);
            let starts = *role == "user" || i == 0;
            if starts {
                let origin = match *role {
                    "user" => json!({"kind": "user"}),
                    _ => json!({"kind": "system_trigger", "name": "imported_orphan"}),
                };
                let input = if *role == "user" {
                    content.clone()
                } else {
                    json!([])
                };
                records.push(
                    json!({"type": "turn.prompt", "agentId": "main", "input": input,
                                    "origin": origin, "time": time}),
                );
            }
            let message = json!({"role": role, "content": content, "toolCalls": []});
            records.push(json!({"type": "context.append_message", "message": message}));
            if said.get(i + 1).is_none_or(|(next, _)| *next == "user") {
                if *role == "assistant" {
                    records.push(
                        json!({"type": "turn.ended", "agentId": "main", "turnId": turn,
                                        "reason": "completed", "time": time}),
                    );
                }
                turn += 1;
            }
        }
        let old = self.state().unwrap_or_default();
        let asked = said.iter().rev().find(|(role, _)| *role == "user");
        let asked: String = asked
            .map(|(_, text)| text.chars().take(200).collect())
            .unwrap_or_default();
        let mut state = json!({
            "id": id,
            "version": 2,
            "createdAt": time,
            "updatedAt": time,
            "archived": false,
            "title": old["title"].as_str().unwrap_or("Replayed session"),
            "titleKind": "generated",
            "lastPrompt": asked,
            "lastTurnReason": "completed",
            "agents": {"main": {"homedir": "", "type": "main", "parentAgentId": null}},
        });
        if let Some(cwd) = old["cwd"].as_str().or(old["workDir"].as_str()) {
            state["cwd"] = cwd.into();
        }
        let workspace = self.place.split_once('/').unwrap_or_default().0;
        let wire: String = records.iter().map(|record| format!("{record}\n")).collect();
        Ok(Bundle {
            place: format!("{workspace}/{id}"),
            files: vec![
                (STATE.into(), state.to_string().into_bytes()),
                (WIRE.into(), wire.into_bytes()),
            ],
        })
    }
}

/// What the user and the assistant said, by the records of an agent. The CLI writes a
/// user's message as one record, and an assistant's text as the parts of its steps.
fn said(wire: &str) -> Vec<(&'static str, String)> {
    let mut said: Vec<(&'static str, String)> = Vec::new();
    for record in wire
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
    {
        let (role, text) = match record["type"].as_str() {
            Some("context.clear") => {
                said.clear();
                continue;
            }
            Some("context.append_message") => {
                let message = &record["message"];
                // A reminder or a hook's text has the user's role, and another origin.
                let origin = &message["origin"];
                let kind = origin["kind"].as_str().or(origin.as_str());
                let role = match message["role"].as_str() {
                    Some("user") if matches!(kind, None | Some("user")) => "user",
                    Some("assistant") => "assistant",
                    _ => continue,
                };
                (role, text_of(&message["content"]))
            }
            Some("context.append_loop_event") if record["event"]["type"] == "content.part" => {
                ("assistant", text_of(&record["event"]["part"]))
            }
            _ => continue,
        };
        if text.trim().is_empty() {
            continue;
        }
        match said.last_mut() {
            Some((last, before)) if *last == role && role == "assistant" => {
                before.push('\n');
                before.push_str(&text);
            }
            _ => said.push((role, text)),
        }
    }
    said
}

/// The text of a part, or of a list of them: no reasoning and no image.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => {
            let texts: Vec<_> = parts
                .iter()
                .map(text_of)
                .filter(|t| !t.is_empty())
                .collect();
            texts.join("\n")
        }
        part if part["type"] == "text" => part["text"].as_str().unwrap_or_default().into(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_clashes_with_its_own_and_what_is_above_or_below() {
        let paths: BTreeSet<PathBuf> = ["a-b", "a/b/c", "a.b", "d"].map(PathBuf::from).into();
        for path in ["a", "a/b", "a/b/c", "a/b/c/d", "d/e", "a-b/x"] {
            assert!(clashes(&paths, Path::new(path)), "{path}");
        }
        for path in ["a/b/cc", "a/c", "b", "dd", "a-", "a-b.x"] {
            assert!(!clashes(&paths, Path::new(path)), "{path}");
        }
    }

    #[test]
    fn a_bundle_of_too_many_files_is_refused() {
        let mut text =
            json!({"kimi_session": FORM, "session_id": "s", "workspace": "w"}).to_string();
        for i in 0..=MAX_FILES {
            text.push_str(&format!("\n{{\"path\":\"f{i}\",\"text\":\"\"}}"));
        }
        let why = unpack(text.as_bytes()).err().unwrap();
        assert_eq!(why, "the bundle has too many files");
    }
}
