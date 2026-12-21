//! The last turn of a worker on its task, started by the coordinator's
//! `landed` or `closed` note (#2655; workflow 13). It runs no model and
//! starts no checkout. It sends what the handoff record holds for each
//! context layer to the architect seat and has tree remove the task's place.
use crate::{
    Env,
    job::{id, matches, turn_id},
    redact::single_line,
};
use anyhow::{Result, ensure};
use serde_json::{Value, json};

const CLOSING: [&str; 2] = ["note.landed", "note.closed"];
/// The context layers, in the order a session reads them (page 2).
const LAYERS: [&str; 3] = ["core", "project", "role"];

pub struct Closing {
    turn_id: String,
    role: String,
    repo: String,
    issue: u64,
    host: String,
    handoff: Option<Value>,
    unpaid: bool,
}

/// Whether the request carries a closing note. Such a request is this
/// module's alone: a closing note never reaches a model's turn.
pub fn is_closing(v: &Value) -> bool {
    v["notes"]
        .as_array()
        .is_some_and(|a| a.iter().any(|i| closing_kind(&i["note"])))
}

fn closing_kind(note: &Value) -> bool {
    note["env"]["kind"]
        .as_str()
        .is_some_and(|k| CLOSING.contains(&k))
}

fn text(v: &Value, pattern: &str) -> bool {
    v.as_str().is_some_and(|s| matches(s, pattern))
}

impl Closing {
    pub fn parse(v: &Value) -> Result<Self> {
        let seat = &v["seat"];
        let target = &v["target"];
        let role = v["role"].as_str().unwrap_or_default();
        let worker = seat["role"].as_str().unwrap_or_default();
        let repo = seat["repo"].as_str().unwrap_or_default();
        let issue = seat["issue"].as_u64().unwrap_or_default();
        // A control seat's closing turn runs its model; that is not this turn.
        ensure!(
            seat["kind"] == "worker"
                && seat.get("name").is_none()
                && ((role == "implementor" && worker == "impl")
                    || (role == "reviewer"
                        && matches(worker, r"^review(-[a-z][a-z0-9-]{0,30})?$"))
                    || (role == "pin-updater" && worker == "pin"))
                && target["kind"] == "tree"
                && target.get("tree").is_none()
                && target["repo"] == seat["repo"]
                && target["issue"] == seat["issue"]
                && matches(repo, r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}$")
                && issue > 0,
            "expected the worker's own task tree"
        );
        let b = &v["binding"];
        let fits = if role == "pin-updater" {
            // A pin worker's binding names a host alone (review 11006, 6).
            ["account", "model", "session", "runtime", "family", "level"]
                .iter()
                .all(|k| b.get(*k).is_none())
        } else {
            text(&b["account"], r"^[a-z0-9][a-z0-9_-]{0,31}$")
                && text(&b["family"], r"^[a-z][a-z0-9-]{0,22}$")
                && matches!(
                    b["runtime"].as_str(),
                    Some("claude" | "codex" | "agy" | "kimi")
                )
                && b["model"]
                    .as_str()
                    .is_some_and(|m| (1..=128).contains(&m.chars().count()))
        };
        ensure!(
            v["turn_id"].as_str().is_some_and(turn_id)
                && b["number"].as_u64().is_some_and(|n| n > 0)
                && text(&b["host"], r"^[a-z0-9][a-z0-9-]{0,31}$")
                && fits,
            "invalid turn id or binding"
        );
        ensure!(
            ["probe", "override", "topic", "set_trees", "create"]
                .iter()
                .all(|k| v[*k].is_null()),
            "expected a closing turn"
        );
        let notes = v["notes"].as_array().map(Vec::as_slice).unwrap_or_default();
        ensure!(notes.len() == 1, "deliver a closing note alone");
        let item = &notes[0];
        let (env, body) = (&item["note"]["env"], &item["note"]["body"]);
        let about = &env["about"];
        // The task is named by its parts. A landing's PR number is its own.
        ensure!(
            item["seq"].as_u64().is_some_and(|n| n > 0)
                && item["delivery"].as_u64().is_some_and(|n| n > 0)
                && env["id"].as_str().is_some_and(id)
                && env["v"] == 1
                && env["sender"] == "coordinator"
                && about["repo"] == repo
                && about["issue"] == issue
                && about
                    .get("pr")
                    .is_none_or(|p| p.as_u64().is_some_and(|n| n > 0))
                && body["text"].as_str().is_some_and(|s| !s.is_empty())
                && (env["kind"] == "note.closed"
                    || (body.get("base").is_none_or(|b| text(b, "^[0-9a-f]{40}$"))
                        && body
                            .get("branch")
                            .is_none_or(|b| b.as_str().is_some_and(|s| !s.is_empty())))),
            "bad or foreign closing note"
        );
        let handoff = v.get("handoff").filter(|h| !h.is_null()).cloned();
        let mut unpaid = v.get("owed").is_some_and(|o| !o.is_null());
        if let Some(h) = &handoff {
            let role_part = &h["record"]["role"];
            ensure!(
                h["revision"].is_u64()
                    && role_part["turn"].as_str().is_some_and(turn_id)
                    && role_part.get("owed").is_none_or(Value::is_boolean)
                    && h["record"]
                        .get("model")
                        .is_none_or(|m| m["turn"].as_str().is_some_and(turn_id)),
                "bad handoff record"
            );
            unpaid |= role_part["owed"] == true;
            lines(h)?;
        }
        Ok(Self {
            turn_id: v["turn_id"].as_str().unwrap().into(),
            role: role.into(),
            repo: repo.into(),
            issue,
            host: b["host"].as_str().unwrap().into(),
            handoff,
            unpaid,
        })
    }

