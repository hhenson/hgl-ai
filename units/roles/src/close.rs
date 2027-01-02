//! The last turn of a worker on its task, started by the coordinator's
//! `landed` or `closed` note (#2655; workflow 13). It runs no model and
//! starts no checkout. It sends what the handoff record holds for each
//! context layer to the architect seat and has tree remove the task's place.
use crate::{
    Env,
    job::{check_handoff, id, matches, turn_id},
    prepared::{self, Answer, Bridge},
    redact::single_line,
    way,
};
use anyhow::{Result, ensure};
use serde_json::{Value, json};

const CLOSING: [&str; 2] = ["note.landed", "note.closed"];
/// The context layers, in the order a session reads them (page 2).
const LAYERS: [&str; 3] = ["core", "project", "role"];

pub struct Closing {
    turn_id: String,
    binding: u64,
    role: String,
    repo: String,
    issue: u64,
    host: String,
    handoff: Option<Value>,
    unpaid: bool,
    /// The locks that the turns of a reviewer had ([`crate::job::Job::locks`]).
    reader: Option<String>,
}

/// Whether the request carries a closing note for a worker. Such a request is
/// this module's alone: it never reaches a model's turn. A control seat's is
/// [`crate::distil`]'s.
pub fn is_closing(v: &Value) -> bool {
    v["seat"]["kind"] != "control"
        && v["notes"]
            .as_array()
            .is_some_and(|a| a.iter().any(|i| closing_kind(&i["note"])))
}

pub(crate) fn closing_kind(note: &Value) -> bool {
    note["env"]["kind"]
        .as_str()
        .is_some_and(|k| CLOSING.contains(&k))
}

