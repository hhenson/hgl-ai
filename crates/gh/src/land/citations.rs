//! A cited build must describe the tree the operator would land now.
//! A projected base commit may differ from main even when the tree is identical.
use std::collections::BTreeSet;
use std::sync::LazyLock;

use hgl_ai_build_client::store;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildsLine {
    /// No `Builds:` line was present.
    Missing,
    /// `Builds: none` (no build IDs on any `Builds:` line).
    None,
    /// At least one `Builds:` line cited build IDs.
    Ids,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskCitations {
    pub ask: queue::LandAsk,
    pub builds: BuildsLine,
    pub ids: BTreeSet<String>,
    pub builds_ids: BTreeSet<String>,
}

fn builds_line_value(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let prefix = trimmed.get(..6)?;
    if !prefix.eq_ignore_ascii_case("builds") {
        return None;
    }
    trimmed[6..].trim_start().strip_prefix(':')
}

fn scan_citations(
    body: &str,
    strict: bool,
) -> Result<(BuildsLine, BTreeSet<String>, BTreeSet<String>)> {
    static ID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:[0-9]{8}-[0-9]{6}-[0-9a-f]{6}|[0-9a-f]{6})\b").unwrap()
    });
    let mut ids = BTreeSet::new();
    let mut builds_ids = BTreeSet::new();
    let mut saw_ids = false;
    let mut saw_none = false;
    for line in body.lines() {
        let lower = line.to_ascii_lowercase();
        let builds_val = builds_line_value(line);
        let builds = builds_val.is_some();
        let mut line_has_ids = false;
        for m in ID.find_iter(&lower) {
            let id = m.as_str();
            if id.len() == 22 || builds {
                ids.insert(id.to_owned());
            }
            if builds {
                builds_ids.insert(id.to_owned());
                line_has_ids = true;
            }
        }
        if let Some(val) = builds_val {
            let is_none = val
                .trim()
                .trim_end_matches('.')
                .eq_ignore_ascii_case("none");
            if strict && !line_has_ids && !is_none {
                return Err(invalid("Builds: line must cite build IDs or `none`"));
            }
            if strict && is_none && line_has_ids {
                return Err(invalid("Builds: `none` cannot be combined with build IDs"));
            }
            saw_ids |= line_has_ids;
            saw_none |= is_none;
        }
    }
    if strict && saw_none && saw_ids {
        return Err(invalid("Builds: `none` cannot be combined with build IDs"));
    }
    let builds = if saw_ids {
        BuildsLine::Ids
    } else if saw_none {
        BuildsLine::None
    } else {
        BuildsLine::Missing
    };
    Ok((builds, ids, builds_ids))
}

/// Short hashes in prose can be commits or note sequences. Only the
/// Builds field accepts abbreviated IDs. Full IDs count anywhere.
pub fn citations(body: &str) -> BTreeSet<String> {
    scan_citations(body, false)
        .expect("non-strict citation scan cannot fail")
        .1
}

pub fn from_note(note: &Note, controller: &Seat) -> Result<Option<AskCitations>> {
    if note.kind != Kind::Note
        || note.sender != *controller
        || note.recipient.as_str() != "operator"
        || !note.body.starts_with("Land:")
    {
        return Ok(None);
    }
    let ask = queue::ask(note, controller, &note.recipient)
        .ok_or_else(|| invalid("Land: expected REPO#PR head SHA matching the note target"))?;
    let (builds, ids, builds_ids) = scan_citations(&ask.body, true)?;
    Ok(Some(AskCitations {
        ask,
        builds,
        ids,
        builds_ids,
    }))
}

/// Fast check before contacting the hub or forge: a repository whose gate
/// names verdicts always requires a `Builds:` line, and `Builds: none`
/// requires `verdicts_skip_paths` to be configured.
pub fn check_builds_line(s: &Settings, parsed: &AskCitations) -> Result<()> {
    let rules = s.gate_rules(&parsed.ask.repo);
    if rules.verdicts.is_empty() {
        return Ok(());
    }
    match parsed.builds {
        BuildsLine::Missing => Err(invalid(format!(
            "refused: {}#{} requires a `Builds:` line (or `Builds: none` when verdicts are skipped)",
            parsed.ask.repo, parsed.ask.pr
        ))),
        BuildsLine::None if rules.verdicts_skip_paths.is_empty() => Err(invalid(format!(
            "refused: {}#{} requires gate build verdicts on a `Builds:` line",
            parsed.ask.repo, parsed.ask.pr
        ))),
        BuildsLine::None | BuildsLine::Ids => Ok(()),
    }
}

