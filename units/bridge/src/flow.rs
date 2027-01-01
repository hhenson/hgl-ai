//! The implementor's Ready rule at the start of a turn.
use super::*;

/// Match the entire name. Each entry says whether the pattern
/// so far matches that prefix of the name.
fn matches(pattern: &str, text: &str) -> bool {
    let name: Vec<_> = text.chars().collect();
    let mut prefixes = vec![false; name.len() + 1];
    prefixes[0] = true;
    for ch in pattern.chars() {
        if ch == '*' {
            for i in 1..prefixes.len() {
                prefixes[i] |= prefixes[i - 1];
            }
        } else {
            for i in (0..name.len()).rev() {
                prefixes[i + 1] = prefixes[i] && (ch == '?' || ch == name[i]);
            }
            prefixes[0] = false;
        }
    }
    prefixes[name.len()]
}

fn unknown(row: &Value) -> bool {
    row["when"].as_object().is_some_and(|when| {
        when.keys().any(|key| {
            !matches!(
                key.as_str(),
                "repo" | "class" | "risk" | "labels" | "authors_within" | "authors_include"
            )
        })
    })
}

/// As in lander's review facts, conflicting or invalid grades are unknown.
fn grade<'a>(labels: &[Value], scope: &str, allowed: &[&'a str]) -> Option<&'a str> {
    let mut values = labels
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|label| label.split_once(':'))
        .filter_map(|(key, value)| key.eq_ignore_ascii_case(scope).then_some(value));
    let first = values.next()?;
    let &name = allowed
        .iter()
        .find(|name| first.eq_ignore_ascii_case(name))?;
    values
        .all(|value| value.eq_ignore_ascii_case(name))
        .then_some(name)
}

fn any(patterns: &Value, name: &str) -> bool {
    patterns
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|pattern| matches(pattern, name))
}

fn applies(when: &Value, repo: &str) -> bool {
    when.get("repo").is_none_or(|patterns| any(patterns, repo))
}

pub(super) async fn for_task(bus: &Bus, rows: &Value, task: &Value) -> Result<Option<Value>> {
    let Some(repo) = task["repo"].as_str() else {
        return Ok(None);
    };
    // An earlier unconditional choice must not depend on task state.
    let needs_task = rows
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| &row["when"])
        .find(|when| {
            applies(when, repo)
                && when.get("authors_include").is_none()
                && when.get("authors_within").is_none()
        })
        .is_some_and(|when| {
            ["class", "risk", "labels"]
                .iter()
                .any(|k| when.get(*k).is_some())
        });
    if !needs_task {
        return Ok(select(rows, repo, None));
    }
    let token = kit::hub::key_token(repo).map_err(anyhow::Error::msg)?;
    let issue = task["issue"].as_u64().context("no issue")?;
    let key = format!("doc.state.task.{token}.{issue}");
    let Some(doc) = bus.hub.doc_get(&key).await? else {
        return Ok(None);
    };
    ensure!(
        doc.value["repo"] == repo && doc.value["issue"] == issue,
        "wrong task in {key}"
    );
    Ok(select(
        rows,
        repo,
        doc.value["labels"].as_array().map(Vec::as_slice),
    ))
}

fn select(rows: &Value, repo: &str, labels: Option<&[Value]>) -> Option<Value> {
    let class = labels.and_then(|l| grade(l, "complexity", &["simple", "standard", "complex"]));
    let risk = labels.and_then(|l| grade(l, "risk", &["low", "ordinary", "sensitive"]));
    'rows: for row in rows.as_array()? {
        let when = &row["when"];
        if !applies(when, repo) {
            continue;
        }
        if unknown(row) {
            return None;
        }
        if when.get("authors_include").is_some() || when.get("authors_within").is_some() {
            continue;
        }
        let mut uncertain = false;
        if let Some(patterns) = when.get("labels") {
            match labels {
                None => uncertain = true,
                Some(names)
                    if !names
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|l| any(patterns, l)) =>
                {
                    continue;
                }
                _ => {}
            }
        }
        for (key, grade) in [("class", class), ("risk", risk)] {
            if let Some(patterns) = when.get(key) {
                match grade {
                    Some(name) if !any(patterns, name) => continue 'rows,
                    None if !patterns.as_array()?.iter().any(|p| p == "unknown") => {
                        uncertain = true
                    }
                    _ => {}
                }
            }
        }
        // An unresolved earlier row masks a more permissive fallback.
        if uncertain {
            return None;
        }
        let rev = row["set"]["rev"].as_u64().unwrap_or(0);
        let needs = match row["steps"].get("ready") {
            Some(ready) => ready.get("needs")?.clone(),
            None => json!(["tested-alone"]),
        };
        return Some(json!({"id":row["id"],"rev":rev,"needs":needs}));
    }
    None
}

