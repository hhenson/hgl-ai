//! Checks a JSON value against a schema in the words that `contracts/README.md` allows:
//! `type`, `properties`, `required`, `items`, `enum`, `const`, `pattern`, `minimum`,
//! `maximum`, `minLength`, `maxLength`, `oneOf`, `$ref` to a file under `contracts/`,
//! `description`, and `additionalProperties` with a schema, for a map. `$schema` is a
//! note. The kit takes one word more, `default`, also a note: no value is checked against
//! it and none is filled in. Nothing else is a word: a schema that uses one is refused,
//! and so is `additionalProperties: false`, since a reader ignores what it does not know.
//! No third-party validator.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use super::built;

/// The words a schema may use.
pub const WORDS: &[&str] = &[
    "type",
    "properties",
    "required",
    "items",
    "enum",
    "const",
    "pattern",
    "minimum",
    "maximum",
    "minLength",
    "maxLength",
    "oneOf",
    "$ref",
    "description",
    "default",
    "additionalProperties",
    "$schema",
];

const TYPES: &[&str] = &[
    "object", "array", "string", "integer", "number", "boolean", "null",
];

/// The schemas under the `contracts/` directories given, or those that this program was
/// built with, read once each. A `$ref` stays under them.
pub struct Schemas {
    /// `None`: the program's own.
    roots: Option<Vec<PathBuf>>,
    /// By canonical path, each of them under `roots`.
    files: HashMap<PathBuf, Arc<Value>>,
    /// The canonical path of each name that a schema was read by, letter for letter: `x`
    /// and `x/` are two names. A check asks for the same few again for every message, and
    /// on macOS each lookup costs far more than the check. A name that was refused, whose
    /// file could not be read, or that leads through a link is looked up again.
    names: HashMap<OsString, PathBuf>,
    patterns: HashMap<String, Result<regex::Regex, String>>,
    /// Whether an error's path has `*` for a key that the schema does not name.
    hide_keys: bool,
}

impl Schemas {
    pub fn new(roots: &[PathBuf]) -> Self {
        Self {
            roots: Some(roots.to_vec()),
            files: HashMap::new(),
            names: HashMap::new(),
            patterns: HashMap::new(),
            hide_keys: false,
        }
    }

    /// With `*` in an error's path for each key of a map: such a key is of the value, and
    /// the schema does not name it.
    pub(crate) fn hiding_keys(self) -> Self {
        Self {
            hide_keys: true,
            ..self
        }
    }

    /// Those that this program was built with, each under its path in the tree,
    /// `contracts/<unit>/<id>.schema.json`. No file of this host is read.
    pub fn built() -> Self {
        Self {
            roots: None,
            ..Self::new(&[])
        }
    }