/// The note is addressed to this worker in exactly one form: a legacy seat
/// name in `to`, or `to_parts` naming this worker by kind, role (with its
/// stage), repository and issue. Parts that a reader does not know are
/// ignored (V5); a name conflicts with a worker's parts.
pub(crate) fn addressed(env: &Value, seat: &Value) -> bool {
    match (env.get("to"), env.get("to_parts")) {
        (Some(to), None) => text(to, r"^[a-z0-9][a-z0-9_-]{0,31}$"),
        (None, Some(p)) => {
            p["kind"] == "worker"
                && p.get("name").is_none()
                && ["role", "repo", "issue"]
                    .iter()
                    .all(|k| p.get(*k).is_some() && p[*k] == seat[*k])
        }
        _ => false,
    }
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
        let host = v["binding"]["host"].as_str().unwrap_or_default();
        // A debugger and a test writer work in their own tree of the place
        // (#2408); every other worker in the task's tree.
        let suffix = match (role, worker) {
            ("implementor", "impl") | ("pin-updater", "pin") => Some(None),
            ("reviewer", w) if matches(w, r"^review(-[a-z][a-z0-9-]{0,30})?$") => Some(None),
            ("debugger", "debug") => Some(Some("debug")),
            ("test-writer", "test") => Some(Some("test")),
            _ => None,
        };
        let tree = |s: &str| json!(format!("{host}={repo}={issue}={s}"));
        // A control seat's closing turn runs its model; that is not this turn.
        ensure!(
            seat["kind"] == "worker"
                && seat.get("name").is_none()
                && suffix.is_some_and(|s| match s {
                    None => target.get("tree").is_none(),
                    Some(s) => target.get("tree") == Some(&tree(s)),
                })
                && target["kind"] == "tree"
                && target["repo"] == seat["repo"]
                && target["issue"] == seat["issue"]
                && matches(repo, r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}$")
                && issue > 0,
            "expected the worker's own task tree"
        );
        let b = &v["binding"];
        let fits = if role == "pin-updater" {
            // A pin worker's binding names a host alone (review 11006, 6):
            // no login, model or option of a run. A reader ignores a part
            // it does not know (V5).
            crate::pin::host_alone(b)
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
                && b.get("index").is_none_or(Value::is_u64)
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
                && addressed(env, seat)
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
        let handoff = match v.get("handoff") {
            None => None,
            Some(h) if h.is_object() => Some(h.clone()),
            Some(_) => anyhow::bail!("bad handoff record"),
        };
        let mut unpaid = v.get("owed").is_some_and(|o| !o.is_null());
        if let Some(h) = &handoff {
            check_handoff(h)?;
            unpaid |= h["record"]["role"]["owed"] == true;
            lines(h)?;
        }
        Ok(Self {
            turn_id: v["turn_id"].as_str().unwrap().into(),
            binding: b["number"].as_u64().unwrap(),
            role: role.into(),
            repo: repo.into(),
            issue,
            host: host.into(),
            handoff,
            unpaid,
            reader: (role == "reviewer").then(|| format!("{host}={repo}={issue}=read-{worker}")),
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

    /// A failed closing turn keeps the place and still returns the checked
    /// drafts: a later worker turn may never come (workflow 5). The bridge
    /// publishes each once.
    fn failed(&self, why: &str, ending: Option<Value>) -> Value {
        let why = single_line(why, 512);
        let ending = ending.unwrap_or_else(|| json!({"kind":"crashed","why":why}));
        json!({
            "outcome":"failed",
            "place_removed":false,
            "messages":self.distil(),
            "failure":{"turn_id":self.turn_id,"task":{"repo":self.repo,"issue":self.issue},"why":why,"ending":ending},
        })
    }

    /// [`Closing::failed`] before the bridge let the turn act: it sends nothing.
    fn early(&self, why: &str, ending: Option<Value>, bridge: Option<&Bridge>) -> Value {
        let mut result = self.failed(why, ending);
        if bridge.is_some() {
            result["messages"] = json!([]);
        }
        result
    }

    /// Wait for a step that no end cuts short, and keep the first end's reason.
    async fn beside<T>(
        &self,
        step: impl Future<Output = T>,
        replies: &mut crate::soft_limit::Replies,
        ended: &mut Option<String>,
    ) -> T {
        tokio::pin!(step);
        loop {
            tokio::select! {
                biased;
                done = &mut step => return done,
                Some(line) = replies.recv() => {
                    if let Some(reason) = self.ended(&line) {
                        ended.get_or_insert(reason);
                    }
                }
            }
        }
    }

    /// A turn-level end for this turn (cmd.roles.turn.v3 `control.in`).
    /// No warning was given, so a warning-scoped answer applies to nothing.
    fn ended(&self, answer: &Value) -> Option<String> {
        let reason = answer["reason"]
            .as_str()
            .filter(|r| (1..=512).contains(&r.chars().count()))?;
        (answer["turn"] == self.turn_id.as_str()
            && answer.get("v").is_none_or(|v| v == 1)
            && answer.get("warning").is_none()
            && answer["decision"]["action"] == "end")
            .then(|| single_line(reason, 512))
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

fn optional(v: &Value, key: &str, ok: impl Fn(&Value) -> bool) -> bool {
    v.get(key).is_none_or(ok)
}

/// The place's removal as tree answers it (cmd.tree.remove.v2): removed,
/// or why it stays. An answer outside the contract removes nothing.
pub(crate) fn removal(key: &str, exit: Option<i32>, v: &Value) -> std::result::Result<(), String> {
    let text = |v: &Value| v.as_str().is_some_and(|s| !s.is_empty());
    let text_or_null = |v: &Value| v.is_null() || v.is_string();
    match exit {
        Some(0) => {
            let ours = v["key"] == key
                && text(&v["dir"])
                && v["freed_bytes"].is_u64()
                && v["deregistered"].is_boolean()
                && optional(v, "branch", text_or_null)
                && optional(v, "local_branch", text_or_null)
                // No `--salvage`, so no path (#2609).
                && optional(v, "salvage", Value::is_null)
                && optional(v, "marked", |m| m == true)
                && optional(v, "trees", |t| {
                    t.as_array().is_some_and(|a| {
                        a.iter().all(|t| {
                            t.as_str()
                                .and_then(|t| t.strip_prefix(key))
                                .is_some_and(|s| matches!(s, "=test" | "=debug" | "=gate"))
                        })
                    })
                });
            if ours {
                Ok(())
            } else {
                Err("tree remove: not a removal of the task's place".into())
            }
        }
        Some(1 | 3 | 10)
            if text(&v["error"])
                && optional(v, "code", text)
                && optional(v, "id", |i| i.as_str().is_some_and(id)) =>
        {
            // A removal already done is safe to replay: the place is gone.
            if v["code"] == "gone" {
                return Ok(());
            }
            Err(format!(
                "tree remove {}: {}",
                single_line(v["code"].as_str().unwrap_or("failed"), 40),
                single_line(v["error"].as_str().unwrap(), 400)
            ))
        }
        _ => Err(format!(
            "tree remove: an answer outside its contract (exit {})",
            exit.map_or("none".into(), |c| c.to_string())
        )),
    }
}

fn controller_ended(reason: &str) -> (String, Option<Value>) {
    let ending = json!({"kind":"controller-ended","reason":reason});
    (format!("controller ended: {reason}"), Some(ending))
}

pub async fn turn(
    env: &Env,
    c: &Closing,
    mut replies: crate::soft_limit::Replies,
    bridge: Option<Bridge>,
) -> Value {
    let bridge = bridge.as_ref();
    let key = c.key();
    // Fence this account's own turns on the task, as a turn does. A
    // deferred turn comes again, with the same drafts.
    let locks: Vec<_> = [Some(&key), c.reader.as_ref()]
        .into_iter()
        .flatten()
        .collect();
    let claims: Result<Vec<_>> = locks
        .iter()
        .map(|name| crate::turn::claim_lock(env, name))
        .collect();
    let _claims = match claims {
        Ok(claims) => claims,
        Err(e) if e.to_string() == "in-use" => {
            return json!({"outcome":"busy","why":"in-use","place_removed":false,"messages":[]});
        }
        Err(e) => return c.early(&e.to_string(), None, bridge),
    };
    let mut ended = None;
    // First end a run that outlived its role: it could still write there.
    let settle = async {
        for name in &locks {
            crate::run_lock::RunLock::new(env, name)?.settle().await?;
        }
        anyhow::Ok(())
    };
    let settled = c.beside(settle, &mut replies, &mut ended).await;
    if let Some(reason) = &ended {
        let (why, ending) = controller_ended(reason);
        return c.early(&why, ending, bridge);
    }
    match settled {
        Ok(()) => {}
        Err(e) if e.to_string() == "in-use" => {
            let why = single_line(&format!("{e:#}"), 512);
            return json!({"outcome":"busy","why":why,"place_removed":false,"messages":[]});
        }
        Err(e) => return c.early(&e.to_string(), None, bridge),
    }
    let answer = match bridge {
        Some(bridge) => {
            let asked = prepared::request((&c.turn_id, c.binding), false, None, "none");
            c.beside(bridge.ask(&asked), &mut replies, &mut ended).await
        }
        None => Answer::Accepted,
    };
    let denied = answer.denied();
    if let Some(reason) = &ended {
        let (why, ending) = controller_ended(reason);
        return match denied {
            Some(_) => c.early(&why, ending, bridge),
            None => c.failed(&why, ending),
        };
    }
    if let Some(why) = denied {
        return json!({"outcome":"prep-failed","why":why,"place_removed":false,"messages":[]});
    }
    // A closing note cannot erase an unpaid round end: the bridge runs the
    // owed round end alone first, and then this note again.
    if c.unpaid {
        let why = "an owed round end must be paid before the place is removed";
        return c.failed(&way::with(why, &way::renew(&key)), None);
    }
    // Never `--salvage`: work not on the forge keeps the place (#2609).
    // The place is the task's whole place, by its unsuffixed key.
    let stop = crate::child::Stop::new(env);
    let remove = crate::launch::remove(env, &key, &stop);
    tokio::pin!(remove);
    let answer = loop {
        tokio::select! {
            biased;
            answer = &mut remove => break answer,
            Some(line) = replies.recv() => {
                if let Some(reason) = c.ended(&line) {
                    stop.set(true);
                    let _ = remove.await;
                    let (why, ending) = controller_ended(&reason);
                    return c.failed(&why, ending);
                }
            }
        }
    };
    if matches!(&answer, Err(e) if e.to_string() == "in-use") {
        return json!({"outcome":"busy","why":"in-use","place_removed":false,"messages":[]});
    }
    match answer
        .map_err(|e| e.to_string())
        .and_then(|(exit, v)| removal(&key, exit, &v))
    {
        Ok(()) => json!({"outcome":"clean","place_removed":true,"messages":c.distil()}),
        Err(why) => c.failed(&way::with(&why, &way::remove(&key)), None),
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
        let expected =
            crate::job::contract("roles/cmd.roles.turn.v3.examples/ok/landed-distil.json");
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
        assert!(removal(key, Some(0), &ok).is_ok());
        let mut other = ok.clone();
        other["key"] = json!("host-a=demo=13");
        assert!(removal(key, Some(0), &other).is_err());
        let mut foreign = ok.clone();
        foreign["trees"] = json!(["host-a=demo=123=test"]);
        assert!(removal(key, Some(0), &foreign).is_err());
        assert!(removal(key, Some(1), &json!({"code":"gone","error":"x"})).is_ok());
        for code in ["in-use", "not-on-forge"] {
            let why = removal(key, Some(1), &json!({"code":code,"error":"held"})).unwrap_err();
            assert_eq!(why, format!("tree remove {code}: held"));
        }
    }

    #[test]
    fn an_answer_outside_the_tree_contract_removes_nothing() {
        let key = "host-a=demo=12";
        let ok = json!({"key":key,"dir":"d","freed_bytes":0,"deregistered":true});
        assert!(removal(key, Some(0), &ok).is_ok());
        let mut bad = vec![json!({"key":key})];
        for (field, value) in [
            ("marked", json!(false)),
            ("salvage", json!("salvage/demo-12.patch")),
            ("freed_bytes", json!(-1)),
            ("dir", json!("")),
            ("deregistered", json!("yes")),
            ("branch", json!(1)),
        ] {
            let mut v = ok.clone();
            v[field] = value;
            bad.push(v);
        }
        for v in &bad {
            assert!(removal(key, Some(0), v).is_err(), "{v}");
        }
        // A gone without its required error, a usage exit or a signal.
        assert!(removal(key, Some(1), &json!({"code":"gone"})).is_err());
        assert!(removal(key, Some(1), &json!({"code":"","error":"x"})).is_err());
        assert!(removal(key, Some(2), &json!({"code":"gone","error":"x"})).is_err());
        assert!(removal(key, None, &json!({"code":"gone","error":"x"})).is_err());
        assert!(removal(key, Some(1), &ok).is_err());
        let gone = json!({"code":"gone","error":"gone","id":"evt-0111-7c1e"});
        assert!(removal(key, Some(1), &gone).is_ok());
        for id in [json!(42), json!(""), json!("a b")] {
            let mut bad = gone.clone();
            bad["id"] = id;
            assert!(removal(key, Some(1), &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_recipient_by_its_parts_is_this_worker() {
        let to = |parts: Value| {
            let mut v = landed();
            let env = &mut v["notes"][0]["note"]["env"];
            env.as_object_mut().unwrap().remove("to");
            env["to_parts"] = parts;
            Closing::parse(&v)
        };
        let me = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        assert!(to(me.clone()).is_ok());
        for other in [
            json!({"kind":"worker","role":"review","repo":"demo","issue":12}),
            json!({"kind":"worker","role":"impl","repo":"demo","issue":13}),
            json!({"kind":"worker","role":"impl","repo":"other","issue":12}),
            json!({"kind":"topic","name":"architect","repo":"demo","issue":12}),
        ] {
            assert!(to(other.clone()).is_err(), "{other}");
        }
        // A part a reader does not know is ignored (V5); a name conflicts.
        let mut later = me.clone();
        later["later"] = json!({"x":[1,2]});
        assert!(to(later).is_ok());
        let mut named = me.clone();
        named["name"] = json!("seat-a");
        assert!(to(named).is_err());
        // Both forms at once conflict, and one is needed.
        let mut v = landed();
        v["notes"][0]["note"]["env"]["to_parts"] = me;
        assert!(Closing::parse(&v).is_err());
        for to in [None, Some(json!(false)), Some(json!("Seat A"))] {
            let mut v = landed();
            let env = v["notes"][0]["note"]["env"].as_object_mut().unwrap();
            env.remove("to");
            if let Some(to) = to {
                env.insert("to".into(), to);
            }
            assert!(Closing::parse(&v).is_err());
        }
    }

    #[test]
    fn a_debugger_and_a_test_writer_close_from_their_own_tree() {
        for (role, worker, suffix) in [
            ("debugger", "debug", "debug"),
            ("test-writer", "test", "test"),
        ] {
            let mut v = landed();
            v["role"] = json!(role);
            v["seat"]["role"] = json!(worker);
            assert!(Closing::parse(&v).is_err(), "{role} without its tree");
            v["target"]["tree"] = json!(format!("host-b=demo=12={suffix}"));
            let c = Closing::parse(&v).unwrap();
            // The whole place goes, by its unsuffixed key.
            assert_eq!(c.key(), "host-b=demo=12");
            v["handoff"]["record"]["model"]["layer"] = json!([layer("role", "r")]);
            assert_eq!(
                Closing::parse(&v).unwrap().distil()[0]["body"]["role"],
                role
            );
            let other = if suffix == "test" { "debug" } else { "test" };
            for tree in [
                format!("host-b=demo=12={other}"),
                format!("host-a=demo=12={suffix}"),
                format!("host-b=demo=13={suffix}"),
            ] {
                v["target"]["tree"] = json!(tree);
                assert!(Closing::parse(&v).is_err(), "{role} {tree}");
            }
        }
        let mut v = landed();
        v["target"]["tree"] = json!("host-b=demo=12=debug");
        assert!(Closing::parse(&v).is_err(), "implementor in a debug tree");
    }

    #[test]
    fn the_handoff_is_checked_as_a_turn_checks_it() {
        for (path, value) in [
            ("head", None),
            ("head", Some(json!("main"))),
            ("commits", Some(json!(["x"]))),
            ("asked", Some(json!(["bad id"]))),
            ("owed", Some(json!("yes"))),
        ] {
            let mut v = landed();
            let role = v["handoff"]["record"]["role"].as_object_mut().unwrap();
            match value {
                None => {
                    role.remove(path);
                }
                Some(value) => {
                    role.insert(path.into(), value);
                }
            }
            assert!(Closing::parse(&v).is_err(), "{path}");
        }
        let mut v = landed();
        v["handoff"] = Value::Null;
        assert!(Closing::parse(&v).is_err(), "a present null record");
        for (field, value) in [
            ("done", json!(42)),
            ("next", json!("x".repeat(4001))),
            ("turn", json!("then")),
            ("layer", json!({"layer":"core"})),
        ] {
            let mut v = landed();
            v["handoff"]["record"]["model"][field] = value;
            assert!(Closing::parse(&v).is_err(), "model {field}");
        }
        let mut v = landed();
        v["handoff"]["record"]["model"]["next"] = json!("é".repeat(4000));
        assert!(Closing::parse(&v).is_ok(), "4000 characters fit");
    }

    #[test]
    fn a_pin_binding_has_no_login_or_run_option() {
        let mut pin = landed();
        pin["seat"]["role"] = json!("pin");
        pin["role"] = json!("pin-updater");
        pin["binding"] = json!({"number":1,"host":"host-b","index":0,"later":true});
        assert!(Closing::parse(&pin).is_ok());
        for (k, v) in [
            ("index", json!(-1)),
            ("index", json!("0")),
            ("model", json!("m")),
            ("runtime", json!("claude")),
            ("profile", json!("login-b")),
            ("effort", json!("high")),
            ("account", json!("claude-b")),
            ("session", json!("s")),
        ] {
            let mut bad = pin.clone();
            bad["binding"][k] = v;
            assert!(Closing::parse(&bad).is_err(), "{k}");
        }
    }

    #[test]
    fn only_an_unscoped_end_for_this_turn_applies() {
        let c = Closing::parse(&landed()).unwrap();
        let end = json!({"v":1,"turn":c.turn_id,"decision":{"action":"end"},"reason":"stop"});
        assert_eq!(c.ended(&end).as_deref(), Some("stop"));
        for (k, v) in [
            ("turn", json!("20261219T110000Z-other")),
            ("warning", json!("soft-limit-abc")),
            ("v", json!(2)),
            ("reason", json!("")),
            ("decision", json!({"action":"go-on","after_secs":5})),
        ] {
            let mut other = end.clone();
            other[k] = v;
            assert!(c.ended(&other).is_none(), "{k}");
        }
    }

    #[test]
    fn a_failed_close_keeps_the_place_and_its_drafts() {
        let c = Closing::parse(&landed()).unwrap();
        let r = c.failed("tree remove in-use: held", None);
        assert_eq!(r["place_removed"], false);
        assert_eq!(r["messages"], json!(c.distil()));
        assert_eq!(r["failure"]["ending"]["kind"], "crashed");
    }
}