    fn key(&self) -> String {
        format!("{}={}={}", self.host, self.repo, self.issue)
    }

    /// One `distil` note per layer that has a line, in layer order. Each
    /// keeps the record's order and `rests_on`; a repeated line goes once.
    fn distil(&self) -> Vec<Value> {
        let lines = self.handoff.as_ref().map_or(Ok(vec![]), lines);
        let lines = lines.unwrap_or_default();
        LAYERS
            .iter()
            .filter_map(|layer| {
                let mut kept: Vec<Value> = vec![];
                for (l, line, rests) in &lines {
                    let line = json!({"line":line,"rests_on":rests});
                    if l == layer && !kept.contains(&line) {
                        kept.push(line);
                    }
                }
                if kept.is_empty() {
                    return None;
                }
                let mut body = json!({"layer":layer,"lines":kept});
                match *layer {
                    "project" => body["repo"] = json!(self.repo),
                    "role" => body["role"] = json!(self.role),
                    _ => {}
                }
                // The trusted destination: never a recipient from the model.
                Some(json!({"kind":"note.distil","to":{"kind":"control","name":"architect"},"body":body}))
            })
            .collect()
    }

    fn failed(&self, why: &str) -> Value {
        let why = single_line(why, 512);
        json!({
            "outcome":"failed",
            "place_removed":false,
            "messages":[],
            "failure":{"turn_id":self.turn_id,"task":{"repo":self.repo,"issue":self.issue},"why":why,"ending":{"kind":"crashed","why":why}},
        })
    }
}

/// The model part's layer lines, checked as the capture checks them.
fn lines(h: &Value) -> Result<Vec<(String, String, String)>> {
    let Some(all) = h["record"]["model"].get("layer") else {
        return Ok(vec![]);
    };
    let all = all
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("bad handoff record"))?;
    all.iter()
        .map(|l| {
            let layer = l["layer"].as_str().filter(|s| LAYERS.contains(s));
            let line = l["line"]
                .as_str()
                .map(crate::redact::redact)
                .filter(|s| (1..=400).contains(&s.chars().count()));
            let rests = l["rests_on"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(crate::redact::redact);
            match (layer, line, rests) {
                (Some(a), Some(b), Some(c)) => Ok((a.into(), b, c)),
                _ => anyhow::bail!("bad handoff record"),
            }
        })
        .collect()
}

/// The place's removal as tree answers it: removed, or why it stays.
pub(crate) fn removal(key: &str, ok: bool, v: &Value) -> std::result::Result<(), String> {
    if ok {
        let ours = v["key"] == key
            && v.get("trees").is_none_or(|t| {
                t.as_array().is_some_and(|a| {
                    a.iter().all(|t| {
                        t.as_str()
                            .and_then(|t| t.strip_prefix(key))
                            .is_some_and(|s| matches!(s, "=test" | "=debug" | "=gate"))
                    })
                })
            });
        return if ours {
            Ok(())
        } else {
            Err("tree removed a place other than the task's".into())
        };
    }
    // A removal already done is safe to replay: the place is gone.
    if v["code"] == "gone" {
        return Ok(());
    }
    let code = v["code"].as_str().unwrap_or("failed");
    let error = v["error"].as_str().unwrap_or("no reason");
    Err(format!(
        "tree remove {}: {}",
        single_line(code, 40),
        single_line(error, 400)
    ))
}