    /// The one path of a file, however it is named.
    fn canonical(&self, path: &Path) -> Result<PathBuf, String> {
        match self.roots {
            Some(_) => std::fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display())),
            None => built::resolve(path),
        }
    }

    /// The schema that `name` leads to, with the one path of its file.
    fn load(&mut self, name: &Path) -> Result<(PathBuf, Arc<Value>), String> {
        if let Some(path) = self.names.get(name.as_os_str())
            && let Some(v) = self.files.get(path)
        {
            return Ok((path.clone(), v.clone()));
        }
        let path = self.canonical(name)?;
        let under = self.roots.as_ref().is_none_or(|roots| {
            let mut roots = roots.iter().filter_map(|r| std::fs::canonicalize(r).ok());
            roots.any(|r| path.starts_with(r))
        });
        if !under {
            return Err(format!("{} is not under the contracts", path.display()));
        }
        let v = match self.files.get(&path) {
            Some(v) => v.clone(),
            None => {
                let text = match self.roots {
                    Some(_) => std::fs::read_to_string(&path)
                        .map_err(|e| format!("{}: {e}", path.display()))?
                        .into(),
                    None => Cow::Borrowed(built::text(&path)?),
                };
                let v: Value =
                    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
                let v = Arc::new(v);
                self.files.insert(path.clone(), v.clone());
                v
            }
        };
        if self.is_plain(name) {
            self.names.insert(name.into(), path.clone());
        }
        Ok((path, v))
    }

    /// Whether `name` passes no link below its root, also none that a `..` leaves again. A
    /// link can lead elsewhere later, also out of the contracts.
    fn is_plain(&self, name: &Path) -> bool {
        let Some(roots) = &self.roots else {
            return true;
        };
        roots.iter().any(|root| {
            let real = std::fs::canonicalize(root).ok();
            let bases = [Some(root), real.as_ref()].into_iter().flatten();
            let mut below = bases.filter_map(|base| Some((base, name.strip_prefix(base).ok()?)));
            below.next().is_some_and(|(base, rest)| {
                let mut at = base.clone();
                rest.components().all(|part| {
                    at.push(part);
                    std::fs::symlink_metadata(&at).is_ok_and(|m| !m.is_symlink())
                })
            })
        })
    }

    /// The problems with the words of the schema in `file` and of each it refers to.
    pub fn check_words(&mut self, file: &Path) -> Vec<String> {
        let mut problems = Vec::new();
        let mut seen = Vec::new();
        self.words_of_file(file, &mut problems, &mut seen);
        problems
    }

    fn words_of_file(&mut self, file: &Path, problems: &mut Vec<String>, seen: &mut Vec<PathBuf>) {
        // By its canonical path, so that files that refer to each other end.
        let file = match self.canonical(file) {
            Ok(f) => f,
            Err(e) => return problems.push(e),
        };
        if seen.contains(&file) {
            return;
        }
        seen.push(file.clone());
        match self.load(&file) {
            Ok((_, schema)) => self.words(&schema, &file, "", problems, seen),
            Err(e) => problems.push(e),
        }
    }

    fn words(
        &mut self,
        s: &Value,
        file: &Path,
        at: &str,
        problems: &mut Vec<String>,
        seen: &mut Vec<PathBuf>,
    ) {
        let here = || format!("{}#{at}", file.display());
        let Some(map) = s.as_object() else {
            problems.push(format!("{}: a schema is an object", here()));
            return;
        };
        for (word, v) in map {
            if !WORDS.contains(&word.as_str()) {
                problems.push(format!("{}: {word:?} is not an allowed word", here()));
                continue;
            }
            if word == "$schema" && !at.is_empty() {
                problems.push(format!("{}: $schema is at the top only", here()));
                continue;
            }
            match word.as_str() {
                "properties" => match v.as_object() {
                    Some(props) => {
                        for (name, sub) in props {
                            self.words(
                                sub,
                                file,
                                &format!("{at}/properties/{name}"),
                                problems,
                                seen,
                            );
                        }
                    }
                    None => problems.push(format!("{}: properties is an object", here())),
                },
                "items" => self.words(v, file, &format!("{at}/items"), problems, seen),
                "additionalProperties" if v.is_object() => {
                    let at = format!("{at}/additionalProperties");
                    self.words(v, file, &at, problems, seen);
                }
                "additionalProperties" => problems.push(format!(
                    "{}: additionalProperties takes a schema, never {v}",
                    here()
                )),
                "oneOf" => match v.as_array() {
                    Some(all) => {
                        for (i, sub) in all.iter().enumerate() {
                            self.words(sub, file, &format!("{at}/oneOf/{i}"), problems, seen);
                        }
                    }
                    None => problems.push(format!("{}: oneOf is an array", here())),
                },
                "type" => {
                    let names: Vec<&Value> = match v {
                        Value::Array(a) => a.iter().collect(),
                        one => vec![one],
                    };
                    if names.is_empty()
                        || !names
                            .iter()
                            .all(|n| n.as_str().is_some_and(|n| TYPES.contains(&n)))
                    {
                        problems.push(format!("{}: type {v}", here()));
                    }
                }
                "required" => {
                    if !v.as_array().is_some_and(|a| a.iter().all(Value::is_string)) {
                        problems.push(format!("{}: required is a list of names", here()));
                    }
                }
                "enum" if !v.is_array() => problems.push(format!("{}: enum is an array", here())),
                "pattern" => match v.as_str() {
                    Some(p) => {
                        if let Err(e) = self.pattern(p) {
                            problems.push(format!("{}: pattern {p:?}: {e}", here()));
                        }
                    }
                    None => problems.push(format!("{}: pattern is a string", here())),
                },
                "minimum" | "maximum" if !v.is_number() => {
                    problems.push(format!("{}: {word} is a number", here()));
                }
                "minLength" | "maxLength" if !v.is_u64() => {
                    problems.push(format!("{}: {word} is a count", here()));
                }
                "$ref" => match v.as_str().map(|r| (r, self.target(file, r))) {
                    Some((r, Ok((target, whole, pointer)))) => {
                        if schema_at(&whole, &pointer).is_none() {
                            problems.push(format!("{}: $ref {r} names no schema", here()));
                        }
                        if target != file {
                            self.words_of_file(&target, problems, seen);
                        }
                    }
                    Some((_, Err(e))) => problems.push(format!("{}: {e}", here())),
                    None => problems.push(format!("{}: $ref is a string", here())),
                },
                _ => {}
            }
        }
    }

    fn pattern(&mut self, p: &str) -> Result<regex::Regex, String> {
        self.patterns
            .entry(p.to_owned())
            .or_insert_with(|| regex::Regex::new(p).map_err(|e| e.to_string()))
            .clone()
    }

    /// The file, by its canonical path, with what it holds, and the JSON pointer that `$ref`
    /// names, from the schema in `file`.
    fn target(&mut self, file: &Path, r: &str) -> Result<(PathBuf, Arc<Value>, String), String> {
        let (path, pointer) = r.split_once('#').unwrap_or((r, ""));
        let target = match path {
            "" => file.to_owned(),
            p => file.parent().unwrap_or(Path::new(".")).join(p),
        };
        let (target, whole) = self.load(&target)?;
        Ok((target, whole, pointer.to_owned()))
    }

    /// Check `value` against the schema in `file`: each error, with where it is.
    pub fn validate(&mut self, file: &Path, value: &Value) -> Vec<String> {
        let mut errors = Vec::new();
        match self.load(file) {
            Ok((_, schema)) => self.check(&schema, file, value, "", &mut errors, 0),
            Err(e) => errors.push(e),
        }
        errors
    }

    fn check(
        &mut self,
        s: &Value,
        file: &Path,
        v: &Value,
        at: &str,
        errors: &mut Vec<String>,
        depth: usize,
    ) {
        let place = || {
            if at.is_empty() {
                "/".to_owned()
            } else {
                at.to_owned()
            }
        };
        if depth > 64 {
            errors.push(format!("{}: $ref too deep", place()));
            return;
        }
        let Some(map) = s.as_object() else {
            if *s == Value::Bool(false) {
                errors.push(format!("{}: the schema is false", place()));
            }
            return;
        };
        if let Some(r) = map.get("$ref").and_then(Value::as_str) {
            match self.target(file, r) {
                Ok((target, whole, pointer)) => match schema_at(&whole, &pointer) {
                    Some(sub) => self.check(sub, &target, v, at, errors, depth + 1),
                    None => errors.push(format!("{}: $ref {r} names no schema", place())),
                },
                Err(e) => errors.push(format!("{}: {e}", place())),
            }
        }
        if let Some(t) = map.get("type") {
            let names: Vec<&str> = match t {
                Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
                one => one.as_str().into_iter().collect(),
            };
            if !names.iter().any(|n| is_type(n, v)) {
                errors.push(format!("{}: not of type {t}", place()));
                return;
            }
        }
        if let Some(c) = map.get("const")
            && !same(c, v)
        {
            errors.push(format!("{}: not {c}", place()));
        }
        if let Some(Value::Array(all)) = map.get("enum")
            && !all.iter().any(|e| same(e, v))
        {
            errors.push(format!(
                "{}: not one of {}",
                place(),
                Value::Array(all.clone())
            ));
        }
        if let Value::Object(obj) = v {
            if let Some(Value::Array(req)) = map.get("required") {
                for name in req.iter().filter_map(Value::as_str) {
                    if !obj.contains_key(name) {
                        errors.push(format!("{}: {name:?} is required", place()));
                    }
                }
            }
            let props = map.get("properties").and_then(Value::as_object);
            for (name, field) in obj {
                let (sub, name) = match props.and_then(|p| p.get(name)) {
                    Some(sub) => (sub, name.as_str()),
                    // A map: each value of a key that `properties` does not name.
                    None => match map.get("additionalProperties") {
                        Some(sub) if sub.is_object() && self.hide_keys => (sub, "*"),
                        Some(sub) if sub.is_object() => (sub, name.as_str()),
                        _ => continue,
                    },
                };
                self.check(sub, file, field, &format!("{at}/{name}"), errors, depth);
            }
        }
        if let (Value::Array(items), Some(sub)) = (v, map.get("items")) {
            for (i, item) in items.iter().enumerate() {
                self.check(sub, file, item, &format!("{at}/{i}"), errors, depth);
            }
        }
        if let Value::String(text) = v {
            let n = text.chars().count() as u64;
            if map
                .get("minLength")
                .and_then(Value::as_u64)
                .is_some_and(|m| n < m)
            {
                errors.push(format!("{}: shorter than minLength", place()));
            }
            if map
                .get("maxLength")
                .and_then(Value::as_u64)
                .is_some_and(|m| n > m)
            {
                errors.push(format!("{}: longer than maxLength", place()));
            }
            if let Some(p) = map.get("pattern").and_then(Value::as_str) {
                match self.pattern(p) {
                    Ok(re) if re.is_match(text) => {}
                    Ok(_) => errors.push(format!("{}: does not match {p:?}", place())),
                    Err(e) => errors.push(format!("{}: pattern {p:?}: {e}", place())),
                }
            }
        }
        if v.is_number() {
            let order = |bound: &str| map.get(bound).and_then(|m| compare(v, m));
            if order("minimum") == Some(std::cmp::Ordering::Less) {
                errors.push(format!("{}: below minimum", place()));
            }
            if order("maximum") == Some(std::cmp::Ordering::Greater) {
                errors.push(format!("{}: above maximum", place()));
            }
        }
        if let Some(Value::Array(all)) = map.get("oneOf") {
            let passing = all
                .iter()
                .filter(|sub| {
                    let mut e = Vec::new();
                    self.check(sub, file, v, at, &mut e, depth);
                    e.is_empty()
                })
                .count();
            if passing != 1 {
                errors.push(format!(
                    "{}: matches {passing} of oneOf, not exactly one",
                    place()
                ));
            }
        }
    }
}

