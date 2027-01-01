//! What the chat keeps in the rules (hgl-ai#3984): the owner's ways of working, which
//! every later turn loads, and the events that wake the deputy.
use crate::{
    schema,
    validate::{map, rows, text},
};
use anyhow::{Result, ensure};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

/// The ways go whole into a turn, so they have a cap, as a layer has.
const MAX_WAYS: usize = 60;
const MAX_CHARS: usize = 200;

/// Each event that a unit publishes, with the fields of its body, from the contracts of
/// this build (build.rs).
static EVENTS: LazyLock<BTreeMap<String, BTreeSet<String>>> = LazyLock::new(|| {
    serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/events.json"))).unwrap()
});

/// A line's id as `cmd.roles.turn.v2` takes it, and the name of a row of the deputy's
/// menu: `^[A-Za-z0-9_-][A-Za-z0-9_.=-]{0,99}$`.
pub(crate) fn is_id(s: &str) -> bool {
    s.len() <= 100
        && !s.is_empty()
        && !s.starts_with(['.', '='])
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.=-".contains(c))
}

fn one_line(s: &str) -> bool {
    let breaks = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
    !s.trim().is_empty() && s.chars().count() <= MAX_CHARS && !s.contains(breaks)
}

/// Earlier versions stored both sections with their shape alone checked. So a stored row
/// stays until it is corrected or removed, and blocks no other change. This goes before
/// the check of the shape, which gives no reason.
pub fn check(doc: &Value, old: &Value) -> Result<()> {
    let max_ways = crate::operating::count(doc, "max_ways", MAX_WAYS);
    ways(&doc["ways"], &old["ways"], max_ways)?;
    wakes(&doc["wakes"], &old["wakes"])
}

fn ways(new: &Value, old: &Value, max_ways: usize) -> Result<()> {
    let count = map(new).count();
    ensure!(
        count <= max_ways.max(map(old).count()),
        "at most {max_ways} ways of working, not {count}: take one back first"
    );
    let roles = &schema::sections()["ways"]["additionalProperties"]["properties"]["roles"];
    for (id, way) in map(new).filter(|(id, way)| old.get(id.as_str()) != Some(*way)) {
        ensure!(is_id(id), "invalid id of a way of working: {id}");
        ensure!(
            one_line(text(&way["text"])),
            "text must be one line of 1 to {MAX_CHARS} characters: ways.{id}"
        );
        ensure!(
            rows(&way["roles"]).next().is_some(),
            "a way of working needs a role: ways.{id}"
        );
        for role in rows(&way["roles"]) {
            ensure!(
                rows(&roles["items"]["enum"]).any(|known| known == role),
                "no such role: ways.{id} names {}",
                text(role)
            );
        }
    }
    Ok(())
}

fn wakes(new: &Value, old: &Value) -> Result<()> {
    for (i, row) in rows(&new["rows"]).enumerate() {
        if rows(&old["rows"]).any(|stored| stored == row) {
            continue;
        }
        let event = text(&row["event"]);
        let Some(fields) = EVENTS.get(event) else {
            anyhow::bail!("no such event: wakes.rows[{i}] names {event}");
        };
        for (field, _) in map(&row["when"]) {
            ensure!(
                fields.contains(field),
                "{event} has no such field: wakes.rows[{i}] names {field}"
            );
        }
        ensure!(
            row["stage"] != "instead" || !takes_p1(event, &row["when"]),
            "a p1 question never waits: wakes.rows[{i}] cannot have the stage instead"
        );
    }
    Ok(())
}

/// Whether a row takes some p1 question, a role's or the release unit's. Only its type
/// and its priority tell: another field can have any value in one.
fn takes_p1(event: &str, when: &Value) -> bool {
    let takes = |field: &str, value: &str| {
        when.get(field)
            .is_none_or(|values| rows(values).any(|v| v == value))
    };
    event.ends_with(".question") && takes("type", "ask") && takes("priority", "p1")
}

/// The ways as lines for a person.
pub fn lines(ways: &Value) -> String {
    let lines: Vec<_> = map(ways)
        .map(|(id, way)| {
            let roles: Vec<_> = rows(&way["roles"]).map(text).collect();
            let thread = way["thread"]
                .as_str()
                .map_or_else(String::new, |t| format!(" [{t}]"));
            format!(
                "{id} ({}): {}{thread}",
                roles.join(", "),
                text(&way["text"])
            )
        })
        .collect();
    if lines.is_empty() {
        return "no ways of working".into();
    }
    lines.join("\n")
}
