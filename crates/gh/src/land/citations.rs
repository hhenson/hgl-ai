//! A cited build must describe the tree the operator would land now.
//! A projected base commit may differ from main even when the tree is identical.
use std::collections::BTreeSet;
use std::sync::LazyLock;

use hgl_ai_build_client::store::{self, rerun::completion_confirms};
use hgl_ai_bus::Bus;
use hgl_ai_proto::{
    Kind, Note, Seat,
    build::{
        BuildStatus, Platform, RunRecord, Summary, VerdictValue, VerdictWord, check_build_id,
        cold_full_verdict_key, cold_verdict_key, full_verdict_key, run_key, verdict_key,
    },
    check_head,
};
use regex::Regex;
use serde::Serialize;

use super::queue;
use crate::builds::rerun::{Failures, failures};
use crate::forge::{self, Forge};
use crate::land::history::{self, Prediction};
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
        None,
    ))
    .await
    .map(Some)
}

/// The controller's Land ask guard (hgl-ai#2275): verify the citations and save the
/// Land decision the ask relies on, through the landing hold. The bridge runs it on the
/// stamped note before publication and bounds it; the log names where its time went.
/// The future is erased here: proving `Send` for the whole chain at the bridge's
/// trait object would exceed the caller's recursion limit.
pub fn guard_ask<'a, F: Forge + Sync>(
    forge: &'a F,
    s: &'a Settings,
    bus: &'a Bus,
    parsed: &'a AskCitations,
) -> futures::future::BoxFuture<'a, Result<()>> {
    Box::pin(guard_ask_inner(forge, s, bus, parsed))
}

async fn guard_ask_inner(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    parsed: &AskCitations,
) -> Result<()> {
    let forge = forge::Guarded::new(forge, crate::guard::Guard::new(Some(bus), None));
    // Labelled, so a guard the bridge's bound cancels still logs where its time went.
    let phases = super::check::Phases::labelled(format!(
        "Land ask {}#{} guard",
        parsed.ask.repo, parsed.ask.pr
    ));
    let checked = async {
        let verified = phases
            .time("citations", Box::pin(verify_ask(&forge, s, bus, parsed)))
            .await?;
        if let Some(report) = &verified {
            tracing::info!("{}", report.text());
        }
        phases
            .time(
                "review record",
                Box::pin(super::check::record_ask_review(
                    &forge,
                    s,
                    bus,
                    &parsed.ask,
                    verified.as_ref().map(|v| v.main.as_str()),
                )),
            )
            .await
    }
    .await;
    tracing::info!(
        "Land ask {}#{} checked: {}",
        parsed.ask.repo,
        parsed.ask.pr,
        phases.summary(),
    );
    phases.finish();
    checked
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

/// What a cited clean run proves.
#[derive(Default)]
struct Confirmed {
    /// The builder's protected verdict confirms the run.
    verified: bool,
    /// The required verdict names it covers for this landing.
    covers: BTreeSet<String>,
}

/// The landing a citation is checked for.
struct Landing<'a> {
    pr: u64,
    head: &'a str,
    main: &'a str,
    tree: &'a str,
    /// The active recipe revision the whole check holds.
    recipe: Option<u64>,
    cut: &'a crate::gate::release::Cut,
}