/// Two JSON numbers in order, exactly: an integer against a float too.
fn compare(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let int = |v: &Value| {
        v.as_i64()
            .map(i128::from)
            .or_else(|| v.as_u64().map(i128::from))
    };
    // An integer against a float, by the float's floor, which is exact in i128.
    let against = |x: i128, f: f64| match f {
        f if f.is_nan() => None,
        f if f >= 2f64.powi(126) => Some(Less),
        f if f < -(2f64.powi(126)) => Some(Greater),
        f => match x.cmp(&(f.floor() as i128)) {
            Equal if f > f.floor() => Some(Less),
            o => Some(o),
        },
    };
    match (int(a), int(b)) {
        (Some(x), Some(y)) => Some(x.cmp(&y)),
        (Some(x), None) => against(x, b.as_f64()?),
        (None, Some(y)) => against(y, a.as_f64()?).map(std::cmp::Ordering::reverse),
        _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}

/// JSON equality, with numbers equal by value: `1` is `1.0`.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(_), Value::Number(_)) => compare(a, b) == Some(std::cmp::Ordering::Equal),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same(a, b))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, a)| y.get(k).is_some_and(|b| same(a, b)))
        }
        _ => a == b,
    }
}

fn is_type(name: &str, v: &Value) -> bool {
    match name {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "null" => v.is_null(),
        "number" => v.is_number(),
        "integer" => v.is_i64() || v.is_u64() || v.as_f64().is_some_and(|f| f.fract() == 0.0),
        _ => false,
    }
}