pub async fn turn(env: &Env, c: &Closing) -> Value {
    // A closing note cannot erase an unpaid round end: the bridge runs the
    // owed round end alone first, and then this note again.
    if c.unpaid {
        return c.failed("an owed round end must be paid before the place is removed");
    }
    let key = c.key();
    // Fence this account's own turns on the task, as a turn does.
    let _claim = match crate::turn::claim_lock(env, &key) {
        Ok(lock) => lock,
        Err(e) if e.to_string() == "in-use" => {
            return json!({"outcome":"busy","why":"in-use","place_removed":false,"messages":[]});
        }
        Err(e) => return c.failed(&e.to_string()),
    };
    // Never `--salvage`: work not on the forge keeps the place (#2609).
    let answer = crate::launch::remove(env, &key).await;
    match answer
        .map_err(|e| e.to_string())
        .and_then(|(ok, v)| removal(&key, ok, &v))
    {
        Ok(()) => json!({"outcome":"clean","place_removed":true,"messages":c.distil()}),
        // A refused removal keeps the place and sends nothing, so a retry
        // after the refusal clears sends each layer line once.
        Err(why) => c.failed(&why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::example;

    fn landed() -> Value {
        example("landed-distil")
    }
    fn layer(l: &str, line: &str) -> Value {
        json!({"layer":l,"line":line,"rests_on":"demo#12"})
    }
    fn with_layers(lines: Vec<Value>) -> Closing {
        let mut v = landed();
        v["handoff"]["record"]["model"]["layer"] = json!(lines);
        Closing::parse(&v).unwrap()
    }

    #[test]
    fn the_example_gives_its_one_project_note() {
        let v = landed();
        assert!(is_closing(&v));
        assert!(!is_closing(&example("assign")));
        let c = Closing::parse(&v).unwrap();
        assert_eq!(c.key(), "host-b=demo=12");
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../contracts/roles/cmd.roles.turn.v2.examples/ok/landed-distil.json");
        let expected: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(json!(c.distil()), expected["result"]["messages"]);
    }

    #[test]
    fn mixed_layers_go_in_layer_order_with_their_own_order_once_each() {
        let c = with_layers(vec![
            layer("role", "r1"),
            layer("project", "p1"),
            layer("core", "c1"),
            layer("project", "p2"),
            layer("project", "p1"),
            json!({"layer":"project","line":"p1","rests_on":"HGL-1"}),
        ]);
        let notes = c.distil();
        let layers: Vec<_> = notes.iter().map(|n| n["body"]["layer"].clone()).collect();
        assert_eq!(layers, [json!("core"), json!("project"), json!("role")]);
        assert_eq!(
            notes[1]["body"],
            json!({"layer":"project","repo":"demo","lines":[
                {"line":"p1","rests_on":"demo#12"},
                {"line":"p2","rests_on":"demo#12"},
                {"line":"p1","rests_on":"HGL-1"}]})
        );
        assert_eq!(notes[2]["body"]["role"], "implementor");
        assert!(notes[0]["body"].get("repo").is_none() && notes[0]["body"].get("role").is_none());
        for n in &notes {
            assert_eq!(n["to"], json!({"kind":"control","name":"architect"}));
            assert!(n.get("about").is_none());
        }
    }

    #[test]
    fn no_line_sends_no_note() {
        assert!(with_layers(vec![]).distil().is_empty());
        let mut v = landed();
        v["handoff"]["record"]
            .as_object_mut()
            .unwrap()
            .remove("model");
        assert!(Closing::parse(&v).unwrap().distil().is_empty());
        v.as_object_mut().unwrap().remove("handoff");
        assert!(Closing::parse(&v).unwrap().distil().is_empty());
    }

    #[test]
    fn a_model_recipient_or_a_bad_line_is_not_taken() {
        let mut v = landed();
        v["handoff"]["record"]["model"]["layer"][0]["to"] = json!({"kind":"worker"});
        let c = Closing::parse(&v).unwrap();
        assert_eq!(c.distil()[0]["to"]["name"], "architect");
        for bad in [
            json!({"layer":"topic","line":"x","rests_on":"demo#1"}),
            json!({"layer":"core","line":"","rests_on":"demo#1"}),
            json!({"layer":"core","line":"x","rests_on":" "}),
            json!({"layer":"core","line":"x".repeat(401),"rests_on":"demo#1"}),
        ] {
            let mut v = landed();
            v["handoff"]["record"]["model"]["layer"] = json!([bad]);
            assert!(Closing::parse(&v).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_task_is_matched_by_its_parts_and_the_sender_is_the_coordinator() {
        let note = |f: &dyn Fn(&mut Value)| {
            let mut v = landed();
            f(&mut v["notes"][0]["note"]);
            Closing::parse(&v)
        };
        // The PR number differs from the issue in the example itself.
        assert!(note(&|_| {}).is_ok());
        assert!(note(&|n| n["env"]["about"]["issue"] = json!(13)).is_err());
        assert!(note(&|n| n["env"]["about"]["repo"] = json!("other")).is_err());
        assert!(
            note(&|n| {
                n["env"]["about"].as_object_mut().unwrap().remove("issue");
            })
            .is_err()
        );
        assert!(note(&|n| n["env"]["sender"] = json!("controller")).is_err());
        assert!(note(&|n| n["env"]["sender"] = json!("seat-b")).is_err());
        assert!(note(&|n| n["body"]["base"] = json!("main")).is_err());
        assert!(note(&|n| n["body"]["text"] = json!("")).is_err());
        let closed = note(&|n| {
            n["env"]["kind"] = json!("note.closed");
            n["body"] = json!({"text":"[coord] Closed demo#12.\n"});
        });
        assert!(closed.is_ok());
    }

    #[test]
    fn a_closing_note_comes_alone_to_a_worker_with_its_binding() {
        let mut v = landed();
        let extra = v["notes"][0].clone();
        v["notes"].as_array_mut().unwrap().push(extra);
        assert!(Closing::parse(&v).is_err());

        let mut v = landed();
        v["seat"] = json!({"kind":"control","name":"designer"});
        assert!(Closing::parse(&v).is_err());
        let mut v = landed();
        v["create"] = json!({"kind":"implement"});
        assert!(Closing::parse(&v).is_err());
        let mut v = landed();
        v["binding"].as_object_mut().unwrap().remove("account");
        assert!(Closing::parse(&v).is_err());

        // A pin worker names its host alone, and only that.
        let mut pin = landed();
        pin["seat"]["role"] = json!("pin");
        pin["role"] = json!("pin-updater");
        pin["binding"] = json!({"number":1,"host":"host-b"});
        pin.as_object_mut().unwrap().remove("handoff");
        assert!(Closing::parse(&pin).is_ok());
        pin["binding"]["account"] = json!("claude-b");
        assert!(Closing::parse(&pin).is_err());

        let mut review = landed();
        review["seat"]["role"] = json!("review");
        review["role"] = json!("reviewer");
        let c = Closing::parse(&review).unwrap();
        assert_eq!(c.key(), "host-b=demo=12");
        assert_eq!(c.distil()[0]["body"]["repo"], "demo");
    }

    #[test]
    fn an_owed_round_end_is_unpaid() {
        let mut v = landed();
        assert!(!Closing::parse(&v).unwrap().unpaid);
        v["owed"] = json!({"turn":"evt-0111-7c1e"});
        assert!(Closing::parse(&v).unwrap().unpaid);
        let mut v = landed();
        v["handoff"]["record"]["role"]["owed"] = json!(true);
        assert!(Closing::parse(&v).unwrap().unpaid);
    }

    #[test]
    fn only_the_tasks_own_place_or_one_gone_is_removed() {
        let key = "host-a=demo=12";
        let ok = json!({"key":key,"dir":"d","freed_bytes":0,"deregistered":true,"trees":["host-a=demo=12=test"],"marked":true});
        assert!(removal(key, true, &ok).is_ok());
        let mut other = ok.clone();
        other["key"] = json!("host-a=demo=13");
        assert!(removal(key, true, &other).is_err());
        let mut foreign = ok.clone();
        foreign["trees"] = json!(["host-a=demo=123=test"]);
        assert!(removal(key, true, &foreign).is_err());
        assert!(removal(key, false, &json!({"code":"gone","error":"x"})).is_ok());
        for code in ["in-use", "not-on-forge"] {
            let why = removal(key, false, &json!({"code":code,"error":"held"})).unwrap_err();
            assert_eq!(why, format!("tree remove {code}: held"));
        }
    }
}
