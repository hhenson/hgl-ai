//! Which version of `doc.state.host` the hub holds. Both have the same key, and
//! a v1 reader refuses a v2 document. So the service keeps v1 until the setting
//! `host_version` says that each reader takes v2.
use super::*;

/// The setting `host_version`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum HostVersion {
    #[default]
    V1,
    V2,
}

impl HostVersion {
    pub fn new(version: i64) -> Result<Self> {
        match version {
            1 => Ok(Self::V1),
            2 => Ok(Self::V2),
            _ => anyhow::bail!("host_version is {version}, and not 1 or 2"),
        }
    }
    pub(super) fn number(self) -> u32 {
        match self {
            Self::V1 => 1,
            Self::V2 => 2,
        }
    }
    /// The document of a host as `Fleet` keeps it, which is v1 with the
    /// bridge's whole inventory beside `trees`.
    pub(super) fn document(self, mut host: Value) -> Value {
        if self == Self::V2
            && let Some(inventory) = host["tree_inventory"].as_array()
        {
            host["trees"] = inventory.iter().map(tree).collect();
        }
        host
    }
}

/// An inventory row as v2 has it. The inventory has no paths.
fn tree(row: &Value) -> Value {
    let mut keys = vec!["key", "kind", "review", "size_bytes", "build_bytes"];
    let main = row["kind"] == "main";
    keys.push(if main { "repo" } else { "task" });
    // Seat parts there are from a turn that is over. v2 has a worker under
    // `user` only, and a `seat` only in a row of v2's own trees.
    if !main && row["seat"].is_string() {
        keys.push("seat");
    }
    let mut v = pick(row, &keys);
    // The event takes more beside a user's kind than the document does.
    let user: &[&str] = match text(&row["user"]["kind"]) {
        "build" => &["kind", "build"],
        "turn" if !main => &["kind", "seat", "turn"],
        "run" if !main => &["kind", "run"],
        _ => return v,
    };
    v["user"] = pick(&row["user"], user);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trees(inventory: Value) -> Value {
        let host = json!({"host":"host-a","folded":{"id":"e1","place":1},
            "tree_inventory":inventory,"trees":[]});
        let doc = HostVersion::V2.document(host);
        assert!(schema::accepts("doc.state.host.v2", &doc), "{doc}");
        doc["trees"].clone()
    }

    #[test]
    fn the_examples_of_v2_are_told_apart() {
        let files: BTreeMap<String, String> =
            serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/contracts.json")))
                .unwrap();
        let mut seen = [0, 0];
        for (name, text) in &files {
            let Some(name) = name.strip_prefix("state/doc.state.host.v2.examples/") else {
                continue;
            };
            let good = name.starts_with("ok/");
            let doc = serde_json::from_str(text).unwrap();
            assert_eq!(schema::accepts("doc.state.host.v2", &doc), good, "{name}");
            seen[usize::from(good)] += 1;
        }
        assert!(seen.iter().all(|&n| n > 0), "{seen:?}");
    }

    #[test]
    fn each_user_keeps_its_own_fields_alone() {
        let seat = json!({"kind":"worker","role":"debug","repo":"demo","issue":12});
        let (build, turn) = ("20261219-090500-ab12cd", "20261219T083000Z-host-a-debug-1");
        let all =
            |kind: &str| json!({"kind":kind,"seat":seat,"turn":turn,"build":build,"run":build});
        for (kind, user) in [
            ("turn", json!({"kind":"turn","seat":seat,"turn":turn})),
            ("build", json!({"kind":"build","build":build})),
            ("run", json!({"kind":"run","run":build})),
        ] {
            let mut row = json!({"key":"host-a=demo=12=debug","kind":"debug",
                "task":{"repo":"demo","issue":12},"size_bytes":9,"build_bytes":4});
            row["user"] = all(kind);
            let mut want = row.clone();
            want["user"] = user;
            // What `Fleet` adds of a turn that is over.
            row["seat"] = seat.clone();
            assert_eq!(trees(json!([row])), json!([want]), "{kind}");
        }
    }

    #[test]
    fn a_main_tree_has_no_task_and_only_a_build_as_its_user() {
        let build = json!({"kind":"build","build":"20261219-090500-ab12cd"});
        let run = json!({"kind":"run","run":"20261219-090500-ab12cd"});
        let main = json!({"key":"host-a=demo","kind":"main","repo":"demo",
            "size_bytes":9,"build_bytes":null});
        for (user, kept) in [(&build, true), (&run, false)] {
            let mut row = main.clone();
            row["user"] = user.clone();
            let mut want = main.clone();
            if kept {
                want["user"] = user.clone();
            }
            row["task"] = json!({"repo":"demo","issue":12});
            assert_eq!(trees(json!([row])), json!([want]));
        }
    }
}
