//! A cited build must describe the tree the operator would land now.
//! A projected base commit may differ from main even when the tree is identical.
use std::collections::BTreeSet;
use std::sync::LazyLock;

use hgl_ai_build::store;
use hgl_ai_bus::Bus;
use hgl_ai_proto::{
    Kind, Note, Seat,
    build::{
        BuildCompletion, BuildStatus, Platform, RunRecord, Summary, VerdictWord, check_build_id,
        cold_full_verdict_key, cold_verdict_key, completion_delivery_key, completion_digest,
        full_verdict_key, run_key, verdict_key,
    },
    check_head,
};
use regex::Regex;
use serde::Serialize;

use super::queue;
use crate::forge::{self, Forge};
use crate::train::history::{self, Prediction};
use crate::{Result, Settings, invalid};

/// Short hashes in prose can be commits or note sequences. Only the
/// Builds field accepts abbreviated IDs. Full IDs count anywhere.
pub fn citations(body: &str) -> BTreeSet<String> {
    static ID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:[0-9]{8}-[0-9]{6}-[0-9a-f]{6}|[0-9a-f]{6})\b").unwrap()
    });
    let mut ids = BTreeSet::new();
    for line in body.lines() {
        let lower = line.to_ascii_lowercase();
        let builds = lower
            .trim_start()
            .strip_prefix("builds")
            .is_some_and(|rest| rest.trim_start().starts_with(':'));
        for m in ID.find_iter(&lower) {
            let id = m.as_str();
            if id.len() == 22 || builds {
                ids.insert(id.to_owned());
            }
        }
    }
    ids
}

pub fn from_note(
    note: &Note,
    controller: &Seat,
) -> Result<Option<(queue::LandAsk, BTreeSet<String>)>> {
    if note.kind != Kind::Note
        || note.sender != *controller
        || note.recipient.as_str() != "operator"
        || !note.body.starts_with("Land:")
    {
        return Ok(None);
    }
    let ask = queue::ask(note, controller, &note.recipient)
        .ok_or_else(|| invalid("Land: expected REPO#PR head SHA matching the note target"))?;
    let ids = citations(&ask.body);
    Ok((!ids.is_empty()).then_some((ask, ids)))
}

fn resolve(id: &str, keys: &[String]) -> Result<String> {
    if check_build_id(id).is_ok() {
        return Ok(id.into());
    }
    if id.len() != 6 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("expected a build ID or its six-hex suffix"));
    }
    let mut found = keys
        .iter()
        .filter_map(|k| k.strip_prefix("run."))
        .filter(|k| check_build_id(k).is_ok() && k.ends_with(id));
    match (found.next(), found.next()) {
        (Some(full), None) => Ok(full.into()),
        (None, _) => Err(invalid(format!("unknown build {id}"))),
        _ => Err(invalid(format!("ambiguous build {id}, cite the full ID"))),
    }
}

#[derive(Debug, Serialize)]
pub struct Verified {
    pub main: String,
    pub tree: String,
    pub builds: Vec<String>,
}

impl Verified {
    pub fn text(&self) -> String {
        format!(
            "main {} tree {}\n{}",
            self.main,
            self.tree,
            self.builds.join("\n")
        )
    }
}

fn sha(value: Option<&str>) -> &str {
    value.filter(|v| check_head(v).is_ok()).unwrap_or("missing")
}