/// Health reports conditions outside the contract until the rules change.
#[derive(Clone, Default)]
pub(super) struct Shown(Arc<Mutex<Option<String>>>);

impl Shown {
    pub fn set(&self, rows: &Value) {
        let row = rows
            .as_array()
            .and_then(|rows| rows.iter().find(|r| unknown(r)));
        *self.0.lock().unwrap() = row.map(|r| {
            format!(
                "Flow row {} has an unknown condition. Affected turns use today's needs.",
                r["id"]
            )
        });
    }

    pub fn warning(&self) -> Option<kit::Check> {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .map(|why| kit::Check::warn("flow", why, "Check the conditions in the flow rules"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_applicable_row_supplies_its_own_revision_and_ready_needs() {
        let labels = [json!("complexity:standard"), json!("risk:low")];
        let rows = json!([
            {"id":"prefix","when":{"repo":["demo"]},"steps":{"ready":{"needs":[]}}},
            {"id":"class","when":{"class":["small"]},"steps":{}},
            {"id":"risk","when":{"risk":["unknown"]},"steps":{}},
            {"id":"label","when":{"labels":["urgent"]},"steps":{}},
            {"id":"authors","when":{"authors_include":["*"]},"steps":{}},
            {"id":"first","when":{"repo":["other","d?m*-?"]},"steps":{"join":{"needs":[]}},
                "set":{"rev":17,"at":"20261229T050000Z","by":"operator","reason":"example"}},
            {"id":"fallback","steps":{"ready":{"needs":[]}}}
        ]);
        assert_eq!(
            select(&rows, "demo-a", Some(&labels)),
            Some(json!({
                "id":"first","rev":17,"needs":["tested-alone"]
            }))
        );
        assert_eq!(
            select(&rows, "demo-ab", Some(&labels)),
            Some(json!({
                "id":"fallback","rev":0,"needs":[]
            }))
        );
        assert_eq!(
            select(&rows, "demo", Some(&labels)),
            Some(json!({"id":"prefix","rev":0,"needs":[]}))
        );
    }

    #[test]
    fn issue_grades_and_labels_must_all_match_the_same_row() {
        let rows = json!([
            {"id":"urgent","when":{"repo":["d*"],"class":["simple","comp*"],
                "risk":["l?w"],"labels":["urgent","unit:b*"]},"steps":{"ready":{"needs":[]}}},
            {"id":"unknown","when":{"risk":["unknown"]},"steps":{}},
            {"id":"fallback","steps":{}}
        ]);
        let mut labels = json!(["Complexity:Complex", "risk:LOW", "other", "unit:bridge"]);
        let pick = |labels: &Value| select(&rows, "demo", labels.as_array().map(Vec::as_slice));
        assert_eq!(pick(&labels).unwrap()["id"], "urgent");
        labels[3] = json!("xunit:bridge");
        assert_eq!(pick(&labels).unwrap()["id"], "fallback");
        labels[1] = json!("risk:invalid");
        assert_eq!(pick(&labels).unwrap()["id"], "unknown");
        labels[3] = json!("urgent");
        assert_eq!(pick(&labels), None);
        let conflict = json!(["risk:low", "risk:sensitive"]);
        assert_eq!(pick(&conflict).unwrap()["id"], "unknown");
        assert_eq!(select(&Value::Null, "demo", None), None);
    }

    #[test]
    fn only_known_empty_labels_rule_out_a_protected_label() {
        let rows = json!([
            {"id":"protected","when":{"labels":["protected"]},"steps":{}},
            {"id":"fallback","steps":{"ready":{"needs":[]}}}
        ]);
        assert_eq!(select(&rows, "demo", None), None);
        assert_eq!(
            select(&rows, "demo", Some(&[])).unwrap()["needs"],
            json!([])
        );
        assert_eq!(
            select(&rows, "demo", Some(&[json!("protected")])).unwrap()["id"],
            "protected"
        );
    }

    #[test]
    fn an_unknown_condition_uses_todays_needs_and_warns_until_replaced() {
        let rows = json!([
            {"id":"future","when":{"repo":["demo"],"future":["*"]},"steps":{}},
            {"id":"all","steps":{"ready":{"needs":[]}}}
        ]);
        let shown = Shown::default();
        shown.set(&rows);
        assert!(shown.warning().unwrap().detail.contains("future"));
        assert_eq!(select(&rows, "demo", None), None);
        assert_eq!(select(&rows, "other", None).unwrap()["id"], "all");
        shown.set(&json!([]));
        assert!(shown.warning().is_none());
    }
}
