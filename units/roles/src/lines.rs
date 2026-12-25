//! The architect's turn for one `note.distil` (hgl-ai#3433; workflow 13): the lines that a
//! worker's handoff held for a context layer. The note names no task, so the turn has no
//! topic, no tree and no round end. It opens a task for a change to the layer, or none.
use crate::{
    Env,
    bare::{Bare, stopped},
    base,
    distil::MARKER,
    job::{Job, id, matches},
    limits::Limits,
    prompt,
    relay::{self, WRITE},
    soft_limit::Control,
};
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use std::io::Write;

const NOTE: &str = "note.distil";
pub const REPO: &str = r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}$";

/// Why `note send` and `ask` are refused: the turn has no task that they could be about.
pub const NOTHING_SENT: &str = "a turn for a layer's lines sends no note and no question. Open a \
     task with `hgl-ai issue new`, or end with why there is none";

/// Where a layer is kept.
#[derive(Clone, Debug, PartialEq)]
pub struct Place {
    pub repo: String,
    /// None for a project's layer, which no row of the rules places.
    pub path: Option<String>,
}

/// Whether the request is this module's.
pub fn is(v: &Value) -> bool {
    let distil = |i: &Value| i["note"]["env"]["kind"] == NOTE;
    v["role"] == "architect" && v["notes"].as_array().is_some_and(|a| a.iter().any(distil))
}

/// The one note of the turn. [`Job::parse`] has checked the seat and the binding.
pub fn check(j: &Job) -> Result<()> {
    let [item] = j.items() else {
        anyhow::bail!("deliver a distil note alone")
    };
    let (env, body) = (&item.note["env"], &item.note["body"]);
    let text = |v: &Value, pattern: &str| v.as_str().is_some_and(|s| matches(s, pattern));
    let line = |l: &Value| {
        l["line"]
            .as_str()
            .is_some_and(|s| (1..=400).contains(&s.chars().count()))
            && l["rests_on"].as_str().is_some_and(|s| !s.is_empty())
    };
    ensure!(
        j.create.is_none()
            && j.owed.is_none()
            && j.life.is_none()
            && j.resume().is_none()
            && item.delivery > 0
            && item.seq > 0
            && env["id"].as_str().is_some_and(id)
            && env["v"] == 1
            && text(&env["sender"], r"^bridge\.[a-z0-9][a-z0-9-]{0,31}$")
            && env["to"] == j.seat["name"]
            && env.get("to_parts").is_none()
            && env["about"].get("issue").is_none(),
        "expected a bridge's distil note to this seat, which names no task"
    );
    ensure!(
        match body["layer"].as_str() {
            Some("core") => true,
            Some("project") => text(&body["repo"], REPO),
            Some("role") => text(&body["role"], r"^[a-z][a-z-]{0,31}$"),
            _ => false,
        } && body["lines"]
            .as_array()
            .is_some_and(|a| !a.is_empty() && a.iter().all(line)),
        "a distil note has a layer and at least one line with its record"
    );
    Ok(())
}

fn body(j: &Job) -> &Value {
    &j.items()[0].note["body"]
}

pub async fn turn(
    env: &Env,
    j: &Job,
    out: &mut dyn Write,
    control: &mut Control<'_>,
) -> Result<Value> {
    let (bare, idle) = Bare::take(env, j).await?;
    let prepared = prepare(env, j, control).await;
    if let Some(result) = stopped(j, control, prepared.err().map(|e| e.to_string())) {
        return Ok(bare.finish(j, result, None));
    }
    let prompt = prompt::lines(j, &Limits::read(env));
    let (mut result, run) = bare.run(env, j, prompt, idle, out, control).await;
    if let Some(base) = j.base.get() {
        base.state(env, j, &mut result, &run);
    }
    Ok(bare.finish(j, result, Some(&run)))
}

/// The layer in words.
pub fn layer(j: &Job) -> String {
    let body = body(j);
    let part = |key: &str| body[key].as_str().unwrap_or_default();
    match part("layer") {
        "project" => format!("the project layer of {}", part("repo")),
        "role" => format!("the layer of the role {}", part("role")),
        _ => "the core layer".into(),
    }
}

