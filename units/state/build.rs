//! Package the event contracts with the executable. The kit's test reader
//! looks up files in a checkout, which a deployed service does not have.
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

fn main() {
    println!("cargo:rerun-if-changed=unit.toml");
    let mut schemas = BTreeMap::new();
    let unit: toml::Table = toml::from_str(include_str!("unit.toml")).unwrap();
    for id in ["provides", "consumes"]
        .iter()
        .flat_map(|k| unit[*k].as_array().unwrap())
        .map(|v| v.as_str().unwrap())
    {
        let owner = if id.starts_with("evt.") {
            id.split('.').nth(1).unwrap()
        } else if matches!(id, "up.v1" | "override-record.v1") {
            "common"
        } else if id.starts_with("doc.state.") || id == "override.state.v1" {
            "state"
        } else if id == "doc.rules.v2" {
            "rules"
        } else {
            continue;
        };
        include_schema(
            &Path::new("../../contracts")
                .join(owner)
                .join(format!("{id}.schema.json")),
            &mut schemas,
        );
    }
    fs::write(
        Path::new(&env::var_os("OUT_DIR").unwrap()).join("schemas.json"),
        serde_json::to_vec(&schemas).unwrap(),
    )
    .unwrap();
}
