//! Package the unit's contract schemas with the executable. The kit's test reader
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
                // One of the same file has no path.
                let file = r.split('#').next().filter(|file| !file.is_empty());
                refs.extend(file.map(String::from));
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
    let root = Path::new("../../contracts");
    println!("cargo:rerun-if-changed={}", root.display());
    let out = env::var_os("OUT_DIR").unwrap();
    let out = Path::new(&out);
    let mut schemas = BTreeMap::new();
    let unit: toml::Table = toml::from_str(include_str!("unit.toml")).unwrap();
    let named = ["provides", "consumes"]
        .iter()
        .flat_map(|k| unit[*k].as_array().unwrap())
        .map(|v| v.as_str().unwrap());
    // Not yet in `provides` (README.md, "Requests").
    for id in named.chain(["req.release.run.v1", "override.release.v4"]) {
        // Under the contracts of the unit that it names, `doc.<unit>.…`. A part names none.
        let file = format!("{id}.schema.json");
        let mut units = fs::read_dir(root).unwrap().map(|e| e.unwrap().path());
        let of = units.find(|unit| unit.join(&file).is_file());
        include_schema(
            &of.unwrap_or_else(|| panic!("{id}")).join(file),
            &mut schemas,
        );
    }
    fs::write(
        out.join("schemas.json"),
        serde_json::to_vec(&schemas).unwrap(),
    )
    .unwrap();
}