/// Find the layer's place before the run, since its repository is where a proposal goes, and
/// read the base that the session starts from.
async fn prepare(env: &Env, j: &Job, control: &mut Control<'_>) -> Result<()> {
    ensure!(
        control.bridge.is_some(),
        "this turn has no bridge, and could open no task"
    );
    let rules = match rules(control).await {
        // The note itself places a project's layer. The rest of the base is then not at hand.
        Err(e) if body(j)["layer"] != "project" => return Err(e),
        rules => rules.map_err(|e| e.to_string()),
    };
    let own = place(j, rules.as_ref().unwrap_or(&Value::Null))?;
    let base = base::load(env, j, rules, Some(&own), control).await;
    // The turn runs once, so nothing was set before.
    let _ = j.layer.set(own);
    let _ = j.base.set(base);
    Ok(())
}

/// The rules document, as the role itself reads it: a worker's run may not.
pub async fn rules(control: &mut Control<'_>) -> Result<Value> {
    let bridge = control.bridge.clone();
    let bridge = bridge.context("this turn has no bridge")?;
    let asked = json!({"doc":"doc.rules"});
    let read = relay::own(&bridge, "read", &asked);
    document(control.step(read).await.map_err(anyhow::Error::msg)?)
}

/// The rules in the bridge's answer to a read.
pub fn document(line: Option<Vec<u8>>) -> Result<Value> {
    let line = line.context("the bridge gave no rules")?;
    let reply: Value = serde_json::from_slice(&line).context("bad rules")?;
    if let Some(why) = reply["error"].as_str() {
        anyhow::bail!("the rules were not read: {why}");
    }
    Ok(reply["ok"]["value"].clone())
}

/// The place that a row of the rules' `context` names.
pub fn row(row: &Value) -> Option<Place> {
    let part = |key: &str| row[key].as_str().filter(|s| !s.is_empty());
    Some(Place {
        repo: part("repo").filter(|s| matches(s, REPO))?.into(),
        path: Some(part("path")?.into()),
    })
}

fn place(j: &Job, rules: &Value) -> Result<Place> {
    let body = body(j);
    let context = &rules["context"];
    let (found, key) = match body["layer"].as_str() {
        Some("project") => {
            let repo = body["repo"].as_str().context("no repository")?.to_owned();
            return Ok(Place { repo, path: None });
        }
        Some("role") => {
            let role = body["role"].as_str().context("no role")?;
            (&context["layers"][role], format!("context.layers.{role}"))
        }
        _ => (&context["core"], "context.core".to_owned()),
    };
    row(found).with_context(|| {
        format!(
            "no task can be opened for {}: the rules document has no place for it in `{key}`",
            layer(j)
        )
    })
}

