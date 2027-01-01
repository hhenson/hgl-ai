use hgl_ai_kit::{Message, Place, testing::player::Player};
use serde_json::Value;
use std::path::PathBuf;
pub struct Examples(tempfile::TempDir);

impl Examples {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self::write(dir.path());
        Self(dir)
    }
    /// The contracts under `dir`, for the player.
    fn write(dir: &std::path::Path) {
        let files: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/examples.rs"));
        for (name, data) in files {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
        std::fs::write(dir.join("unit.toml"), include_str!("../../unit.toml")).unwrap();
        for unit in ["builder", "tester"] {
            Self::per_host(dir, unit, false);
        }
    }

    /// Whether each host has an identity of its `unit`. The tests state it and hold
    /// for the tree's rows either way (hgl-ai#2680).
    pub fn per_host(dir: &std::path::Path, unit: &str, yes: bool) {
        let file = dir.join(unit).join("hub.toml");
        let text = std::fs::read_to_string(&file).unwrap();
        let text = text
            .replace("per_host = true\n", "")
            .replace("per_host = false\n", "");
        let own = format!("identity = \"{unit}\"\n");
        assert!(text.contains(&own));
        let stated = format!("{own}per_host = {yes}\n");
        std::fs::write(&file, text.replace(&own, &stated)).unwrap();
    }
    pub fn roots(&self) -> [PathBuf; 1] {
        [self.0.path().to_owned()]
    }
    pub fn manifest(&self) -> PathBuf {
        self.0.path().join("unit.toml")
    }
}

#[allow(dead_code)]
pub fn example(p: &Player, contract: &str, file: &str) -> Value {
    p.contracts
        .examples(contract)
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.file.ends_with(file))
        .unwrap()
        .value
}

/// The builder's record of the build that `event` reports to a role. `asked` is that of
/// a saved Ready, and its request is made to match the event.
#[allow(dead_code)]
pub fn asked_build(event: &Value, asked: &Value) -> Value {
    let (body, mut about) = (&event["body"], event["env"]["about"].clone());
    let mut build = body.clone();
    build["asked"] = asked.clone();
    let request = &mut build["asked"]["request"];
    for k in [
        "id", "repo", "head", "purpose", "unit", "platform", "arch", "test", "for",
    ] {
        if let Some(v) = body.get(k) {
            request["body"][k] = v.clone();
        }
    }
    request["body"]["issue"] = about["issue"].clone();
    let env = request["env"].as_object_mut().unwrap();
    let ask = about.as_object_mut().unwrap().remove("ask").unwrap();
    env.insert("id".into(), ask);
    env.insert("about".into(), about);
    env.remove("seat_parts");
    for (seat, stamp) in [("notify", "seat"), ("notify_parts", "seat_parts")] {
        if let Some(v) = body.get(seat) {
            env.insert(stamp.into(), v.clone());
        }
    }
    build
}

#[allow(dead_code)]
pub fn message(value: &Value) -> Message {
    Message::decode(
        &serde_json::to_vec(value).unwrap(),
        Place::new("examples", 1),
    )
    .unwrap()
}
