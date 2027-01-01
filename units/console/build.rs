//! Package the unit's contract schemas with the executable. The kit's test reader
//! looks up files in a checkout, which a deployed service does not have.
//! The test programs also run without one, from a build's pack. They embed
//! every contract and example, as the kit's player reads the whole directory.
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
            // One that begins with `#` is to the file itself.
            let file = v["$ref"].as_str().and_then(|r| r.split('#').next());
            refs.extend(file.filter(|f| !f.is_empty()).map(String::from));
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

fn collect(root: &Path, dir: &Path, files: &mut BTreeMap<String, String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            collect(root, &path, files);
        } else if path
            .extension()
            .is_some_and(|ext| ext == "json" || ext == "toml")
        {
            assert!(kind.is_file(), "{}: not a regular file", path.display());
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            files.insert(name.into(), fs::read_to_string(&path).unwrap());
        }
    }
}

fn main() {
    println!("cargo:rerun-if-changed=unit.toml");
    let root = Path::new("../../contracts");
    println!("cargo:rerun-if-changed={}", root.display());
    let mut files = BTreeMap::new();
    collect(root, root, &mut files);
    let out = env::var_os("OUT_DIR").unwrap();
    let out = Path::new(&out);
    fs::write(
        out.join("contracts.json"),
        serde_json::to_vec(&files).unwrap(),
    )
    .unwrap();
    // Each unit that is on the hub: a watch is of one unit's documents.
    let alive: String = files
        .iter()
        .filter(|(name, _)| name.ends_with("/hub.toml"))
        .map(|(_, text)| toml::from_str::<toml::Table>(text).unwrap())
        .filter(|hub| hub.contains_key("identity"))
        .map(|hub| format!("\"doc.{}.alive.\",", hub["unit"].as_str().unwrap()))
        .collect();
    fs::write(out.join("alive.rs"), format!("&[{alive}]")).unwrap();
    let mut schemas = BTreeMap::new();
    let unit: toml::Table = toml::from_str(include_str!("unit.toml")).unwrap();
    for id in ["provides", "consumes"]
        .iter()
        .flat_map(|k| unit[*k].as_array().unwrap())
        .map(|v| v.as_str().unwrap())
    {
        // `evt`, `doc` and `req.<unit>.<name>` are the unit's, the rest common but for the
        // value of owner's reply.
        let owner = match id.split('.').collect::<Vec<_>>()[..] {
            ["evt" | "doc" | "req", unit, ..] => unit,
            ["find-result", ..] => "owner",
            _ => "common",
        };
        include_schema(
            &root.join(owner).join(format!("{id}.schema.json")),
            &mut schemas,
        );
    }
    fs::write(
        out.join("schemas.json"),
        serde_json::to_vec(&schemas).unwrap(),
    )
    .unwrap();
}
