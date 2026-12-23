//! `[[forge.ready]]` of the host file: one row for each repository whose Readies
//! are taken. A row says who writes there and which label allows which paths. The
//! task, its worker and its branch come from the Ready and the hub.
use super::{Settings, branch_ok, clean_path};
use crate::adaptor::{figures::Source, followed::Followed};
use crate::invalid;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

/// In a scope's label and paths: one name, `[a-z][a-z0-9-]*`.
const UNIT: &str = "{unit}";
/// As a path: the whole repository.
const ROOT: &str = "/";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub(super) repo: String,
    pub(in crate::adaptor) writer_id: u64,
    #[serde(default)]
    scope: Vec<Scope>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    /// None: it holds for every task.
    label: Option<String>,
    paths: Vec<String>,
}

type Table = Arc<Vec<Row>>;

/// The rows in force. Each attempt reads them again.
pub(in crate::adaptor) struct Rows {
    table: Source<Table>,
    followed: Followed,
}

impl Rows {
    pub(in crate::adaptor) fn new(first: Table, file: Option<PathBuf>) -> Self {
        Self {
            table: Source::new(first, file, valid),
            followed: Followed::default(),
        }
    }

    pub(in crate::adaptor) fn following(self, followed: Followed) -> Self {
        Self { followed, ..self }
    }

    pub(in crate::adaptor) fn followed(&self) -> &Followed {
        &self.followed
    }

    /// Also why the file's rows are not the ones in force.
    pub(super) fn now(&self) -> (Table, Option<String>) {
        self.table.now()
    }

    /// The row by which an event is recorded there. None also for a repository that v3
    /// only follows, whatever row it has.
    pub(in crate::adaptor) fn of(&self, repo: &str) -> Option<Row> {
        self.listed(repo).filter(|_| !self.followed.has(repo))
    }

    /// The row in the file, also of a followed repository.
    pub(in crate::adaptor) fn listed(&self, repo: &str) -> Option<Row> {
        self.now().0.iter().find(|row| row.repo == repo).cloned()
    }
}

/// The unit's name, where `label` has the form of the scope's label.
fn unit_of<'a>(form: &str, label: &'a str) -> Option<&'a str> {
    let (before, after) = form.split_once(UNIT)?;
    let name = label.strip_prefix(before)?.strip_suffix(after)?;
    let rest = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    let first = name.bytes().next()?;
    (first.is_ascii_lowercase() && name.bytes().all(rest)).then_some(name)
}

impl Scope {
    fn problem(&self) -> Option<&'static str> {
        let label = self.label.as_deref();
        let units = label.map_or(0, |label| label.matches(UNIT).count());
        let braces = |text: &str| text.replace(UNIT, "").contains(['{', '}']);
        if label.is_some_and(|label| label.trim().is_empty()) {
            return Some("an empty label");
        }
        if units > 1 || label.is_some_and(braces) || self.paths.iter().any(|p| braces(p)) {
            return Some("braces that are not one {unit}");
        }
        if units == 0 && self.paths.iter().any(|path| path.contains(UNIT)) {
            return Some("{unit} in a path and not in its label");
        }
        let clean = |p: &String| p == ROOT || clean_path(p.strip_suffix('/').unwrap_or(p));
        if self.paths.is_empty() || !self.paths.iter().all(clean) {
            return Some("no path, or one that is not a clean relative path");
        }
        None
    }

    fn paths(&self, unit: &str) -> impl Iterator<Item = String> {
        self.paths.iter().map(move |path| path.replace(UNIT, unit))
    }
}

impl Row {
    /// The paths that these labels allow together. None of the labels has a scope,
    /// and no scope holds for every task: none.
    pub(super) fn allowed(&self, labels: &[&str]) -> BTreeSet<String> {
        let every = self.scope.iter().filter(|scope| scope.label.is_none());
        let mut paths = every
            .flat_map(|scope| scope.paths(""))
            .collect::<BTreeSet<_>>();
        for label in labels {
            let of_label = |scope: &&Scope| {
                let own = scope.label.as_deref();
                own == Some(label) && !label.contains(UNIT)
            };
            if let Some(exact) = self.scope.iter().find(of_label) {
                paths.extend(exact.paths(""));
                continue;
            }
            for scope in &self.scope {
                let form = scope.label.as_deref().unwrap_or_default();
                if let Some(unit) = unit_of(form, label) {
                    paths.extend(scope.paths(unit));
                }
            }
        }
        paths
    }
}

pub(super) fn covers(allowed: &BTreeSet<String>, path: &str) -> bool {
    clean_path(path)
        && allowed.iter().any(|own| {
            own == ROOT || path == own || (own.ends_with('/') && path.starts_with(own.as_str()))
        })
}