/// A seat may write run summaries. Use the summary to find the builder's
/// protected verdict and bind the pass, tree and build ID to that evidence.
/// The job can originate on another PR or a projected base.
///
/// A pass covers a required verdict only under the recipe the check holds; one of an older
/// recipe on this very `main` is evidence, no more. A pass on another base covers one only
/// as the gate itself would reuse it: this pull request's ordinary verdict, with no failure
/// of the tree (hgl-ai#2932). Where the recipe compares against the base, nothing else
/// confirms such a run either.
///
/// A release cut is gated on the nightly's steps (hgl-ai#2441): only a pass with the
/// builder's release scope counts for one, and none where the change cannot be classified.
async fn confirmed_verdicts(
    bus: &Bus,
    trees: &crate::builds::LandingTrees,
    run: &Summary,
    landing: &Landing<'_>,
) -> Result<Confirmed> {
    let mut confirmed = Confirmed::default();
    let (Some(pr), Some(head), Some(base), Some(recipe)) =
        (run.issue, &run.head, &run.base, run.recipe_rev)
    else {
        return Ok(confirmed);
    };
    let alias = (run.platform == Platform::Macos).then_some("mac");
    let names = || std::iter::once(run.platform.as_str()).chain(alias);
    let projected = base != landing.main;
    let mut compares = false;
    let mut reusable = BTreeSet::new();
    if projected {
        let Some(active) = landing.recipe else {
            return Ok(confirmed);
        };
        for revision in BTreeSet::from([active, recipe]) {
            let Some(stored) = store::recipe_get(bus, &run.repo, Some(revision))
                .await
                .map_err(crate::store_err)?
            else {
                return Ok(confirmed);
            };
            compares |= crate::builds::requires_base(&stored.recipe, Some(run.platform));
        }
        for name in names() {
            let passes = Box::pin(crate::builds::projected_passes(
                bus,
                trees,
                &run.repo,
                landing.pr,
                name,
                landing.head,
                landing.main,
                active,
                landing.tree,
                landing.cut,
            ))
            .await?;
            if passes.iter().any(|v| {
                v.id.as_ref() == Some(&run.id)
                    && v.builder.as_ref() == Some(&run.host)
                    && v.is_for(head, base)
            }) {
                reusable.insert(name);
            }
        }
    }
    for name in names() {
        let covers = if projected {
            reusable.contains(name)
        } else {
            landing.recipe == Some(recipe)
        };
        if compares && !covers {
            continue;
        }
        for key_for in [
            verdict_key,
            full_verdict_key,
            cold_verdict_key,
            cold_full_verdict_key,
        ] {
            let key = key_for(&run.repo, pr, name, head, base, recipe);
            if let Some(v) = Box::pin(store::rerun::optional_verdict(bus, &key, head, base))
                .await
                .map_err(crate::store_err)?
                && v.word == VerdictWord::Pass
                && v.id.as_ref() == Some(&run.id)
                && v.builder.as_ref() == Some(&run.host)
                && v.recipe == Some(recipe)
                && v.tree == run.tree
                && release_pass(landing.cut, &v)
            {
                confirmed.verified = true;
                if covers {
                    confirmed.covers.insert(name.to_owned());
                }
                break;
            }
        }
    }
    Ok(confirmed)
}

/// What a refusal adds for a change that is, or may be, a release cut.
fn release_hint(cut: &crate::gate::release::Cut) -> &'static str {
    if *cut == crate::gate::release::Cut::No {
        ""
    } else {
        " (a release cut needs builds with scope=release, the nightly's steps)"
    }
}

/// Whether the pass `v` holds the steps the pull request's change needs: any pass for a
/// change that is no release cut, the builder's release scope for a cut, none for a change
/// that could not be classified.
fn release_pass(cut: &crate::gate::release::Cut, v: &VerdictValue) -> bool {
    use crate::gate::release::Cut;
    match cut {
        Cut::No => true,
        Cut::Yes => v.release,
        Cut::Unknown(_) => false,
    }
}

/// Whether `head` on `main` needs no gate build: every changed path is exempt, and the
/// change is no release cut (hgl-ai#2441), nor may it be one, under recipe revision
/// `recipe` (the active one when `None`).
#[allow(clippy::too_many_arguments)]
async fn exempt(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    head: &str,
    main: &str,
    rules: &crate::GateRules,
    recipe: Option<u64>,
) -> Result<bool> {
    let skip = crate::gate::skip_local_verdicts_with_forge(
        forge,
        repo,
        main,
        head,
        &rules.verdicts_skip_paths,
    )
    .await?;
    if !skip {
        return Ok(false);
    }
    let trees = crate::builds::LandingTrees::for_repo(s, repo, forge.git_read_token());
    Ok(
        !crate::gate::release::precedes_exemption(Some(bus), &trees, repo, head, main, recipe)
            .await,
    )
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
        forge, s, bus, repo, pr, head, ids, None, false, None, None,
    ))
    .await
}

