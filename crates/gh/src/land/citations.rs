//! A cited build must describe the tree the operator would land now.
//! A projected base commit may differ from main even when the tree is identical.
use std::collections::BTreeSet;
use std::sync::LazyLock;

use hgl_ai_build::store;
use hgl_ai_bus::Bus;
use hgl_ai_proto::{
    Kind, Note, Seat,
    build::{BuildStatus, check_build_id},
    check_head,
};
use regex::Regex;
use serde::Serialize;

use super::queue;
use crate::forge::{self, Forge};
use crate::train::history::{self, Prediction};
use crate::{Result, Settings, invalid};

/// Full build IDs anywhere in the ask. Also accept the operator's six-hex
/// shorthand. A bare decimal number outside a build line can be a note sequence.
pub fn citations(body: &str) -> BTreeSet<String> {
    static ID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:[0-9]{8}-[0-9]{6}-[0-9a-f]{6}|[0-9a-f]{6})\b").unwrap()
    });
    let mut ids = BTreeSet::new();
    for line in body.lines() {
        let lower = line.to_ascii_lowercase();
        let mut builds = false;
        let mut from = 0;
        for m in ID.find_iter(&lower) {
            let before = &lower[from..m.start()];
            from = m.end();
            builds |= ["build", "gate", "linux", "mac", "windows"]
                .iter()
                .any(|w| before.contains(w));
            let id = m.as_str();
            if id.len() == 6
                && id.bytes().all(|b| b.is_ascii_digit())
                && (before.ends_with('#') || before.trim_end().ends_with("seq"))
            {
                continue;
            }
            if id.len() == 22
                || builds
                || (id.bytes().any(|b| b.is_ascii_alphabetic())
                    && id.bytes().any(|b| b.is_ascii_digit()))
            {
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
    if pr == 0 || ids.is_empty() {
        return Err(invalid("give the PR number and cited build IDs"));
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
        let Some(run) = store::run_get(bus, &id)
            .await
            .map_err(|_| invalid(format!("cannot read build {id}")))?
        else {
            errors.push(format!("unknown build {id}"));
            continue;
        };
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
                "Land: demo#7 head {HEAD}, receipt seq 123456\nBuilds: mac `{ID}`, linux 02e064 and 20261212-160000-1c9cff.\n"
            ),
        );
        note.repo = Some("demo".into());
        note.issue = 7;
        let (ask, ids) = from_note(&note, &controller).unwrap().unwrap();
        assert_eq!(ask.head, HEAD);
        assert_eq!(
            ids,
            BTreeSet::from([ID.into(), "02e064".into(), "20261212-160000-1c9cff".into()])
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