/// A seat may write run summaries. Use the summary to find the builder's
/// protected verdict and bind the pass, tree and build ID to that evidence.
/// The job can originate on another PR or a projected base.
async fn verdict_confirms(bus: &Bus, run: &Summary) -> Result<bool> {
    let (Some(pr), Some(head), Some(base), Some(recipe)) =
        (run.issue, &run.head, &run.base, run.recipe_rev)
    else {
        return Ok(false);
    };
    let alias = (run.platform == Platform::Macos).then_some("mac");
    for name in std::iter::once(run.platform.as_str()).chain(alias) {
        for key_for in [
            verdict_key,
            full_verdict_key,
            cold_verdict_key,
            cold_full_verdict_key,
        ] {
            let key = key_for(&run.repo, pr, name, head, base, recipe);
            if let Some(v) = Box::pin(store::recorded_verdict(bus, &key, head, base))
                .await
                .map_err(|_| invalid(format!("cannot read verdict for {}", run.id)))?
                && v.word == VerdictWord::Pass
                && v.id.as_ref() == Some(&run.id)
                && v.builder.as_ref() == Some(&run.host)
                && v.recipe == Some(recipe)
                && v.tree == run.tree
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Non-gate jobs need no verdict. Follow the winning run's provenance to
/// the exact builder-written bytes and reject displaced deliveries.
async fn completion_confirms(bus: &Bus, record: &RunRecord, revision: u64) -> Result<bool> {
    let Some(proof) = &record.completion else {
        return Ok(false);
    };
    if record.handoff.is_some() || proof.completion_rev == 0 || proof.completion_rev >= revision {
        return Ok(false);
    }
    let key = completion_delivery_key(proof.delivery);
    let Some(entry) = bus.build_get_revision(&key, proof.completion_rev).await? else {
        return Ok(false);
    };
    if completion_digest(&entry.value) != proof.digest {
        return Ok(false);
    }
    let Ok(completion) = serde_json::from_slice::<BuildCompletion>(&entry.value) else {
        return Ok(false);
    };
    // A gate job can finish successfully after losing the verdict write.
    // Only the recorded verdict can confirm such a job.
    if completion.job.verdict.is_some()
        || completion.check().is_err()
        || completion.delivery != proof.delivery
        || completion.summary != record.summary
    {
        return Ok(false);
    }
    let run = &completion.summary;
    if let Some(movement) = bus.build_movement(&run.id).await?
        && !movement.owns_delivery(&completion.job, &run.host, completion.delivery)
    {
        return Ok(false);
    }
    Ok(bus.build_revision(&run_key(&run.id)).await? == revision)
}

pub async fn verify(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
    ids: &BTreeSet<String>,
) -> Result<Verified> {
    check_head(head).map_err(|_| invalid("give a full 40-hex head"))?;
    if pr == 0 {
        return Err(invalid("give the PR number"));
    }
    let main = forge.main_head(repo).await?;
    let auth = forge::fetch_auth(forge.git_read_token(), s, repo)?;
    let dir =
        history::fetch_commits_as(&s.clone_url_for(repo), &[&main, head], auth.git_read()).await?;
    let Prediction::Clean(tree) = history::merge_tree(dir.path(), &main, head).await? else {
        return Err(invalid(format!("{repo}#{pr} conflicts with main {main}")));
    };
    let keys = if ids.iter().any(|id| id.len() == 6) {
        bus.build_keys("run.").await?
    } else {
        Vec::new()
    };
    let mut builds = Vec::new();
    let mut errors = Vec::new();
    for id in ids {
        let id = match resolve(id, &keys) {
            Ok(full) => full,
            Err(e) => {
                errors.push(e.to_string());
                continue;
            }
        };
        let Some(entry) = bus.build_get(&run_key(&id)).await? else {
            errors.push(format!("unknown build {id}"));
            continue;
        };
        let record: RunRecord = serde_json::from_slice(&entry.value)
            .map_err(|_| invalid(format!("cannot read build {id}")))?;
        let run = &record.summary;
        if run.id != id {
            errors.push(format!("{id} build summary ID differs from its key"));
            continue;
        }
        let detail = format!(
            "{id} tree {} base_sha {} {}",
            sha(run.tree.as_deref()),
            sha(run.base_sha.as_deref()),
            run.status
        );
        if run.repo != repo {
            errors.push(format!("{detail} wrong repository"));
        } else if run.tree.as_deref() != Some(tree.as_str())
            || run.status != BuildStatus::Pass
            || run.dirty
        {
            errors.push(detail);
        } else if !Box::pin(completion_confirms(bus, &record, entry.revision)).await?
            && !Box::pin(verdict_confirms(bus, run)).await?
        {
            errors.push(format!(
                "{detail} no matching builder verdict or completion"
            ));
        } else {
            builds.push(detail);
        }
    }
    if !errors.is_empty() {
        return Err(invalid(format!(
            "refused: expected tree {tree} on main {main}, stale or unverified builds: {}",
            errors.join(", ")
        )));
    }
    let pull = forge.land_pull(repo, pr).await?;
    if pull.merged || pull.state != "open" || pull.base != "main" || pull.head != head {
        return Err(invalid(format!(
            "refused: {repo}#{pr} no longer open onto main at {head}"
        )));
    }
    if forge.main_head(repo).await? != main {
        return Err(invalid(format!(
            "refused: main moved during build verification from {main}"
        )));
    }
    Ok(Verified { main, tree, builds })
}

#[cfg(test)]
mod tests {
    use super::*;
    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const ID: &str = "20261212-153000-abc123";

    #[test]
    fn land_citations_bind_the_envelope_and_read_the_whole_body() {
        let controller = Seat::new("controller").unwrap();
        let mut note = Note::new(
            controller.clone(),
            Seat::new("operator").unwrap(),
            Kind::Note,
            format!(
                "Land: demo#7 head {HEAD}, receipt seq 123456\nValidated main 09a803\nGate build on mac 42ffff\nEvidence {ID}\nBuilds: mac 654321, linux 02e064 and 20261212-160000-1c9cff.\n"
            ),
        );
        note.repo = Some("demo".into());
        note.issue = 7;
        let (ask, ids) = from_note(&note, &controller).unwrap().unwrap();
        assert_eq!(ask.head, HEAD);
        assert_eq!(
            ids,
            BTreeSet::from([
                ID.into(),
                "654321".into(),
                "02e064".into(),
                "20261212-160000-1c9cff".into()
            ])
        );
        note.issue = 8;
        assert!(from_note(&note, &controller).is_err());
        note.sender = Seat::new("w1").unwrap();
        assert!(from_note(&note, &controller).unwrap().is_none());
        note.sender = controller.clone();
        note.body = format!("Land update: demo#7 head {HEAD}. Build {ID} withdrawn.");
        assert!(from_note(&note, &controller).unwrap().is_none());
    }

    #[test]
    fn a_short_citation_must_resolve_uniquely() {
        let keys = [format!("run.{ID}"), "run.20261211-153000-abc123".into()];
        assert_eq!(resolve("abc123", &keys[..1]).unwrap(), ID);
        assert!(resolve("abc123", &keys).is_err());
        assert_eq!(resolve(ID, &keys).unwrap(), ID);
        assert!(resolve("ffee00", &keys).is_err());
    }
}
