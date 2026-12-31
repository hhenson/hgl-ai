//! A landing and the results of its artifact, from the examples of the contracts. The unit
//! tests and the integration tier both play them.
use hgl_ai_kit::Hub;
use serde_json::{Value, json};

pub fn example(file: &str) -> Value {
    let path = format!("../../contracts/{file}.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// `evt.lander.landed` with these rows of units, on this `main`: its body, and what it is
/// about.
pub fn landed(previous: &str, head: &str, units: Value) -> (Value, Value) {
    let mut landed = example("lander/evt.lander.landed.v1.examples/ok/by-rules");
    for key in ["resulting_main", "merge_commit"] {
        landed["body"]["merge"][key] = json!(head);
    }
    landed["body"]["merge"]["previous_main"] = json!(previous);
    landed["body"]["units"] = units;
    (landed["body"].take(), landed["env"]["about"].take())
}

/// The record of a passed artifact build that this landing asked for.
pub fn built(unit: &str, head: &str, id: &str, landing: &str) -> Value {
    let mut b =
        example("builder/evt.builder.built.v1.examples/ok/gate-pass-retried")["body"].take();
    let asked = "builder/doc.builder.build.v2.examples/ok/queued-artifact-from-landed";
    b["asked"] = example(asked)["asked"].take();
    b["asked"]["event"]["id"] = json!(landing);
    b["id"] = json!(id);
    b["unit"] = json!(unit);
    b["purpose"] = json!("artifact");
    for key in ["head", "version", "base_sha"] {
        b[key] = json!(head);
    }
    for key in ["id", "unit", "head"] {
        b["asked"]["event"]["body"][key] = b[key].clone();
    }
    b
}

/// What the builder adds as it takes the landing: its place. A record made from another one
/// can have that of another landing.
pub async fn take(hub: &dyn Hub, build: &mut Value) {
    let Some(landing) = build["asked"]["event"]["id"].as_str() else {
        return;
    };
    let landing = hub.fetch(landing).await.unwrap();
    let build = build.as_object_mut().unwrap();
    build.remove("landing_seq");
    if let Some(m) = landing {
        build.insert("landing_seq".into(), json!(m.place.seq));
    }
}

/// The record of the passed release tests of that build.
pub fn tested(unit: &str, head: &str, build: &str, run: &str) -> Value {
    let mut v = example("tester/evt.tester.verdict.v1.examples/ok/gate-pass")["body"].take();
    v.as_object_mut().unwrap().remove("word");
    v["asked"] = example("tester/doc.tester.run.v1.examples/ok/release-replaced")["asked"].take();
    v["id"] = json!(run);
    v["unit"] = json!(unit);
    v["purpose"] = json!("artifact");
    v["build"] = json!(build);
    for key in ["head", "base_sha"] {
        v[key] = json!(head);
    }
    for key in ["unit", "purpose", "build"] {
        v["asked"]["event"][key] = v[key].clone();
    }
    v
}

/// How a record goes to the hub.
pub struct Sent {
    pub unit: &'static str,
    pub event: &'static str,
    pub schema: &'static str,
    /// The name of the document.
    pub name: String,
    /// The body of the event.
    pub body: Value,
}

pub fn sent(doc: &Value) -> Sent {
    let (unit, event, kind, schema) = if doc["kind"] == "release" {
        ("tester", "verdict", "run", "doc.tester.run.v1")
    } else {
        ("builder", "built", "build", "doc.builder.build.v2")
    };
    let mut body = doc.clone();
    for key in ["asked", "files", "landing_seq"] {
        body.as_object_mut().unwrap().remove(key);
    }
    if unit == "tester" {
        body["word"] = body["status"].clone();
    }
    Sent {
        unit,
        event,
        schema,
        name: format!("doc.{unit}.{kind}.{}", doc["id"].as_str().unwrap()),
        body,
    }
}