pub async fn verify_ask(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    parsed: &AskCitations,
) -> Result<Option<Verified>> {
    check_builds_line(s, parsed)?;
    let rules = s.gate_rules(&parsed.ask.repo);
    if rules.verdicts.is_empty() && parsed.ids.is_empty() {
        let ask = &parsed.ask;
        check_target(forge, &ask.repo, ask.pr, &ask.head).await?;
        return Ok(None);
    }
    let verdicts_needed = (!rules.verdicts.is_empty()).then_some(&rules);
    Box::pin(verify_inner(
        forge,
        s,
        bus,
        &parsed.ask.repo,
        parsed.ask.pr,
        &parsed.ask.head,
        &parsed.ids,
        Some(&parsed.builds_ids),
        parsed.builds == BuildsLine::None,
        verdicts_needed,
    ))
    .await
    .map(Some)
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
async fn confirmed_verdicts(bus: &Bus, run: &Summary) -> Result<BTreeSet<String>> {
    let mut confirmed = BTreeSet::new();
    let (Some(pr), Some(head), Some(base), Some(recipe)) =
        (run.issue, &run.head, &run.base, run.recipe_rev)
    else {
        return Ok(confirmed);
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
                confirmed.insert(name.to_owned());
                break;
            }
        }
    }
    Ok(confirmed)
}

/// Non-gate jobs need no verdict. Follow the winning run's provenance to
/// the exact builder-written bytes and reject displaced deliveries.
async fn completion_confirms(
    bus: &Bus,
    record: &RunRecord,
    revision: u64,
) -> Result<std::result::Result<(), String>> {
    let Some(proof) = &record.completion else {
        return Ok(Err("no completion proof".into()));
    };
    if record.handoff.is_some() {
        return Ok(Err("run record has a pending handoff".into()));
    }
    if proof.completion_rev == 0 {
        return Ok(Err("completion_rev is 0".into()));
    }
    if proof.completion_rev >= revision {
        return Ok(Err(format!(
            "completion_rev {} is not below run revision {revision}",
            proof.completion_rev
        )));
    }
    let key = completion_delivery_key(proof.delivery);
    let Some(entry) = bus.build_get_revision(&key, proof.completion_rev).await? else {
        return Ok(Err(format!(
            "missing completion proof at {key} rev {}",
            proof.completion_rev
        )));
    };
    if completion_digest(&entry.value) != proof.digest {
        return Ok(Err("completion digest mismatch".into()));
    }
    let Ok(completion) = serde_json::from_slice::<BuildCompletion>(&entry.value) else {
        return Ok(Err("invalid completion record JSON".into()));
    };
    // A gate job can finish successfully after losing the verdict write.
    // Only the recorded verdict can confirm such a job.
    if completion.job.verdict.is_some() {
        return Ok(Err("completion carries a job verdict".into()));
    }
    if let Err(why) = completion.check() {
        return Ok(Err(format!("invalid completion record: {why}")));
    }
    if completion.delivery != proof.delivery {
        return Ok(Err("completion delivery mismatch".into()));
    }
    if completion.summary != record.summary {
        return Ok(Err("completion summary differs from run record".into()));
    }
    let run = &completion.summary;
    if let Some(movement) = bus.build_movement(&run.id).await?
        && !movement.owns_delivery(&completion.job, &run.host, completion.delivery)
    {
        return Ok(Err("movement does not own delivery".into()));
    }
    let current = bus.build_revision(&run_key(&run.id)).await?;
    if current != revision {
        return Ok(Err(format!(
            "run record revised after completion proof ({revision} -> {current})"
        )));
    }
    Ok(Ok(()))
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
    Box::pin(verify_inner(
        forge, s, bus, repo, pr, head, ids, None, false, None,
    ))
    .await
}