pub(in crate::adaptor) fn valid(cfg: &Settings) -> crate::Result<Table> {
    let mut repos = BTreeSet::new();
    let wrong = |repo: &str, why: &str| {
        Err(invalid(format!(
            "[[forge.ready]] of {}: {why}",
            repo.escape_debug()
        )))
    };
    if !cfg.ready.is_empty() && !branch_ok(&cfg.main_branch) {
        return Err(invalid("[[forge.ready]] needs a plain main_branch"));
    }
    for row in &cfg.ready {
        let repo = row.repo.as_str();
        if !cfg.repositories.contains(&row.repo) {
            return wrong(repo, "it is not in repositories");
        }
        if !repos.insert(repo) {
            return wrong(repo, "a second row; give one row its scopes");
        }
        if row.writer_id == 0 {
            return wrong(repo, "writer_id is 0");
        }
        if row.scope.is_empty() {
            return wrong(repo, "no [[forge.ready.scope]]");
        }
        let mut labels = BTreeSet::new();
        for scope in &row.scope {
            if let Some(why) = scope.problem() {
                return wrong(repo, &format!("a scope has {why}"));
            }
            if !labels.insert(&scope.label) {
                return wrong(repo, "two scopes for one label");
            }
        }
    }
    Ok(Arc::new(cfg.ready.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn settings(ready: Value) -> std::result::Result<Settings, serde_json::Error> {
        serde_json::from_value(
            json!({"hub":{"url":"u","credential":"c"},"url":"h","events":[],
            "ready":ready,"secret_file":"s","token_file":"t","api_base":"a","owner":"o",
            "repositories":["demo","other"],"main_branch":"main","review_bot":""}),
        )
    }

    fn row(scope: Value) -> Row {
        let ready = json!([{"repo":"demo","writer_id":7,"scope":scope}]);
        valid(&settings(ready).unwrap()).unwrap()[0].clone()
    }

    #[test]
    fn the_labels_of_an_issue_allow_their_paths_together() {
        let row = row(json!([
            {"label":"unit:{unit}","paths":["units/{unit}/"]},
            {"label":"unit:seat","paths":["units/seat-agy/","units/seat-codex/"]},
            {"label":"unit:kit","paths":["kit/"]},
            {"paths":["CHANGES.md"]}
        ]));
        let may = |labels: &[&str], path: &str| covers(&row.allowed(labels), path);
        assert!(may(&["unit:forge"], "units/forge/src/lib.rs"));
        assert!(!may(&["unit:forge"], "units/forge2/src/lib.rs"));
        assert!(!may(&["unit:forge"], "units/forge/../kit/lib.rs"));
        // The exact label comes before {unit}.
        assert!(may(&["unit:seat"], "units/seat-agy/x"));
        assert!(!may(&["unit:seat"], "units/seat/x"));
        assert!(may(&["unit:kit"], "kit/x"));
        assert!(!may(&["unit:kit"], "units/kit/x"));
        for path in ["kit/x", "units/forge/x"] {
            assert!(may(&["unit:kit", "ready", "unit:forge"], path));
        }
        // {unit} is one name, and no label or path of another form.
        for label in [
            "unit:",
            "unit:a/b",
            "unit:..",
            "unit:A",
            "unit:1a",
            "unit:{unit}",
            "xunit:forge",
        ] {
            assert_eq!(row.allowed(&[label]).len(), 1, "{label}");
        }
        // A scope without a label is every task's, and names one file here.
        assert!(may(&[], "CHANGES.md"));
        assert!(!may(&[], "CHANGES.md.bak"));
    }

    #[test]
    fn a_repository_without_units_can_be_allowed_whole() {
        let row = row(json!([{"paths":["/"]}]));
        let all = row.allowed(&[]);
        assert!(covers(&all, "README.md") && covers(&all, "a/b/c"));
        assert!(!covers(&all, "../x") && !covers(&all, "/etc/passwd"));
    }

    #[test]
    fn a_row_that_is_not_clear_is_refused_and_says_why() {
        let scope = json!([{"label":"unit:{unit}","paths":["units/{unit}/"]}]);
        let good = json!({"repo":"demo","writer_id":7,"scope":scope});
        for (rows, why) in [
            (json!([good, good]), "a second row"),
            (
                json!([{"repo":"x","writer_id":7,"scope":scope}]),
                "not in repositories",
            ),
            (
                json!([{"repo":"demo","writer_id":0,"scope":scope}]),
                "writer_id is 0",
            ),
            (
                json!([{"repo":"demo","writer_id":7}]),
                "no [[forge.ready.scope]]",
            ),
        ] {
            let error = valid(&settings(rows).unwrap()).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        }
        for (scopes, why) in [
            (json!([{"label":" ","paths":["a/"]}]), "empty label"),
            (json!([{"label":"a","paths":[]}]), "no path"),
            (
                json!([{"label":"a","paths":["../b/"]}]),
                "clean relative path",
            ),
            (json!([{"label":"a","paths":["/b"]}]), "clean relative path"),
            (
                json!([{"label":"a","paths":["{unit}/"]}]),
                "not in its label",
            ),
            (
                json!([{"label":"{unit}{unit}","paths":["a/"]}]),
                "not one {unit}",
            ),
            (
                json!([{"label":"a:{units}","paths":["a/"]}]),
                "not one {unit}",
            ),
            (
                json!([{"label":"a","paths":["a/"]},{"label":"a","paths":["b/"]}]),
                "two scopes",
            ),
            (json!([{"paths":["a/"]},{"paths":["b/"]}]), "two scopes"),
        ] {
            let rows = json!([{"repo":"demo","writer_id":7,"scope":scopes}]);
            let error = valid(&settings(rows).unwrap()).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        }
        // The row of one task, as before #3610.
        let old = json!([{"repo":"demo","issue":12,"bridge":"bridge.host-a","branch":"b",
            "label":"l","paths":["a/"],"writer_id":7}]);
        assert!(settings(old).is_err());
    }
}
