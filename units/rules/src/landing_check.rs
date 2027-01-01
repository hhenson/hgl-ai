//! Ask the active lander about a flow edit that lets land rows cover more
//! repositories (contracts/README.md, Checking landing rules).
use crate::{
    flow,
    glob::{self, Budget},
    redact::single_line,
    schema,
    validate::map,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Answer, Draft, Hub, HubError, Message, Reply, State, hub};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const KIND: &str = "req.lander.check-rules";
/// The lander reads a landed plan per repository. An asker waits five minutes.
const WAIT_SECONDS: i64 = 60;
const LINE_BYTES: usize = 200;
/// All existing faults together, as JSON. They share the answer and its receipt with
/// the other warnings, and each of these is one message.
const FAULT_BYTES: usize = 256 * 1024;
/// The field's name and the line that counts what is left out.
const FAULT_SPARE: usize = 128;

#[derive(Deserialize)]
struct Checked {
    scope: Vec<String>,
    repositories: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    repo: String,
    existing: Vec<String>,
    introduced: Vec<String>,
    // Required by the contract, and of no consequence for the edit.
    #[serde(rename = "resolved")]
    _resolved: Vec<String>,
    unavailable: Vec<String>,
}

fn full(doc: &Value) -> impl Iterator<Item = &str> {
    map(&doc["lander"]["group_proof"])
        // A stored key such as `*` names no repository, so it exempts none.
        .filter(|(repo, proof)| hub::is_repo(repo) && *proof == "full")
        .map(|(repo, _)| repo.as_str())
}

/// Whether land rows cover a repository that they did not cover before and for which
/// the proposed document has no explicit `full`. What cannot be established is widened.
fn widens(doc: &Value, old: &Value, mut budget: Budget) -> bool {
    if doc.get("flow") == old.get("flow") {
        return false;
    }
    let before = flow::land_globs(old);
    let exempt: Vec<_> = before.into_iter().chain(full(doc)).collect();
    flow::land_globs(doc)
        .into_iter()
        .any(|pattern| glob::covers_repos(&exempt, pattern, &mut budget) != Some(true))
}

/// The repositories that the two documents alone show to be affected. The lander adds
/// those that only its own defaults tell.
fn affected<'a>(doc: &'a Value, old: &'a Value) -> BTreeSet<&'a str> {
    let compile = [doc, old].into_iter().flat_map(|side| {
        map(&side["lander"]["group_proof"])
            .filter(|(_, proof)| *proof == "compile")
            .map(|(repo, _)| repo.as_str())
    });
    let changed = ["train_repositories", "compile_ahead", "group_proof"]
        .into_iter()
        .flat_map(|field| {
            let (new, old) = (&doc["lander"][field], &old["lander"][field]);
            map(new)
                .chain(map(old))
                .filter(move |(repo, _)| new.get(repo) != old.get(repo))
                .map(|(repo, _)| repo.as_str())
        });
    // A stored key that names no repository can be in no valid answer.
    compile
        .chain(changed)
        .filter(|repo| hub::is_repo(repo))
        .collect()
}

fn snapshot(doc: &Value) -> Value {
    let sections: BTreeMap<_, _> = ["lander", "flow"]
        .into_iter()
        .filter_map(|name| Some((name, doc.get(name)?)))
        .collect();
    json!(sections)
}

fn read(m: &Message, id: &str, affected: &BTreeSet<&str>) -> Result<Vec<Row>> {
    ensure!(
        schema::accepts("check-rules-answer.v1", &m.body),
        "its reply breaks check-rules-answer.v1"
    );
    let (answered, reply) = Reply::of(&m.body).context("its reply cannot be read")?;
    ensure!(
        m.env.sender == "lander"
            && m.env.kind == hub::reply_kind(KIND)
            && m.env.v == 1
            && answered == id,
        "its reply does not fit the request"
    );
    ensure!(
        reply.state == State::Done,
        "{}",
        reply.reason.as_deref().unwrap_or("it gave no result")
    );
    let value = reply.value.context("its reply has no result")?;
    let checked: Checked =
        serde_json::from_value(value).map_err(|_| anyhow::anyhow!("its result cannot be read"))?;
    let scope: BTreeSet<_> = checked.scope.iter().map(String::as_str).collect();
    let results: BTreeSet<_> = checked
        .repositories
        .iter()
        .map(|r| r.repo.as_str())
        .collect();
    ensure!(
        scope.len() == checked.scope.len()
            && results.len() == checked.repositories.len()
            && scope == results,
        "its results do not match its scope"
    );
    if let Some(repo) = affected.difference(&scope).next() {
        anyhow::bail!("its scope lacks {repo}");
    }
    Ok(checked.repositories)
}

/// As many of the faults as `room` bytes of JSON hold, and a count of the rest.
pub fn fit(mut faults: Vec<String>, room: usize) -> Vec<String> {
    let mut left = room.min(FAULT_BYTES).saturating_sub(FAULT_SPARE);
    let kept = faults
        .iter()
        .take_while(|line| {
            // With its comma.
            let next = left.checked_sub(json!(line).to_string().len() + 1);
            left = next.unwrap_or(left);
            next.is_some()
        })
        .count();
    let more = faults.len() - kept;
    faults.truncate(kept);
    if more > 0 && room >= FAULT_SPARE {
        faults.push(format!("{more} more landing faults were there before"));
    }
    faults
}