#[allow(clippy::too_many_arguments)]
async fn verify_inner(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
    ids: &BTreeSet<String>,
    builds_ids: Option<&BTreeSet<String>>,
    builds_none: bool,
    gate_rules: Option<&crate::GateRules>,
) -> Result<Verified> {
    check_head(head).map_err(|_| invalid("give a full 40-hex head"))?;
    if pr == 0 {
        return Err(invalid("give the PR number"));
    }
    let main = forge.main_head(repo).await?;
    if builds_none
        && let Some(rules) = gate_rules
        && !crate::gate::skip_local_verdicts_with_forge(
            forge,
            repo,
            &main,
            head,
            &rules.verdicts_skip_paths,
        )
        .await?
    {
        return Err(invalid(format!(
            "refused: {repo}#{pr} requires gate build verdicts on a `Builds:` line (`Builds: none` is accepted only when every changed path matches `verdicts_skip_paths`)"
        )));
    }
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
    let mut confirmed = BTreeSet::new();
    let mut foreground_needs_gate = None;
    for raw_id in ids {
        let id = match resolve(raw_id, &keys) {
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
        } else {
            let clean_pass = run.tree.as_deref() == Some(tree.as_str())
                && run.status == BuildStatus::Pass
                && !run.dirty;
            let verdicts = if clean_pass {
                Box::pin(confirmed_verdicts(bus, run)).await?
            } else {
                BTreeSet::new()
            };
            if !verdicts.is_empty() {
                if builds_ids.is_none_or(|cited| cited.contains(raw_id)) {
                    confirmed.extend(verdicts);
                }
                builds.push(detail);
            } else if !run.builder_job && record.completion.is_none() {
                let on_builds_line = builds_ids.is_some_and(|cited| cited.contains(raw_id));
                if on_builds_line
                    && foreground_needs_gate.is_none()
                    && let Some(rules) = gate_rules
                {
                    foreground_needs_gate = Some(
                        !crate::gate::skip_local_verdicts_with_forge(
                            forge,
                            repo,
                            &main,
                            head,
                            &rules.verdicts_skip_paths,
                        )
                        .await?,
                    );
                }
                let advice = if on_builds_line && foreground_needs_gate == Some(true) {
                    format!("Use `hgl-ai build gate {repo} {pr}` and cite the required gate builds")
                } else {
                    format!(
                        "Use `hgl-ai build run {repo} --platform {} --head {head} --base {main} \
                         --issue {pr}` and cite the resulting build ID",
                        run.platform
                    )
                };
                errors.push(format!(
                    "{detail} foreground run has no builder job. {advice}"
                ));
            } else if !clean_pass {
                errors.push(detail);
            } else {
                match Box::pin(completion_confirms(bus, &record, entry.revision)).await? {
                    Ok(()) => builds.push(detail),
                    Err(why) => errors.push(format!(
                        "{detail} no matching builder verdict or completion: {why}"
                    )),
                }
            }
        }
    }
    if !errors.is_empty() {
        return Err(invalid(format!(
            "refused: expected tree {tree} on main {main}, stale or unverified builds: {}",
            errors.join(", ")
        )));
    }
    if !builds_none && let Some(rules) = gate_rules {
        let missing: Vec<_> = rules
            .verdicts
            .iter()
            .filter(|name| !confirmed.contains(name.as_str()))
            .map(String::as_str)
            .collect();
        if !missing.is_empty()
            && !crate::gate::skip_local_verdicts_with_forge(
                forge,
                repo,
                &main,
                head,
                &rules.verdicts_skip_paths,
            )
            .await?
        {
            return Err(invalid(format!(
                "refused: {repo}#{pr} on main {main} missing gate verdict citations for: {}",
                missing.join(", ")
            )));
        }
    }
    check_target(forge, repo, pr, head).await?;
    if forge.main_head(repo).await? != main {
        return Err(invalid(format!(
            "refused: main moved during build verification from {main}"
        )));
    }
    Ok(Verified { main, tree, builds })
}