/// The schema that `pointer` names in `whole`: each step a keyword that holds a schema,
/// or a name or an index under one that holds several; and there an object or a boolean.
fn schema_at<'a>(whole: &'a Value, pointer: &str) -> Option<&'a Value> {
    let mut steps = pointer.split('/').skip(1);
    while let Some(step) = steps.next() {
        match step {
            "items"
            | "additionalProperties"
            | "not"
            | "if"
            | "then"
            | "else"
            | "contains"
            | "propertyNames" => {}
            "properties" | "$defs" | "definitions" | "patternProperties" | "anyOf" | "oneOf"
            | "allOf" | "prefixItems" => {
                steps.next()?;
            }
            _ => return None,
        }
    }
    whole
        .pointer(pointer)
        .filter(|n| n.is_object() || n.is_boolean())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dir(files: &[(&str, Value)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("kit-schema-{}", crate::hub::new_id()));
        for (name, v) in files {
            let p = root.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, v.to_string()).unwrap();
        }
        root
    }

    /// What was found once is not looked up again. What was refused is.
    #[test]
    fn only_a_name_that_led_to_a_schema_is_kept() {
        let root = dir(&[("a.schema.json", json!({"type": "string"}))]);
        let mut schemas = Schemas::new(std::slice::from_ref(&root));
        let a = root.join("a.schema.json");
        assert!(schemas.validate(&a, &json!("x")).is_empty());
        std::fs::remove_file(&a).unwrap();
        assert!(schemas.validate(&a, &json!("x")).is_empty());
        // The same path to `Path`, another name to the system.
        let slash = PathBuf::from(format!("{}/", a.display()));
        assert_eq!(schemas.validate(&slash, &json!("x")).len(), 1);

        let b = root.join("b.schema.json");
        std::fs::write(&b, "{").unwrap();
        assert_eq!(schemas.validate(&b, &json!("x")).len(), 1);
        std::fs::write(&b, r#"{"type":"string"}"#).unwrap();
        assert!(schemas.validate(&b, &json!("x")).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_file_replaced_by_a_link_is_checked_again() {
        let root = crate::testing::hub_process::OwnedDir::new("kit-schema").unwrap();
        let mut schemas = Schemas::new(&[root.path().to_owned()]);
        let b = root.path().join("b.schema.json");
        std::fs::write(&b, "{").unwrap();
        assert_eq!(schemas.validate(&b, &json!("x")).len(), 1);
        let outside = dir(&[("b.schema.json", json!({"type": "string"}))]);
        std::fs::remove_file(&b).unwrap();
        std::os::unix::fs::symlink(outside.join("b.schema.json"), &b).unwrap();
        let refused = schemas.validate(&b, &json!("x"));
        assert!(
            refused[0].contains("is not under the contracts"),
            "{refused:?}"
        );
    }

    /// A link that was read once is followed again, and what a schema refers to beside it is
    /// kept.
    #[cfg(unix)]
    #[test]
    fn a_name_that_leads_through_a_link_is_not_kept() {
        let text = json!({"type": "string"});
        let root = dir(&[
            ("u/a.schema.json", json!({"$ref": "../v/link.schema.json"})),
            ("u/b.schema.json", json!({"$ref": "../v/c.schema.json"})),
            ("v/c.schema.json", text.clone()),
        ]);
        let outside = dir(&[("c.schema.json", text)]);
        let link = root.join("v/link.schema.json");
        std::os::unix::fs::symlink(root.join("v/c.schema.json"), &link).unwrap();
        let mut schemas = Schemas::new(std::slice::from_ref(&root));
        let (a, b) = (root.join("u/a.schema.json"), root.join("u/b.schema.json"));
        assert!(schemas.validate(&a, &json!("x")).is_empty());
        assert!(schemas.validate(&b, &json!("x")).is_empty());
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(outside.join("c.schema.json"), &link).unwrap();
        let refused = schemas.validate(&a, &json!("x"));
        assert!(
            refused[0].contains("is not under the contracts"),
            "{refused:?}"
        );
        std::fs::remove_file(root.join("v/c.schema.json")).unwrap();
        assert!(schemas.validate(&b, &json!("x")).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_name_that_leaves_a_linked_directory_again_is_not_kept() {
        let text = json!({"type": "string"});
        let root = dir(&[
            ("u/a.schema.json", json!({"$ref": "link/../c.schema.json"})),
            ("u/c.schema.json", text.clone()),
            ("u/inner/d.schema.json", text.clone()),
        ]);
        let outside = dir(&[("c.schema.json", text), ("inner/d.schema.json", json!({}))]);
        let link = root.join("u/link");
        std::os::unix::fs::symlink(root.join("u/inner"), &link).unwrap();
        let mut schemas = Schemas::new(std::slice::from_ref(&root));
        let a = root.join("u/a.schema.json");
        assert!(schemas.validate(&a, &json!("x")).is_empty());
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(outside.join("inner"), &link).unwrap();
        let refused = schemas.validate(&a, &json!("x"));
        assert!(
            refused[0].contains("is not under the contracts"),
            "{refused:?}"
        );
    }

    #[test]
    fn the_words() {
        let root = dir(&[
            (
                "common/id.v1.schema.json",
                json!({ "type": "string", "pattern": "^[a-z0-9]+$", "minLength": 1, "maxLength": 8 }),
            ),
            (
                "u/thing.v1.schema.json",
                json!({
                    "type": "object",
                    "required": ["id", "n"],
                    "properties": {
                        "id": { "$ref": "../common/id.v1.schema.json" },
                        "n": { "type": "integer", "minimum": 0, "maximum": 9 },
                        "kind": { "enum": ["a", "b"] },
                        "v": { "const": 1, "default": 1 },
                        "tags": { "type": "array", "items": { "type": "string" } },
                        "either": { "oneOf": [{ "type": "string" }, { "type": "integer" }] }
                    }
                }),
            ),
            (
                "u/loose.v1.schema.json",
                json!({ "additionalProperties": false }),
            ),
            (
                "u/map.v1.schema.json",
                json!({ "type": "object", "properties": { "n": { "type": "string" } },
                    "additionalProperties": { "type": "integer" } }),
            ),
            (
                "u/out.v1.schema.json",
                json!({ "$ref": "../../outside.json" }),
            ),
            // Two that refer to each other by relative paths, and pointers that name
            // nothing, or no schema.
            (
                "u/a.v1.schema.json",
                json!({ "properties": { "b": { "$ref": "../u/b.v1.schema.json" } } }),
            ),
            (
                "u/b.v1.schema.json",
                json!({ "properties": { "a": { "$ref": "../u/a.v1.schema.json#/properties/b" } } }),
            ),
            (
                "u/big.v1.schema.json",
                json!({ "properties": {
                    "n": { "type": "integer", "maximum": 9007199254740993_u64 },
                    "one": { "const": 1 },
                    "e": { "enum": [1, 2] }
                } }),
            ),
            (
                "u/words.v1.schema.json",
                json!({ "properties": {
                    "t": { "type": [] },
                    "s": { "$schema": "https://json-schema.org/draft/2020-12/schema" }
                } }),
            ),
            (
                "u/lost.v1.schema.json",
                json!({ "description": "lost", "properties": {
                    "x": { "$ref": "a.v1.schema.json#/properties/c" },
                    "y": { "$ref": "#/description" }
                } }),
            ),
        ]);
        let mut s = Schemas::new(std::slice::from_ref(&root));
        let thing = root.join("u/thing.v1.schema.json");
        assert_eq!(s.check_words(&thing), Vec::<String>::new());
        let good = json!({ "id": "a1", "n": 3, "kind": "a", "v": 1, "tags": ["x"], "either": 2, "later": {} });
        assert_eq!(s.validate(&thing, &good), Vec::<String>::new());
        for bad in [
            json!({ "id": "a1" }),
            json!({ "id": "A!", "n": 1 }),
            json!({ "id": "", "n": 1 }),
            json!({ "id": "a", "n": 10 }),
            json!({ "id": "a", "n": 1.5 }),
            json!({ "id": "a", "n": 1, "kind": "c" }),
            json!({ "id": "a", "n": 1, "v": 2 }),
            json!({ "id": "a", "n": 1, "tags": [1] }),
            json!({ "id": "a", "n": 1, "either": true }),
            json!([]),
        ] {
            assert!(!s.validate(&thing, &bad).is_empty(), "{bad}");
        }
        assert_eq!(s.check_words(&root.join("u/loose.v1.schema.json")).len(), 1);
        let map = root.join("u/map.v1.schema.json");
        assert_eq!(s.check_words(&map), Vec::<String>::new());
        assert!(
            s.validate(&map, &json!({ "n": "x", "a": 1, "b": 2 }))
                .is_empty()
        );
        assert_eq!(s.validate(&map, &json!({ "n": "x", "a": "1" })).len(), 1);
        assert_eq!(s.validate(&map, &json!({ "n": 1 })).len(), 1);
        assert_eq!(s.check_words(&root.join("u/out.v1.schema.json")).len(), 1);
        assert_eq!(
            s.check_words(&root.join("u/a.v1.schema.json")),
            Vec::<String>::new()
        );
        // Numbers by value, exactly where they are integers; words in their place.
        let big = root.join("u/big.v1.schema.json");
        assert_eq!(s.check_words(&big), Vec::<String>::new());
        assert!(
            s.validate(&big, &json!({ "n": 9007199254740993_u64 }))
                .is_empty()
        );
        assert_eq!(
            s.validate(&big, &json!({ "n": 9007199254740994_u64 }))
                .len(),
            1
        );
        assert!(
            s.validate(&big, &json!({ "one": 1.0, "e": 2.0 }))
                .is_empty()
        );
        assert_eq!(s.validate(&big, &json!({ "one": 1.5 })).len(), 1);
        let (big, float) = (json!(9007199254740993_u64), json!(9007199254740992.0));
        assert_eq!(compare(&big, &float), Some(std::cmp::Ordering::Greater));
        assert_eq!(compare(&float, &big), Some(std::cmp::Ordering::Less));
        assert!(!same(&big, &float) && same(&json!(3), &json!(3.0)));
        assert_eq!(
            compare(&json!(-2), &json!(-1.5)),
            Some(std::cmp::Ordering::Less)
        );
        assert_eq!(s.check_words(&root.join("u/words.v1.schema.json")).len(), 2);
        let lost = s.check_words(&root.join("u/lost.v1.schema.json"));
        assert_eq!(lost.len(), 2, "{lost:?}");
        assert!(lost[0].ends_with("$ref a.v1.schema.json#/properties/c names no schema"));
        assert!(lost[1].ends_with("$ref #/description names no schema"));
        let lost = root.join("u/lost.v1.schema.json");
        assert_eq!(s.validate(&lost, &json!({ "y": 1 })).len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }
}