/// Refuse the edit where the lander must be asked and finds a new fault or cannot
/// answer. The result is what it found wrong before the edit too, as warnings.
pub async fn check(h: &dyn Hub, doc: &Value, old: &Value) -> Result<Vec<String>> {
    if !widens(doc, old, Budget::new(1_000_000)) {
        return Ok(Vec::new());
    }
    let id = hub::new_id();
    let body = json!({"current":snapshot(old),"proposed":snapshot(doc)});
    let until = h.clock().now() + chrono::Duration::seconds(WAIT_SECONDS);
    let found = match h.request(Draft::new(KIND, body).id(&id), until).await {
        Ok(Answer::Reply(m)) => read(&m, &id, &affected(doc, old)),
        Ok(Answer::NoAnswer { .. }) => Err(anyhow::anyhow!("it gave no answer")),
        // The hub is away, not the lander: the store tries the edit again.
        Err(e @ HubError::Unreachable { .. }) => return Err(e.into()),
        Err(e) => Err(e.into()),
    };
    let found = found.map_err(|why| {
        anyhow::anyhow!("the lander could not check this wider landing policy: {why}")
    })?;
    for row in &found {
        if let Some(why) = row.introduced.first() {
            anyhow::bail!(
                "the lander refuses this landing policy for {}: {why}",
                row.repo
            );
        }
    }
    for row in &found {
        if let Some(why) = row.unavailable.first() {
            anyhow::bail!(
                "the lander could not check this wider landing policy for {}: {why}",
                row.repo
            );
        }
    }
    // All of them: the limit of `rules.max_warnings` is for the offers of the mix.
    Ok(found
        .iter()
        .flat_map(|row| row.existing.iter().map(move |why| (&row.repo, why)))
        .map(|(repo, why)| {
            let line = format!("landing of {repo} had this fault before: {why}");
            single_line(&line, LINE_BYTES)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn land(repo: &[&str]) -> Value {
        json!({"id":"l","when":{"repo":repo},"steps":{"land":{"needs":["tested"]}}})
    }

    #[test]
    fn faults_fit_the_room_that_is_left() {
        let faults = vec!["\\".repeat(200); 10_000];
        for room in [0, 127, 128, 1_000, 100_000, usize::MAX] {
            let kept = fit(faults.clone(), room);
            let size = json!({"landing_warnings":kept}).to_string().len();
            assert!(
                kept.is_empty() || size <= room.min(FAULT_BYTES),
                "{room}: {size}"
            );
            assert_eq!(kept.is_empty(), room < FAULT_SPARE);
        }
        assert_eq!(fit(faults[..3].to_vec(), usize::MAX), faults[..3]);
    }

    #[test]
    fn only_a_wider_coverage_without_explicit_full_needs_the_lander() {
        let any = json!({"id":"any","steps":{"land":{"needs":[]}}});
        let ready = json!({"id":"r","steps":{"ready":{"needs":[]}}});
        for (old, new, proof, asks) in [
            (json!([]), json!([land(&["hgl-*"])]), json!({}), true),
            (json!([]), json!([any]), json!({}), true),
            (json!([]), json!([ready]), json!({}), false),
            (
                json!([land(&["a"])]),
                json!([any]),
                json!({"a":"full"}),
                true,
            ),
            (json!([any]), json!([land(&["hgl-*"])]), json!({}), false),
            (
                json!([land(&["a", "b"])]),
                json!([land(&["b"])]),
                json!({}),
                false,
            ),
            (
                json!([land(&["a"])]),
                json!([land(&["a", "b"])]),
                json!({}),
                true,
            ),
            (
                json!([land(&["a"])]),
                json!([land(&["a", "b"])]),
                json!({"b":"full"}),
                false,
            ),
            (
                json!([land(&["a"])]),
                json!([land(&["a", "b"])]),
                json!({"b":"compile"}),
                true,
            ),
            // The empty string names no repository.
            (json!([land(&["?*"])]), json!([any]), json!({}), false),
            // No list of names can be all that a glob covers.
            (json!([]), json!([land(&["b*"])]), json!({"b":"full"}), true),
        ] {
            let old = json!({"flow":old});
            let new = json!({"flow":new,"lander":{"group_proof":proof}});
            assert_eq!(widens(&new, &old, Budget::new(1_000_000)), asks, "{new}");
        }
        // A stored key that is no repository's name exempts nothing.
        let new = json!({"flow":[any],"lander":{"group_proof":{"*":"full"}}});
        assert!(widens(&new, &json!({}), Budget::new(1_000_000)));
        // Coverage that the budget cannot establish is asked about.
        let old = json!({"flow":[land(&["hgl-*"])]});
        let new = json!({"flow":[land(&["hgl-a*"])]});
        assert!(!widens(&new, &old, Budget::new(1_000_000)));
        assert!(widens(&new, &old, Budget::new(0)));
    }
}
