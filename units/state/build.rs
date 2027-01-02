//! Package the event contracts with the executable. The kit's test reader
//! looks up files in a checkout, which a deployed service does not have.
//! The test programs also run without one, from a build's pack. They embed
//! every contract and example, as the kit's player reads the whole directory.
use serde_json::Value;
use sha2::{Digest, Sha256};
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

// What decides which picture the events give: a saved picture of another fold
// is not used. A source that only might matter counts, as a needless full read
// costs time and a missed one keeps a mended error. The programs' own sources
// fold nothing.
fn fold(schemas: &[u8]) -> String {
    let src = Path::new("src");
    println!("cargo:rerun-if-changed={}", src.display());
    let mut files: Vec<_> = fs::read_dir(src)
        .unwrap()
        .map(|f| f.unwrap().path())
        .filter(|f| {
            let name = f.file_name().unwrap().to_str().unwrap();
            !matches!(name, "command.rs" | "main.rs" | "program.rs" | "reading.rs")
        })
        .chain(
            ["clock", "hub", "hub/seat", "way"]
                .map(|f| Path::new("../../kit/src").join(f).with_extension("rs")),
        )
        .collect();
    files.sort();
    let mut all = Sha256::new();
    for file in files {
        println!("cargo:rerun-if-changed={}", file.display());
        all.update(Sha256::digest(fs::read(file).unwrap()));
    }
    all.update(Sha256::digest(schemas));
    // Each part that a saved picture names has it in its key, and the head must fit a
    // document. 64 bits still tell two builds apart.
    let mut fold = format!("{:x}", all.finalize());
    fold.truncate(16);
    fold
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
        } else if id.starts_with("doc.state.") || id.starts_with("override.state.v") {
            "state"
        } else if id == "doc.rules.v2" {
            "rules"
        } else if id == "doc.builder.build.v2" {
            "builder"
        } else {
            continue;
        };
        include_schema(
            &root.join(owner).join(format!("{id}.schema.json")),
            &mut schemas,
        );
    }
    let schemas = serde_json::to_vec(&schemas).unwrap();
    println!("cargo:rustc-env=HGL_STATE_FOLD={}", fold(&schemas));
    fs::write(out.join("schemas.json"), schemas).unwrap();
}
