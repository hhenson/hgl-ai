//! Package the event contracts with the executable. The kit's test reader
//! looks up files in a checkout, which a deployed service does not have.
//! A packed test program has none either, so the examples that the risk tests
//! list are embedded too.
use serde_json::Value;
use std::{collections::BTreeMap, env, fs, path::Path};

fn include_schema(path: &Path, schemas: &mut BTreeMap<String, Value>) {
    let id = path
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .strip_suffix(".schema.json")
        .unwrap();
    if schemas.contains_key(id) {
        return;
    }
    println!("cargo:rerun-if-changed={}", path.display());
    let value: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let mut refs = Vec::new();
    references(&value, &mut refs);
    schemas.insert(id.to_owned(), value);
    for r in refs {
        include_schema(&path.parent().unwrap().join(r), schemas);
    }
}

fn references(v: &Value, refs: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            if let Some(r) = v["$ref"].as_str() {
                let (file, _) = r.split_once('#').unwrap_or((r, ""));
                if !file.is_empty() {
                    refs.push(file.into());
                }
            }
            for x in m.values() {
                references(x, refs);
            }
        }
        Value::Array(a) => {
            for x in a {
                references(x, refs);
            }
        }
        _ => {}
    }
}

/// Every example in `dir` by its name, without `.json`.
fn examples(dir: &Path) -> BTreeMap<String, Value> {
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        println!("cargo:rerun-if-changed={}", path.display());
        let name = path.file_name().unwrap().to_str().unwrap();
        let name = name.strip_suffix(".json").unwrap().to_owned();
        let value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        found.insert(name, value);
    }
    found
}

/// The streams that the forge's receiver may read by sequence, as in the
/// build of `units/forge`. It refuses a mark that binds another one.
fn receiver_streams() -> Vec<String> {
    let path = "../../contracts/receiver/hub.toml";
    println!("cargo:rerun-if-changed={path}");
    let rights: toml::Table = toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    let rows = rights["access"].as_array().unwrap().iter();
    rows.filter(|row| {
        matches!(row["access"].as_str(), Some("r" | "rw"))
            && row["target"]["kind"].as_str() == Some("by-sequence")
    })
    .map(|row| row["target"]["stream"].as_str().unwrap().to_owned())
    .collect()
}

fn main() {
    println!("cargo:rerun-if-changed=unit.toml");
    let risk = examples(Path::new(
        "../../contracts/forge/doc.forge.risk.v1.examples/ok",
    ));
    let out = env::var_os("OUT_DIR").unwrap();
    let out = Path::new(&out);
    fs::write(
        out.join("risk-examples.json"),
        serde_json::to_vec(&risk).unwrap(),
    )
    .unwrap();
    let streams = format!("&{:?}", receiver_streams());
    fs::write(out.join("streams.rs"), streams).unwrap();
    let mut schemas = BTreeMap::new();
    let unit: toml::Table = toml::from_str(include_str!("unit.toml")).unwrap();
    for id in ["provides", "consumes"]
        .iter()
        .flat_map(|k| unit[*k].as_array().unwrap())
        .map(|v| v.as_str().unwrap())
    {
        // The id of a part, as `landing-attempt.v1`, does not name its directory.
        let name = format!("{id}.schema.json");
        let mut found = fs::read_dir("../../contracts")
            .unwrap()
            .map(|dir| dir.unwrap().path().join(&name))
            .filter(|path| path.is_file());
        let path = found.next().unwrap_or_else(|| panic!("no contract {id}"));
        assert!(found.next().is_none(), "two contracts {id}");
        include_schema(&path, &mut schemas);
    }
    fs::write(
        out.join("schemas.json"),
        serde_json::to_vec(&schemas).unwrap(),
    )
    .unwrap();
}