async fn check_target(forge: &impl Forge, repo: &str, pr: u64, head: &str) -> Result<()> {
    let pull = forge.land_pull(repo, pr).await?;
    if pull.merged || pull.state != "open" || pull.base != "main" || pull.head != head {
        return Err(invalid(format!(
            "refused: {repo}#{pr} no longer open onto main at {head}"
        )));
    }
    if pull.labels.iter().any(|name| forge::is_landing_hold(name)) {
        return Err(invalid(forge::LANDING_HOLD));
    }
    Ok(())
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
        let parsed = from_note(&note, &controller).unwrap().unwrap();
        assert_eq!(parsed.ask.head, HEAD);
        assert_eq!(parsed.builds, BuildsLine::Ids);
        assert_eq!(
            parsed.ids,
            BTreeSet::from([
                ID.into(),
                "654321".into(),
                "02e064".into(),
                "20261212-160000-1c9cff".into()
            ])
        );
        assert_eq!(
            parsed.builds_ids,
            BTreeSet::from([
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
    fn land_ask_requires_a_builds_line_when_the_gate_names_verdicts() {
        let controller = Seat::new("controller").unwrap();
        let mut cfg = hgl_ai_config::Config::new("test");
        cfg.github.repos = vec!["hgl-compiler".into(), "hgl-ai".into(), "docs-only".into()];
        let mut s = Settings::from_config(&cfg).unwrap();
        s.gates.insert(
            "hgl-compiler".into(),
            hgl_ai_config::github::RepoGate {
                verdicts: vec!["linux".into(), "mac".into()],
                ..Default::default()
            },
        );
        s.gates.insert(
            "hgl-ai".into(),
            hgl_ai_config::github::RepoGate {
                verdicts: vec!["linux".into(), "mac".into()],
                verdicts_skip_paths: vec![r"^docs/".into()],
                ..Default::default()
            },
        );
        s.gates.insert("docs-only".into(), Default::default());

        let make_note = |repo: &str, pr: u64, body: String| {
            let mut note = Note::new(
                controller.clone(),
                Seat::new("operator").unwrap(),
                Kind::Note,
                body,
            );
            note.repo = Some(repo.into());
            note.issue = pr;
            note
        };

        // The two asks from hgl-ai#1542 cited six-hex suffixes in prose without a Builds: line.
        let compiler_ask = make_note(
            "hgl-compiler",
            1449,
            format!(
                "Land: hgl-compiler#1449 head {HEAD}\nReceipts clean. Builds 2333a1 and 1c9cff passed.\n"
            ),
        );
        let parsed = from_note(&compiler_ask, &controller).unwrap().unwrap();
        assert_eq!(parsed.builds, BuildsLine::Missing);
        assert!(parsed.ids.is_empty());
        assert!(check_builds_line(&s, &parsed).is_err());

        let hgl_ai_ask = make_note(
            "hgl-ai",
            1541,
            format!(
                "Land: hgl-ai#1541 head {HEAD}\nClean receipt; mac 02e064 and linux e8e233 passed.\n"
            ),
        );
        let parsed = from_note(&hgl_ai_ask, &controller).unwrap().unwrap();
        assert_eq!(parsed.builds, BuildsLine::Missing);
        assert!(parsed.ids.is_empty());
        assert!(check_builds_line(&s, &parsed).is_err());

        // Bulleted, differently-prefixed, or prose full-ID asks still lack a Builds: line.
        for body in [
            format!("Land: hgl-ai#1541 head {HEAD}\n- Builds: 02e064, e8e233\n"),
            format!("Land: hgl-ai#1541 head {HEAD}\nGate builds: 02e064, e8e233\n"),
            format!("Land: hgl-ai#1541 head {HEAD}\nEvidence {ID}\n"),
        ] {
            let parsed = from_note(&make_note("hgl-ai", 1541, body), &controller)
                .unwrap()
                .unwrap();
            assert_eq!(parsed.builds, BuildsLine::Missing);
            assert!(check_builds_line(&s, &parsed).is_err());
        }

        // Empty or non-ID Builds: lines are malformed.
        for bad in [
            format!("Land: hgl-ai#1541 head {HEAD}\nBuilds:\n"),
            format!("Land: hgl-ai#1541 head {HEAD}\nBuilds: passed\n"),
            format!("Land: hgl-ai#1541 head {HEAD}\nBuilds: none\nBuilds: 02e064\n"),
        ] {
            assert!(from_note(&make_note("hgl-ai", 1541, bad), &controller).is_err());
        }

        // Builds: none is rejected at check_builds_line when verdicts_skip_paths is empty,
        // and accepted by check_builds_line (subject to path verification) when configured.
        let none_compiler = from_note(
            &make_note(
                "hgl-compiler",
                1449,
                format!("Land: hgl-compiler#1449 head {HEAD}\nBuilds: none\n"),
            ),
            &controller,
        )
        .unwrap()
        .unwrap();
        assert_eq!(none_compiler.builds, BuildsLine::None);
        assert!(check_builds_line(&s, &none_compiler).is_err());

        let none_hgl_ai = from_note(
            &make_note(
                "hgl-ai",
                1541,
                format!("Land: hgl-ai#1541 head {HEAD}\nBuilds: none\n"),
            ),
            &controller,
        )
        .unwrap()
        .unwrap();
        assert_eq!(none_hgl_ai.builds, BuildsLine::None);
        assert!(check_builds_line(&s, &none_hgl_ai).is_ok());

        // Format compatible with the future producer in hgl-ai#1765 item 3.
        let producer = from_note(
            &make_note(
                "hgl-ai",
                1541,
                format!(
                    "Land: hgl-ai#1541 head {HEAD} onto main {HEAD}\nBuilds: linux {ID}, mac 20261212-160000-1c9cff\n"
                ),
            ),
            &controller,
        )
        .unwrap()
        .unwrap();
        assert_eq!(producer.builds, BuildsLine::Ids);
        assert_eq!(
            producer.ids,
            BTreeSet::from([ID.into(), "20261212-160000-1c9cff".into()])
        );
        assert!(check_builds_line(&s, &producer).is_ok());

        // A repository with no configured verdicts does not require a Builds: line.
        let no_verdicts = from_note(
            &make_note("docs-only", 3, format!("Land: docs-only#3 head {HEAD}\n")),
            &controller,
        )
        .unwrap()
        .unwrap();
        assert_eq!(no_verdicts.builds, BuildsLine::Missing);
        assert!(check_builds_line(&s, &no_verdicts).is_ok());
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