/// The tree `head` merged onto `main` makes.
async fn landing_tree(
    forge: &impl Forge,
    s: &Settings,
    repo: &str,
    pr: u64,
    head: &str,
    main: &str,
) -> Result<String> {
    let auth = forge::fetch_auth(forge.git_read_token(), s, repo)?;
    let dir =
        history::fetch_commits_as(&s.clone_url_for(repo), &[main, head], auth.git_read()).await?;
    let Prediction::Clean(tree) = history::merge_tree(dir.path(), main, head).await? else {
        return Err(invalid(format!("{repo}#{pr} conflicts with main {main}")));
    };
    Ok(tree)
}

/// One required verdict as the gate reads it: its state, as printed, and the pass it rests
/// on, if any.
struct GateRead {
    name: String,
    word: String,
    chosen: Option<String>,
    passes: Vec<String>,
}

/// Every required verdict for `head` on `main` under recipe `recipe`, as the gate reads it.
#[allow(clippy::too_many_arguments)]
async fn gate_reads(
    bus: &Bus,
    trees: &crate::builds::LandingTrees,
    repo: &str,
    pr: u64,
    head: &str,
    main: &str,
    recipe: u64,
    names: &[String],
) -> Result<Vec<GateRead>> {
    use crate::builds::VerdictState as V;
    let mut out = Vec::new();
    for name in names {
        let (state, passes) = Box::pin(crate::builds::landing_passes(
            bus, trees, repo, pr, name, head, main, recipe,
        ))
        .await?;
        let (word, chosen) = match state {
            V::Pass(raw) => ("pass".to_owned(), Some(raw)),
            V::Fail(_) => ("fail".into(), None),
            V::Building(_) => ("building".into(), None),
            V::NotRun(_) => ("not run".into(), None),
            V::Missing(_) => ("none".into(), None),
        };
        out.push(GateRead {
            name: name.clone(),
            word,
            chosen,
            passes,
        });
    }
    Ok(out)
}

/// A gate pass names its build. Of `passes`, the first whose run is still recorded, else
/// the first: verification then names the missing run. The pass selected, and its build.
async fn pass_build(bus: &Bus, passes: &[String], recipe: u64) -> Result<Option<(String, String)>> {
    let ids: Vec<(String, String)> = passes
        .iter()
        .filter_map(|raw| Some((raw.clone(), VerdictValue::parse(raw)?)))
        .filter(|(_, v)| v.recipe == Some(recipe))
        .filter_map(|(raw, v)| Some((raw, v.id?)))
        .filter(|(_, id)| check_build_id(id).is_ok())
        .collect();
    for (raw, id) in &ids {
        if bus.build_get(&run_key(id)).await?.is_some() {
            return Ok(Some((raw.clone(), id.clone())));
        }
    }
    Ok(ids.into_iter().next())
}

