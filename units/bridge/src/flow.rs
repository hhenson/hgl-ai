//! The implementor's Ready rule at the start of a turn.
use super::*;

/// Match the entire repository name. Each entry says whether the pattern
/// so far matches that prefix of the name.
fn matches(pattern: &str, repo: &str) -> bool {
    let name: Vec<_> = repo.chars().collect();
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

/// The rules document has passed doc.rules.v2. Only repository conditions
/// can be judged here. An unknown condition can mask a later row.
pub(super) fn select(rows: &Value, repo: &str) -> Option<Value> {
    for row in rows.as_array()? {
        let when = &row["when"];
        if let Some(patterns) = when.get("repo")
            && !patterns
                .as_array()?
                .iter()
                .any(|p| p.as_str().is_some_and(|pattern| matches(pattern, repo)))
        {
            continue;
        }
        if unknown(row) {
            return None;
        }
        if when
            .as_object()
            .is_some_and(|w| w.keys().any(|k| k != "repo"))
        {
            continue;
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
            select(&rows, "demo-a"),
            Some(json!({
                "id":"first","rev":17,"needs":["tested-alone"]
            }))
        );
        assert_eq!(
            select(&rows, "demo-ab"),
            Some(json!({
                "id":"fallback","rev":0,"needs":[]
            }))
        );
        assert_eq!(
            select(&rows, "demo"),
            Some(json!({"id":"prefix","rev":0,"needs":[]}))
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
        assert_eq!(select(&rows, "demo"), None);
        assert_eq!(select(&rows, "other").unwrap()["id"], "all");
        shown.set(&json!([]));
        assert!(shown.warning().is_none());
    }
}
