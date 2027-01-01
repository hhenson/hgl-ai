//! A v5 judgement is a claim about one immutable rules revision.
use super::hub::{Bound, Tasks};
use anyhow::{Context, Result, bail, ensure};
use chrono::{NaiveDateTime, Utc};
use serde_json::Value;
use std::collections::BTreeSet;

mod evidence;
#[cfg(test)]
mod tests;
pub(super) use evidence::{identity, verify};

pub(super) const RULES: &str = "$KV.doc_rules.rules";
const NEEDS: [&str; 7] = [
    "pull-request",
    "reviewed",
    "signed",
    "no-finding",
    "merges",
    "no-hold",
    "tested",
];

fn list(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn stamp(text: &str) -> Result<NaiveDateTime> {
    Ok(NaiveDateTime::parse_from_str(text, "%Y%m%dT%H%M%SZ")?)
}

pub(super) fn known_names(land: &Value) -> Result<()> {
    for m in list(&land["members"]) {
        let mut seen = BTreeSet::new();
        for n in list(&m["judged"]["needs"])
            .iter()
            .chain(list(&m["judged"]["omitted"]))
        {
            let name = n["name"].as_str().context("missing need name")?;
            ensure!(
                NEEDS.contains(&name) && seen.insert(name),
                "PR {} unknown or repeated need {name}",
                m["pr"]
            );
        }
    }
    Ok(())
}

fn applies(row: &Value, repo: &str) -> Result<bool> {
    let Some(patterns) = row.pointer("/when/repo") else {
        return Ok(true);
    };
    for pattern in patterns.as_array().context("invalid when.repo")? {
        if hgl_ai_kit::glob(pattern.as_str().context("invalid repository glob")?, repo) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn legacy(rules: &Value, repo: &str) -> Result<()> {
    ensure!(rules.is_object(), "unreadable landing rules");
    if let Some(rows) = rules.get("flow") {
        for row in rows.as_array().context("invalid flow")? {
            ensure!(row["steps"].is_object(), "invalid flow steps");
            ensure!(
                row["steps"].get("land").is_none() || !applies(row, repo)?,
                "landing rules require a v5 mark"
            );
        }
    }
    Ok(())
}

/// A group of one proves the full gate of a train. The receiver's own settings
/// admit the repository. The rules can withdraw it or select another proof.
pub(super) fn full_train(rules: &Value, repo: &str) -> Result<()> {
    let Some(lander) = rules.get("lander") else {
        return Ok(());
    };
    let lander = lander.as_object().context("invalid lander rules")?;
    for (key, required) in [
        ("train_repositories", Value::Bool(true)),
        ("group_proof", Value::from("full")),
    ] {
        let Some(rows) = lander.get(key) else {
            continue;
        };
        let mut named = rows
            .as_object()
            .with_context(|| format!("invalid lander.{key}"))?
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(repo));
        let value = named.next().map(|(_, value)| value);
        ensure!(named.next().is_none(), "ambiguous lander.{key} for {repo}");
        ensure!(
            value.is_none_or(|v| *v == required),
            "lander.{key} for {repo} does not allow a full train gate"
        );
    }
    Ok(())
}

fn exact(field: &str, expected: Option<&Value>, received: Option<&Value>) -> Result<()> {
    if expected == received {
        return Ok(());
    }
    if let (Some(Value::Object(a)), Some(Value::Object(b))) = (expected, received) {
        for k in a.keys().chain(b.keys()) {
            if a.get(k) != b.get(k) {
                return exact(&format!("{field}.{k}"), a.get(k), b.get(k));
            }
        }
    }
    let shown = |v: Option<&Value>| v.map_or_else(|| "absent".to_owned(), Value::to_string);
    bail!(
        "{field} expected {}, received {}",
        shown(expected),
        shown(received)
    )
}

fn waiver(
    w: &Value,
    rules: &Value,
    land: &Value,
    m: &Value,
    name: &str,
    now: NaiveDateTime,
) -> Result<()> {
    let id = w["id"].as_str().context("missing waiver id")?;
    let v = &w["value"];
    let expected = rules["waivers"].get(id).with_context(|| {
        format!(
            "waiver {id} missing at rules revision {}",
            land["rules_rev"]
        )
    })?;
    exact(&format!("waiver {id}"), Some(expected), Some(v))?;
    for (key, expected) in [
        ("repo", &land["repo"]),
        ("issue", &m["issue"]),
        ("head", &m["head"]),
    ] {
        ensure!(
            v[key] == *expected,
            "waiver {id} {key} expected {expected}, received {}",
            v[key]
        );
    }
    ensure!(
        v["proof"] == name,
        "waiver {id} proof expected {name}, received {}",
        v["proof"]
    );
    ensure!(
        stamp(v["until"].as_str().context("missing deadline")?)? > now,
        "waiver {id} expired at {}",
        v["until"]
    );
    Ok(())
}

fn compare(land: &Value, rules: &Value, now: NaiveDateTime) -> Result<()> {
    let repo = land["repo"].as_str().context("missing repo")?;
    let rows = list(&rules["flow"]);
    let mut ids = BTreeSet::new();
    ensure!(
        rows.len() <= 64 && rows.iter().all(|r| ids.insert(r["id"].as_str())),
        "invalid or repeated flow row"
    );
    let members = list(&land["members"]);
    let waived = members.iter().any(|m| {
        list(&m["judged"]["needs"])
            .iter()
            .any(|n| n["name"] == "tested" && n.get("waiver").is_some())
    });
    for m in members {
        let pr = &m["pr"];
        let j = &m["judged"];
        let row = if let Some(choice) = j.get("row") {
            let mut rows = list(&rules["flow"])
                .iter()
                .filter(|r| r["id"] == choice["id"]);
            let r = rows
                .next()
                .with_context(|| format!("PR {pr} missing row {}", choice["id"]))?;
            ensure!(
                rows.next().is_none() && applies(r, repo)?,
                "PR {pr} ambiguous row or wrong when.repo for {repo}"
            );
            if let Some(when) = r["when"].as_object() {
                ensure!(
                    when.keys().all(|k| matches!(
                        k.as_str(),
                        "repo" | "labels" | "authors_within" | "authors_include" | "class" | "risk"
                    )),
                    "PR {pr} unknown row condition"
                );
            }
            let rev = r["set"]["rev"].as_u64().unwrap_or(0);
            ensure!(
                choice["rev"] == rev,
                "PR {pr} row revision expected {rev}, received {}",
                choice["rev"]
            );
            r
        } else {
            &Value::Null
        };
        let mut expected = BTreeSet::new();
        if let Some(step) = row.pointer("/steps/land") {
            for v in step["needs"].as_array().context("invalid land needs")? {
                let name = v.as_str().context("invalid need")?;
                ensure!(
                    NEEDS.contains(&name) && expected.insert(name),
                    "PR {pr} unknown or duplicate need {name}"
                );
            }
        } else {
            expected.extend(NEEDS)
        }
        let mut seen = BTreeSet::new();
        for (key, required) in [("needs", true), ("omitted", false)] {
            for n in list(&j[key]) {
                let name = n["name"].as_str().context("missing need name")?;
                ensure!(
                    NEEDS.contains(&name) && seen.insert(name),
                    "PR {pr} duplicate or unknown need {name}"
                );
                ensure!(
                    expected.contains(name) == required,
                    "PR {pr} {name} expected required={}, received {key}",
                    expected.contains(name)
                );
                if !required {
                    exact(
                        &format!("PR {pr} {name} omission set"),
                        row.get("set"),
                        n.get("set"),
                    )?;
                } else if let Some(w) = n.get("waiver") {
                    waiver(w, rules, land, m, name, now)
                        .with_context(|| format!("PR {pr} {name}"))?;
                } else {
                    ensure!(
                        n.get("proof").is_some() && !(waived && name == "tested"),
                        "PR {pr} {name} missing proof or train waiver"
                    );
                }
            }
        }
        for name in NEEDS {
            ensure!(seen.contains(name), "PR {pr} missing {name}")
        }
        match (
            waived && !expected.contains("tested"),
            j.get("tested_waiver"),
        ) {
            (true, Some(w)) => waiver(w, rules, land, m, "tested", now)
                .with_context(|| format!("PR {pr} tested"))?,
            (false, None) => {}
            _ => bail!("PR {pr} tested supporting waiver mismatch"),
        }
        if needs(m, "no-hold") {
            for (key, f) in rules["freezes"].as_object().into_iter().flatten() {
                if key.eq_ignore_ascii_case(repo) {
                    ensure!(
                        stamp(
                            f["until"]
                                .as_str()
                                .context("repository frozen indefinitely")?
                        )? <= now,
                        "PR {pr} no-hold repository frozen"
                    );
                }
            }
        }
    }
    Ok(())
}

pub(super) fn bound(member: Option<&Value>, need: &str, bounds: &[Bound], subject: &str) -> bool {
    let Some(m) = member else {
        return bounds.iter().any(|b| b.subject == subject);
    };
    list(&m["judged"]["needs"])
        .iter()
        .filter(|n| n["name"] == need)
        .any(|n| {
            list(&n["proof"]["bounds"]).iter().any(|i| {
                i.as_u64()
                    .and_then(|i| bounds.get(i as usize))
                    .is_some_and(|b| b.subject == subject)
            })
        })
}

pub(super) fn needs(member: &Value, name: &str) -> bool {
    list(&member["judged"]["needs"])
        .iter()
        .any(|n| n["name"] == name && n.get("proof").is_some())
}

impl Tasks {
    pub(in crate::receiver) fn tested(&self) -> bool {
        self.flow
            .as_ref()
            .is_none_or(|l| list(&l["members"]).iter().any(|m| needs(m, "tested")))
    }
    pub(in crate::receiver) fn check_flow(&self, bounds: &[Bound]) -> Result<()> {
        let land = self.flow.as_ref().context("missing flow mark")?;
        Self::subjects(bounds, true)?;
        ensure!(
            bounds
                .iter()
                .any(|b| b.subject == RULES && land["rules_rev"] == b.after),
            "missing exact rules revision {}",
            land["rules_rev"]
        );
        ensure!(
            bounds.iter().any(|b| b.subject == "evt.forge.pr"),
            "missing evt.forge.pr"
        );
        ensure!(
            self.tested() || land.get("gate").is_none(),
            "gate without tested"
        );
        evidence::claims(land, bounds)?;
        Ok(())
    }
}

pub(super) fn final_rules(land: &Value, rules: &Value, rev: u64) -> Result<()> {
    ensure!(
        land["rules_rev"] == rev,
        "rules_rev expected {}, received {rev}",
        land["rules_rev"]
    );
    compare(land, rules, Utc::now().naive_utc())
}

pub(super) fn unheld(land: &Value, label: &str) -> Result<()> {
    ensure!(
        !list(&land["hold_labels"]).iter().any(|s| s
            .as_str()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case(label.trim()))),
        "no-hold blocked by label {label}"
    );
    Ok(())
}