/// The landing check (hgl-ai#2553), with no citations. It reads live `main` once and
/// computes the merge tree onto it, then holds both and the hub's recipe for the whole
/// check:
/// - a change whose every path is exempt, and which is no release cut, needs no gate;
/// - otherwise the gate's verdict reader finds each required verdict's pass for `head` on
///   that `main` (an exact pair, a shared dispatch or a same-tree pass);
/// - [`verify`]'s binding requires every pass to be a confirmed, clean build of the tree;
/// - the gate is read again, and must decide the same, and `main` and the recipe must
///   not have moved.
///
/// A refusal names the tree, each verdict's state and the builds recorded for the head,
/// so a gate on an earlier main shows what it built.
pub async fn verify_landing(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<Verified> {
    check_head(head).map_err(|_| invalid("give a full 40-hex head"))?;
    if pr == 0 {
        return Err(invalid("give the PR number"));
    }
    let rules = s.gate_rules(repo);
    let main = forge.main_head(repo).await?;
    let tree = landing_tree(forge, s, repo, pr, head, &main).await?;
    let pinned = |recipe| Pinned {
        main: &main,
        tree: &tree,
        recipe,
    };
    let ids = BTreeSet::new();
    let verify_none = |recipe| {
        let pinned = Some(pinned(recipe));
        Box::pin(verify_inner(
            forge, s, bus, repo, pr, head, &ids, None, false, None, pinned,
        ))
    };
    if rules.verdicts.is_empty() {
        // No verdict and no citation: no recipe decides anything here.
        let verified = verify_none(None).await;
        return finish(
            forge,
            bus,
            repo,
            pr,
            head,
            &main,
            &tree,
            &[],
            None,
            verified,
        )
        .await;
    }
    // One recipe revision decides the exemption and every pass, and must still be active
    // when the check ends.
    let recipe = recipe_revision(bus, repo).await;
    let recipe = match recipe {
        Ok(recipe) => recipe,
        Err(e) => return finish(forge, bus, repo, pr, head, &main, &tree, &[], None, Err(e)).await,
    };
    let held = Some(recipe);
    match exempt(forge, s, bus, repo, head, &main, &rules, recipe).await {
        Ok(true) => {
            let mut verified = verify_none(recipe).await;
            if let Ok(v) = &mut verified {
                v.builds
                    .push("gate not needed: every changed path matches verdicts_skip_paths".into());
            }
            return finish(
                forge,
                bus,
                repo,
                pr,
                head,
                &main,
                &tree,
                &[],
                held,
                verified,
            )
            .await;
        }
        Ok(false) => {}
        Err(e) => return finish(forge, bus, repo, pr, head, &main, &tree, &[], held, Err(e)).await,
    }
    let Some(recipe) = recipe else {
        let why = invalid(format!("no recipe for {repo} on the hub"));
        return finish(
            forge,
            bus,
            repo,
            pr,
            head,
            &main,
            &tree,
            &[],
            held,
            Err(why),
        )
        .await;
    };
    let trees = crate::builds::LandingTrees::for_repo(s, repo, forge.git_read_token());
    let mut reads = Vec::new();
    let verified = Box::pin(gated(
        forge,
        s,
        bus,
        &trees,
        repo,
        pr,
        head,
        pinned(Some(recipe)),
        recipe,
        &rules,
        &mut reads,
    ))
    .await;
    finish(
        forge, bus, repo, pr, head, &main, &tree, &reads, held, verified,
    )
    .await
}

/// The gated landing check under the pinned `main`, tree and recipe. `reads` keeps the
/// gate's first read for the refusal.
#[allow(clippy::too_many_arguments)]
async fn gated(
    forge: &impl Forge,
    s: &Settings,
    bus: &Bus,
    trees: &crate::builds::LandingTrees,
    repo: &str,
    pr: u64,
    head: &str,
    pinned: Pinned<'_>,
    recipe: u64,
    rules: &crate::GateRules,
    reads: &mut Vec<GateRead>,
) -> Result<Verified> {
    let main = pinned.main;
    *reads = gate_reads(bus, trees, repo, pr, head, main, recipe, &rules.verdicts).await?;
    // Coverage follows the gate's own binding of each required name to its pass, so a
    // platform alias read through a shared dispatch keeps its name.
    let mut ids = BTreeSet::new();
    let mut selected = Vec::new();
    let mut uncovered = Vec::new();
    for read in reads.iter() {
        match pass_build(bus, &read.passes, recipe).await? {
            Some((raw, id)) => {
                ids.insert(id);
                selected.push(raw);
            }
            None => uncovered.push(read.name.as_str()),
        }
    }
    if !uncovered.is_empty() {
        return Err(invalid(format!(
            "no confirmed gate pass for: {}",
            uncovered.join(", ")
        )));
    }
    let verified = Box::pin(verify_inner(
        forge,
        s,
        bus,
        repo,
        pr,
        head,
        &ids,
        Some(&ids),
        false,
        None,
        Some(pinned),
    ))
    .await?;
    // Another decision of the gate since the first read, or a selected pass it no longer
    // offers, means the passes no longer decide the landing.
    let again = gate_reads(bus, trees, repo, pr, head, main, recipe, &rules.verdicts).await?;
    let changed = again
        .iter()
        .zip(reads.iter())
        .zip(&selected)
        .any(|((a, b), pass)| {
            a.chosen.is_none() || a.chosen != b.chosen || !a.passes.contains(pass)
        });
    if changed {
        return Err(invalid("the gate's decision changed during verification"));
    }
    Ok(verified)
}

async fn recipe_revision(bus: &Bus, repo: &str) -> Result<Option<u64>> {
    Ok(store::recipe_get(bus, repo, None)
        .await
        .map_err(crate::store_err)?
        .map(|r| r.revision))
}

/// Refuse unless the hub's active recipe revision is still `held`, the revision a check
/// read or its absence.
async fn recipe_unmoved(bus: &Bus, repo: &str, held: Option<u64>) -> Result<()> {
    if recipe_revision(bus, repo).await? == held {
        return Ok(());
    }
    Err(invalid(format!(
        "recipe changed from {} during verification",
        held.map_or("none".into(), |r| format!("r{r}"))
    )))
}

/// The landing check's end: `main` must still be the `main` it read and, where it held
/// one, the hub's active recipe revision the one it read (`held`, the revision or its
/// absence). A refusal names the tree, the gate's reads and the head's builds.
#[allow(clippy::too_many_arguments)]
async fn finish(
    forge: &impl Forge,
    bus: &Bus,
    repo: &str,
    pr: u64,
    head: &str,
    main: &str,
    tree: &str,
    reads: &[GateRead],
    held: Option<Option<u64>>,
    verified: Result<Verified>,
) -> Result<Verified> {
    let verified = match verified {
        Ok(v) => match forge.main_head(repo).await {
            Ok(now) if now != main => Err(invalid(format!(
                "main moved during build verification from {main}"
            ))),
            Ok(_) => Ok(v),
            Err(e) => Err(e),
        },
        other => other,
    };
    // Last, after every other read: a recipe activated at any point refuses.
    let verified = match (verified, held) {
        (Ok(v), Some(recipe)) => recipe_unmoved(bus, repo, recipe).await.map(|()| v),
        (other, _) => other,
    };
    let why = match verified {
        Err(crate::Error::Invalid(why)) => why,
        other => return other,
    };
    let why = why.strip_prefix("refused: ").unwrap_or(&why);
    let gate = if reads.is_empty() {
        "not read".to_owned()
    } else {
        reads
            .iter()
            .map(|r| match &r.chosen {
                Some(raw) => match VerdictValue::parse(raw).and_then(|v| v.id) {
                    Some(id) if check_build_id(&id).is_ok() => format!("{} pass {id}", r.name),
                    _ => format!("{} pass with no build ID", r.name),
                },
                None => format!("{} {}", r.name, r.word),
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let found = match Box::pin(builds_of(bus, repo, pr, head)).await {
        Ok(found) if found.is_empty() => "none".to_owned(),
        Ok(found) => found.join(", "),
        Err(e) => format!("unavailable ({})", super::status_line(&e.to_string())),
    };
    Err(invalid(format!(
        "refused: {repo}#{pr} tree {tree} on main {main}: {why}; gate: {gate}; builds of the head: {found}"
    )))
}

/// The most builds a refusal lists.
const FOUND_LIMIT: usize = 12;

/// The recorded builds of `repo#pr` at `head`, newest first: ID, platform, tree, base and
/// status, each hub value checked before it is printed.
async fn builds_of(bus: &Bus, repo: &str, pr: u64, head: &str) -> Result<Vec<String>> {
    let mut ids: Vec<String> = bus
        .build_keys("run.")
        .await?
        .into_iter()
        .filter_map(|k| k.strip_prefix("run.").map(str::to_owned))
        .filter(|id| check_build_id(id).is_ok())
        .collect();
    // An ID starts with its UTC stamp.
    ids.sort_unstable_by(|a, b| b.cmp(a));
    let mut found = Vec::new();
    for id in ids {
        let Some(entry) = bus.build_get(&run_key(&id)).await? else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<RunRecord>(&entry.value) else {
            continue;
        };
        let run = &record.summary;
        let ours = [run.head.as_deref(), run.source_head.as_deref()].contains(&Some(head));
        if run.id != id || run.repo != repo || run.issue != Some(pr) || !ours {
            continue;
        }
        if found.len() == FOUND_LIMIT {
            found.push("more not listed".into());
            break;
        }
        found.push(format!(
            "{id} {} tree {} base_sha {} {}{}",
            run.platform.as_str(),
            sha(run.tree.as_deref()),
            sha(run.base_sha.as_deref()),
            run.status,
            if run.dirty { " dirty" } else { "" }
        ));
    }
    Ok(found)
}

/// What [`verify_landing`] read once and holds for its whole check. It rechecks `main` and
/// the recipe itself, in [`finish`].
#[derive(Clone, Copy)]
struct Pinned<'a> {
    main: &'a str,
    tree: &'a str,
    recipe: Option<u64>,
}

/// Verify the citations `ids` for `head` on one `main`, tree and active recipe revision:
/// those `pinned`, else the ones read here. That revision alone classifies a release cut,
/// finds failures and decides what a pass covers, and must still be active at the end, so
/// no two passes count under different recipes (hgl-ai#2932). Each pass that covers a
/// verdict is confirmed again at the end: a failure of the tree recorded meanwhile vetoes it.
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
    pinned: Option<Pinned<'_>>,
) -> Result<Verified> {
    check_head(head).map_err(|_| invalid("give a full 40-hex head"))?;
    if pr == 0 {
        return Err(invalid("give the PR number"));
    }
    let (main, tree, recipe) = if let Some(p) = pinned {
        (p.main.to_owned(), p.tree.to_owned(), p.recipe)
    } else {
        let main = forge.main_head(repo).await?;
        let recipe = recipe_revision(bus, repo).await?;
        if builds_none
            && let Some(rules) = gate_rules
            && !exempt(forge, s, bus, repo, head, &main, rules, recipe).await?
        {
            return Err(invalid(format!(
                "refused: {repo}#{pr} requires gate build verdicts on a `Builds:` line (`Builds: none` is accepted only when every changed path matches `verdicts_skip_paths`)"
            )));
        }
        let tree = landing_tree(forge, s, repo, pr, head, &main).await?;
        (main, tree, recipe)
    };
    let trees = crate::builds::LandingTrees::for_repo(s, repo, forge.git_read_token());
    // The cut of the change that lands, read as the gate reads it (hgl-ai#2441).
    let cut = crate::gate::release::cut_of(bus, &trees, repo, head, &main, recipe).await?;
    let mut keys = if ids.iter().any(|id| id.len() == 6) {
        bus.build_keys("run.").await?
    } else {
        Vec::new()
    };
    let mut builds = Vec::new();
    let mut errors = Vec::new();
    let mut confirmed = BTreeSet::new();
    let mut foreground_needs_gate = None;
    let names = s.gate_rules(repo).verdicts;
    let failed = match recipe {
        Some(recipe) if !(builds_none || names.is_empty() || ids.is_empty()) => {
            Box::pin(failures(
                bus, &trees, repo, pr, head, &main, &tree, recipe, &names,
            ))
            .await?
        }
        _ => Failures::new(),
    };
    // A protected replacement also proves its historical failed ID after
    // ordinary retention has trimmed the row. Still require its pass below.
    let prior: BTreeSet<_> = failed
        .values()
        .flatten()
        .filter(|r| r.pass.tree.as_ref() == Some(&tree))
        .map(|r| r.failed.as_str())
        .collect();
    for id in &prior {
        let key = run_key(id);
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    let landing = Landing {
        pr,
        head,
        main: &main,
        tree: &tree,
        recipe,
        cut: &cut,
    };
    // The runs whose passes cover verdicts, and which.
    let mut covering = Vec::new();
    let mut history = Vec::new();
    let mut superseded = BTreeSet::new();
    for raw_id in ids {
        let id = match resolve(raw_id, &keys) {
            Ok(full) => full,
            Err(e) => {
                errors.push(e.to_string());
                continue;
            }
        };
        let Some(entry) = bus.build_get(&run_key(&id)).await? else {
            if prior.contains(id.as_str()) {
                history.push((id.clone(), format!("{id} historical failure")));
            } else {
                errors.push(format!("unknown build {id}"));
            }
            continue;
        };
        let record: RunRecord = serde_json::from_slice(&entry.value)
            .map_err(|_| invalid(format!("cannot read build {id}")))?;
        let run = &record.summary;
        if run.id != id {
            errors.push(format!("{id} build summary ID differs from its key"));
            continue;
        }
        let mut detail = format!(
            "{id} {} tree {} base_sha {} {}",
            run.platform.as_str(),
            sha(run.tree.as_deref()),
            sha(run.base_sha.as_deref()),
            run.status
        );
        if run.repo != repo {
            errors.push(format!("{detail} wrong repository"));
        } else if run.status == BuildStatus::Fail && run.tree.as_ref() == Some(&tree) {
            // A note may name both runs. Only a confirmed pass on Builds:
            // can account for the historical failure.
            history.push((id, detail));
        } else {
            let clean_pass = run.tree.as_deref() == Some(tree.as_str())
                && run.status == BuildStatus::Pass
                && !run.dirty;
            let on_builds = builds_ids.is_none_or(|cited| cited.contains(raw_id));
            let mut verified = false;
            for (name, replacement) in &failed {
                if clean_pass
                    && let Some(r) = replacement
                    && release_pass(&cut, &r.pass)
                    && Box::pin(r.confirms(bus, &record, &entry)).await?
                {
                    verified = true;
                    detail.push_str(&format!(" supersedes {}", r.failed));
                    if on_builds {
                        confirmed.insert(name.clone());
                        superseded.insert(&r.failed);
                    }
                }
            }
            if clean_pass && !verified {
                // A comparison may be valid in its own scope. Only a verified
                // replacement can supply coverage for a failed gate.
                let mut found = Box::pin(confirmed_verdicts(bus, &trees, run, &landing)).await?;
                verified = found.verified;
                found.covers.retain(|name| !failed.contains_key(name));
                if on_builds && !found.covers.is_empty() {
                    confirmed.extend(found.covers.iter().cloned());
                    covering.push((run.clone(), found.covers));
                }
            }
            if verified {
                builds.push(detail);
            } else if !run.builder_job && record.completion.is_none() {
                let on_builds_line = builds_ids.is_some_and(|cited| cited.contains(raw_id));
                if on_builds_line
                    && foreground_needs_gate.is_none()
                    && let Some(rules) = gate_rules
                {
                    foreground_needs_gate =
                        Some(!exempt(forge, s, bus, repo, head, &main, rules, recipe).await?);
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
                match Box::pin(completion_confirms(bus, &record, entry.revision))
                    .await
                    .map_err(crate::store_err)?
                {
                    Ok(_) => builds.push(detail),
                    Err(why) => errors.push(format!(
                        "{detail} no matching builder verdict or completion: {why}"
                    )),
                }
            }
        }
    }
    for (id, detail) in history {
        if !superseded.contains(&id) {
            errors.push(detail);
        }
    }
    if !errors.is_empty() {
        return Err(invalid(format!(
            "refused: expected tree {tree} on main {main}, stale or unverified builds: {}{}",
            errors.join(", "),
            release_hint(&cut)
        )));
    }
    if !builds_none && let Some(rules) = gate_rules {
        let missing: Vec<_> = rules
            .verdicts
            .iter()
            .filter(|name| !confirmed.contains(name.as_str()))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() && !exempt(forge, s, bus, repo, head, &main, rules, recipe).await? {
            let release = release_hint(&cut);
            return Err(invalid(format!(
                "refused: {repo}#{pr} tree {tree} on main {main} missing gate verdict citations for: {}{release}",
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
    // The uncited check reads the gate again itself, and then the recipe.
    if pinned.is_none() {
        for (run, covers) in &covering {
            let again = Box::pin(confirmed_verdicts(bus, &trees, run, &landing)).await?;
            if !covers.is_subset(&again.covers) {
                return Err(invalid(format!(
                    "refused: {repo}#{pr} tree {tree} on main {main}: build {} no longer covers its gate verdict",
                    run.id
                )));
            }
        }
        // Last, after every other read: a recipe activated at any point refuses.
        recipe_unmoved(bus, repo, recipe).await?;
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