/// The run's request to the forge as it goes to the bridge: a new issue in the layer's
/// repository and no other write. Its first lines mark it as a change to a layer, so that the
/// closing turn of that task proposes nothing more, and say where it comes from. The same
/// request gives the same one, so the forge makes no second issue.
pub fn proposal(j: &Job, send: &Value) -> Result<Value, String> {
    let place = j.layer.get().ok_or("the layer's place is not known")?;
    let mut body = send["body"].clone();
    if body["op"] != "create_issue" {
        return Err("this turn may ask the forge for a new issue only (create_issue)".into());
    }
    if body["repo"] != place.repo {
        return Err(format!(
            "this turn may open a task only in the repository of the layer: {}",
            place.repo
        ));
    }
    if body
        .get("labels")
        .is_some_and(|l| l.as_array().is_none_or(|l| !l.is_empty()))
    {
        return Err("a task for a layer takes no label: leave out --unit".into());
    }
    let text = body["body"].as_str().ok_or("the new issue has no text")?;
    let at = match &place.path {
        Some(path) => format!(" (`{path}`)"),
        None => String::new(),
    };
    body["body"] = json!(format!(
        "{MARKER}\nProposed by the architect for {}{at}, from the lines of a worker in the note `{}`.\n\n{text}",
        layer(j),
        j.items()[0].note["env"]["id"].as_str().unwrap_or_default()
    ));
    Ok(json!({"kind":WRITE,"body":body}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::{contract, example};

    /// As the bridge delivers the contract's example: with no topic and no number.
    fn distil(name: &str) -> Value {
        let mut v = example("control-seat-topic");
        v["turn_id"] = json!("20261219T111000Z-host-a-architect-1-1");
        v["role"] = json!("architect");
        v["seat"]["name"] = json!("architect");
        v["topics"] = json!([{"kind":"topic","name":"architect","repo":"hgl-ai","issue":2445}]);
        v.as_object_mut().unwrap().remove("topic");
        v["binding"].as_object_mut().unwrap().remove("number");
        v["notes"][0]["note"] = contract(&format!("roles/note.distil.v1.examples/ok/{name}.json"));
        v
    }

    fn rules() -> Value {
        json!({"context":{"core":{"repo":"wrapper","path":"docs/core.md"},
            "layers":{"reviewer":{"repo":"wrapper","path":"roles/reviewer.md"}}}})
    }

    #[test]
    fn the_architect_takes_a_distil_note_without_a_topic_and_writes_nothing() {
        for name in ["project", "role"] {
            let j = Job::parse(&distil(name)).unwrap();
            assert!(j.has_lines() && j.control() && !j.writes() && !j.escalated());
            assert_eq!(j.serves(), "architect");
            assert_eq!(
                j.copy(),
                json!({"seat":{"kind":"control","name":"architect"},"number":115900})
            );
            assert!(j.resume().is_none());
        }
        // Each note has a session directory of its own, so a run finds nothing of another's.
        let mut next = distil("role");
        next["notes"][0]["seq"] = json!(115901);
        assert_eq!(Job::parse(&next).unwrap().copy()["number"], 115901);
        let v = distil("role");
        for (path, value) in [
            ("/role", json!("designer")),
            ("/role", json!("controller")),
            ("/role", json!("implementor")),
            ("/seat/name", json!("other")),
            ("/seat/kind", json!("worker")),
            ("/target", json!({"kind":"tree","repo":"demo","issue":12})),
            (
                "/topic",
                json!({"seat":{"kind":"topic","name":"architect","repo":"demo","issue":12}}),
            ),
            ("/binding/number", json!(2)),
            ("/binding/session", json!("an-earlier-session")),
            ("/life", json!(118204)),
            ("/owed", json!({"turn":"evt-1"})),
            (
                "/notes",
                json!([v["notes"][0].clone(), v["notes"][0].clone()]),
            ),
            ("/notes/0/note/env/v", json!(2)),
            ("/notes/0/note/env/sender", json!("coordinator")),
            ("/notes/0/note/env/to", json!("other")),
            ("/notes/0/note/env/to_parts", v["seat"].clone()),
            ("/notes/0/note/env/about", json!({"repo":"demo","issue":12})),
            ("/notes/0/note/body/layer", json!("session")),
            ("/notes/0/note/body/role", Value::Null),
            ("/notes/0/note/body/lines", json!([])),
            ("/notes/0/note/body/lines", json!([{"line":"No record."}])),
        ] {
            let mut bad = v.clone();
            let (parent, key) = path.rsplit_once('/').unwrap();
            bad.pointer_mut(parent).unwrap()[key] = value.clone();
            assert!(Job::parse(&bad).is_err(), "{path} {value}");
        }
        for name in [
            "project-without-repo",
            "layer-session",
            "line-without-record",
        ] {
            let mut bad = v.clone();
            bad["notes"][0]["note"]["body"] =
                contract(&format!("roles/note.distil.v1.examples/bad/{name}.json"))["body"].take();
            assert!(Job::parse(&bad).is_err(), "{name}");
        }
    }

    #[test]
    fn a_layer_is_where_the_note_or_the_rules_place_it() {
        let found = |v: &Value, rules: &Value| place(&Job::parse(v).unwrap(), rules);
        let project = found(&distil("project"), &Value::Null).unwrap();
        assert_eq!((project.repo.as_str(), project.path), ("demo", None));
        let role = found(&distil("role"), &rules()).unwrap();
        assert_eq!(role.repo, "wrapper");
        assert_eq!(role.path.as_deref(), Some("roles/reviewer.md"));
        let mut core = distil("role");
        core["notes"][0]["note"]["body"]["layer"] = json!("core");
        let core = found(&core, &rules()).unwrap();
        assert_eq!(core.path.as_deref(), Some("docs/core.md"));
        let why = found(&distil("role"), &json!({})).unwrap_err().to_string();
        assert!(why.contains("`context.layers.reviewer`"), "{why}");
    }

    #[test]
    fn a_proposal_is_one_kind_of_write_with_its_origin() {
        let j = Job::parse(&distil("role")).unwrap();
        let body = json!({"op":"create_issue","key":"issue:1","repo":"wrapper","title":"A line",
            "body":"Read the changed tests first. (REV-3)","labels":[],
            "first_attempt":"2026-12-19T11:10:00Z"});
        let send = json!({"kind":WRITE,"body":body,"about":{"repo":"demo","issue":12}});
        assert!(proposal(&j, &send).is_err(), "no place yet");
        j.layer.set(place(&j, &rules()).unwrap()).unwrap();
        let sent = proposal(&j, &send).unwrap();
        assert_eq!(sent, proposal(&j, &send).unwrap());
        assert!(sent.get("about").is_none());
        let mut whole = body;
        whole["body"] = json!(
            "<!-- hgl-ai:layer-change -->\nProposed by the architect for the layer of the role reviewer \
             (`roles/reviewer.md`), from the lines of a worker in the note `note-0311-7c1e`.\n\n\
             Read the changed tests first. (REV-3)"
        );
        assert_eq!(sent["body"], whole);
        for (key, value, why) in [
            ("op", json!("close_issue"), "create_issue"),
            ("repo", json!("demo"), "wrapper"),
            ("labels", json!(["unit:roles"]), "--unit"),
            ("labels", json!("ready"), "--unit"),
            ("body", Value::Null, "no text"),
        ] {
            let mut bad = send.clone();
            bad["body"][key] = value;
            let got = proposal(&j, &bad).unwrap_err();
            assert!(got.contains(why), "{key}: {got}");
        }
    }

    #[test]
    fn the_prompt_has_the_layer_its_place_the_lines_and_the_command() {
        let j = Job::parse(&distil("role")).unwrap();
        j.layer.set(place(&j, &rules()).unwrap()).unwrap();
        let layer = |key, name: &str, text| base::Layer {
            key,
            name: name.into(),
            place: j.layer.get().unwrap().clone(),
            version: None,
            placed: false,
            read: text,
        };
        let sha = "a".repeat(40);
        let layers = vec![
            layer(
                Some("core"),
                "the core layer",
                Ok(base::Read::Whole {
                    commit: sha.clone(),
                    blob: "b".repeat(40),
                    text: "Core line.\n".into(),
                }),
            ),
            layer(
                None,
                "the layer of the role reviewer",
                Err("no answer".into()),
            ),
        ];
        let base = base::Base {
            layers,
            ..Default::default()
        };
        assert_eq!(base.versions(), json!({"core":sha}));
        assert!(j.base.set(base).is_ok());
        let s = prompt::lines(&j, &Limits::default());
        // The base comes first, so that its bytes are the same in every session.
        let at = |part: &str| s.find(part).unwrap_or_else(|| panic!("{part}: {s}"));
        assert!(at("Core line.") < at("You are seat") && at("You are seat") < at("REV-3"));
        assert!(at(r#""issue":2445"#) < at("You are seat"));
        for part in [
            "seat `architect` (architect)",
            "the layer of the role reviewer",
            "`roles/reviewer.md` in wrapper",
            "hgl-ai issue new",
            "hgl-ai issues find",
            "Read the changed tests first.",
            "REV-3",
            "note-0311-7c1e",
            "The text of the layer of the role reviewer is not at hand: no answer",
        ] {
            assert!(s.contains(part), "{part}: {s}");
        }
        assert!(
            !s.contains("Task thread") && !s.contains("rules set"),
            "{s}"
        );
    }
}
