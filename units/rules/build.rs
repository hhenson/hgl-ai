//! Package the event contracts with the executable. The kit's test reader
//! looks up files in a checkout, which a deployed service does not have.
//! The test programs also run without one, from a build's pack. They embed
//! every contract and example, as the kit's player reads the whole directory.
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::Path,
};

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

/// The names of the fields that a schema gives its value, in each arm and through each
/// `$ref`. `schemas` has every schema by its file's name.
fn fields(schemas: &BTreeMap<&str, Value>, root: &Value, v: &Value, out: &mut BTreeSet<String>) {
    out.extend(
        v["properties"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|p| p.0.clone()),
    );
    if let Some(r) = v["$ref"].as_str() {
        let (file, pointer) = r.split_once('#').unwrap_or((r, ""));
        let root = match file.rsplit('/').next().unwrap() {
            "" => root,
            name => &schemas[name],
        };
        fields(schemas, root, root.pointer(pointer).unwrap(), out);
    }
    for arms in ["oneOf", "anyOf", "allOf"] {
        for arm in v[arms].as_array().into_iter().flatten() {
            fields(schemas, root, arm, out);
        }
    }
}

/// Each event's kind with the fields of its body, those of all its versions together.
fn events(files: &BTreeMap<String, String>) -> BTreeMap<String, BTreeSet<String>> {
    let schemas: BTreeMap<&str, Value> = files
        .iter()
        .filter(|(path, _)| path.ends_with(".schema.json"))
        .map(|(path, text)| {
            let name = path.rsplit('/').next().unwrap();
            (name, serde_json::from_str(text).unwrap())
        })
        .collect();
    let mut events: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut add = |kind: String, schema: &Value| {
        fields(&schemas, schema, schema, events.entry(kind).or_default());
    };
    for (name, schema) in schemas.iter().filter(|(name, _)| name.starts_with("evt.")) {
        let id = name.strip_suffix(".schema.json").unwrap();
        add(id.rsplit_once(".v").unwrap().0.into(), schema);
    }
    // The kit publishes these two for each unit, and their contracts are common.
    let units = files
        .keys()
        .filter_map(|path| path.strip_suffix("/hub.toml"));
    for unit in units.filter(|unit| *unit != "common") {
        for (event, body) in [("override", "override-record"), ("up", "up")] {
            let schema = &schemas[format!("{body}.v1.schema.json").as_str()];
            add(format!("evt.{unit}.{event}"), schema);
        }
    }
    events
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
    fs::write(
        out.join("events.json"),
        serde_json::to_vec(&events(&files)).unwrap(),
    )
    .unwrap();
    let mut schemas = BTreeMap::new();
    let unit: toml::Table = toml::from_str(include_str!("unit.toml")).unwrap();
    for id in ["provides", "consumes"]
        .iter()
        .flat_map(|k| unit[*k].as_array().unwrap())
        .map(|v| v.as_str().unwrap())
    {
        let owner = id.split('.').nth(1).unwrap();
        include_schema(
            &root.join(owner).join(format!("{id}.schema.json")),
            &mut schemas,
        );
    }
    // The editor classifies pair fields by the request key. A write must
    // also fit the event key before the writer can commit its document.
    let request = &schemas["req.rules.set.v2"]["properties"]["key"];
    let event = &schemas["evt.rules.changed.v2"]["properties"]["keys"]["items"];
    assert_eq!(
        request["pattern"].as_str().unwrap(),
        event["pattern"].as_str().unwrap(),
        "rules request and event key patterns must agree"
    );
    fs::write(
        out.join("schemas.json"),
        serde_json::to_vec(&schemas).unwrap(),
    )
    .unwrap();
}
