//! Landing side of crates/gh/src/tier.rs. The comparison is local and
//! complete. Path reductions await shared settings and count evidence.
use crate::{
    evidence::{Passed, Target, carry},
    git::{full_head, parse_ls_remote_head},
    landing::{MAIN, MARK, Remotes, Stage, landing_ref, pull_ref},
    redact::redact,
    risk, schema, standing,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Message, hub};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

mod facts;
pub(crate) use facts::{
    LabelHistory, Labels, Seen, bound, carry_visit, from_originals, ready_head, require_ready,
};
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Bar {
    #[default]
    Architect,
    Owner,
}

/// Requirements only. A bar always needs its own evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    pub tier: u8,
    pub review_receipt: bool,
    pub bar: Option<Bar>,
}

/// A PR label can close this gap. Other errors may prevent the comparison itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Shortfall {
    pub minimum: u8,
    pub actual: Option<u8>,
    /// What raised the minimum, from [tier3_causes].
    pub causes: Vec<String>,
}

impl std::fmt::Display for Shortfall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let minimum = self.minimum;
        let said = match self.actual {
            Some(tier) => format!("PR tier {tier} below minimum {minimum}"),
            None => format!("missing PR tier (minimum {minimum})"),
        };
        // The coordinator's own tier is enough then, and is still to come.
        if self.actual.is_none() && self.causes.is_empty() {
            return f.write_str(&said);
        }
        f.write_str(&below(said, minimum, &self.causes))
    }
}

impl std::error::Error for Shortfall {}

#[derive(Deserialize)]
struct Tier {
    review_receipt: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Gate {
    tier3_paths: Option<Vec<String>>,
    global_paths: Vec<String>,
    tiers: BTreeMap<String, Tier>,
    review_receipt: Option<bool>,
    owner_bar: bool,
    owner_question_labels: Option<Vec<String>>,
    bar: Bar,
    signoff_paths: Vec<String>,
    read_paths: Vec<String>,
}

// v2 Settings::gate_rules adds each repository's prefixes to the fleet
// defaults. file.lander.landing.v1 carries the per-repository additions.
pub(crate) fn global_paths(settings: &Value, repo: &str) -> Result<Vec<String>> {
    let mut paths = Gate::read(settings, repo)?.global_paths;
    paths.extend([".github/", "Cargo.toml", "Cargo.lock"].map(String::from));
    Ok(paths)
}

/// The owner's prefixes whose change needs the designer's read, as one of the
/// contracts does (hgl-ai#5145).
pub(crate) fn read_paths(settings: &Value, repo: &str) -> Result<Vec<String>> {
    Ok(Gate::read(settings, repo)?.read_paths)
}

/// Whether one of these paths starts with one of the prefixes.
pub(crate) fn touches(files: &BTreeSet<String>, prefixes: &[String]) -> bool {
    files
        .iter()
        .any(|path| prefixes.iter().any(|p| path.starts_with(p)))
}

const TIER_LABELS: [(u8, &str); 3] = [(3, "tier-3"), (2, "tier-2"), (1, "tier-1")];

pub(crate) fn has_label(labels: &[String], name: &str) -> bool {
    labels.iter().any(|label| label.eq_ignore_ascii_case(name))
}

fn highest_tier(labels: &[String]) -> Option<u8> {
    TIER_LABELS
        .into_iter()
        .find_map(|(tier, name)| has_label(labels, name).then_some(tier))
}

/// `said`, the label that is enough and what raised the minimum. The label comes
/// first and a cause is named whole or counted, so the limit of a line hides neither.
fn below(said: String, minimum: u8, causes: &[String]) -> String {
    let mut said = format!("{said}: add tier-{minimum} to the PR");
    if causes.is_empty() {
        return said + ". No change needs less";
    }
    said += ", or clear each cause: ";
    for (i, cause) in causes.iter().enumerate() {
        let sep = if i == 0 { "" } else { "; " };
        let left = causes.len() - i;
        // Room for the count of those after this one. The last one needs none.
        let count = if left == 1 {
            0
        } else {
            format!("; {left} more").len()
        };
        if said.len() + sep.len() + cause.len() + count > standing::LINE {
            return format!("{said}{sep}{left} more");
        }
        said += sep;
        said += cause;
    }
    said
}

/// A path in printable ASCII, and of a long one both ends. It is masked while it is
/// whole, as half a secret has no shape. No escape is cut.
fn shown(path: &str) -> String {
    fn within(mut room: usize) -> impl FnMut(&&String) -> bool {
        move |part| {
            let left = room.checked_sub(part.len());
            room = left.unwrap_or(0);
            left.is_some()
        }
    }
    let parts: Vec<String> = redact(path)
        .chars()
        .map(|c| c.escape_default().to_string())
        .collect();
    if parts.iter().map(String::len).sum::<usize>() <= 120 {
        return parts.concat();
    }
    let start: Vec<_> = parts.iter().take_while(within(60)).cloned().collect();
    let mut end: Vec<_> = parts.iter().rev().take_while(within(57)).cloned().collect();
    end.reverse();
    format!("{}...{}", start.concat(), end.concat())
}

pub(crate) fn owner_questions(settings: &Value, repo: &str, labels: &Labels) -> Result<()> {
    Gate::read(settings, repo)?.check_questions(labels)
}

impl Gate {
    fn read(settings: &Value, repo: &str) -> Result<Self> {
        ensure!(
            schema::accepts("file.lander.landing.v1", settings),
            "invalid landing settings"
        );
        let gate = settings["github"]["gate"]
            .get(repo)
            .context("missing repository gate")?;
        Ok(serde_json::from_value(gate.clone())?)
    }

    fn check_questions(&self, labels: &Labels) -> Result<()> {
        // RepoGate defaults to needs-owner. An explicit [] disables only
        // the label check, never the separate owner thread read.
        let all = || {
            [&labels.issue, &labels.pr]
                .into_iter()
                .chain(&labels.closing)
        };
        let question = |name: &str| all().any(|s| has_label(&s.current, name));
        let open = match &self.owner_question_labels {
            None => question("needs-owner"),
            Some(names) => names.iter().any(|name| question(name)),
        };
        if open {
            return Err(standing::on(
                7,
                "owner-question label on PR, task or closing issue",
            ));
        }
        Ok(())
    }

    fn assess(&self, files: &BTreeSet<String>, labels: &Labels) -> Result<Assessment> {
        // Only the owner can resolve the effective prefixes, including [].
        let tier3_paths = self
            .tier3_paths
            .as_deref()
            .context("unresolved tier3_paths")?;
        let issue = &labels.issue.current;
        let pr = &labels.pr.current;
        let mut risks = issue.iter().filter_map(|label| {
            let (scope, value) = label.split_once(':')?;
            scope
                .eq_ignore_ascii_case("risk")
                .then_some(value.to_ascii_lowercase())
        });
        let risk = risks.next().context("missing task risk")?;
        ensure!(
            matches!(risk.as_str(), "low" | "ordinary" | "sensitive") && risks.all(|r| r == risk),
            "invalid or conflicting task risk"
        );
        // Git can count lines but coordinator cannot. Even a small bug stays at 2.
        let causes = tier3_causes(files, tier3_paths, labels);
        let minimum = if causes.is_empty() { 2 } else { 3 };
        let actual = highest_tier(pr);
        let tier = actual.filter(|tier| *tier >= minimum).ok_or(Shortfall {
            minimum,
            actual,
            causes,
        })?;
        let bar = (self.owner_bar
            && (self.bar == Bar::Owner
                || self.signoff_paths.is_empty()
                || touches(files, &self.signoff_paths)))
        .then_some(self.bar);
        let review_receipt = bar == Some(Bar::Architect)
            || self
                .tiers
                .get(&tier.to_string())
                .and_then(|t| t.review_receipt)
                .or(self.review_receipt)
                .unwrap_or(true);
        Ok(Assessment {
            tier,
            review_receipt,
            bar,
        })
    }
}

/// Each fact that raises the minimum to 3, and what ends it. With none it is 2.
fn tier3_causes(files: &BTreeSet<String>, tier3_paths: &[String], labels: &Labels) -> Vec<String> {
    let mut causes = Vec::new();
    for prefix in tier3_paths {
        let mut under = files.iter().filter(|path| path.starts_with(prefix));
        let Some(path) = under.next() else { continue };
        let (more, them) = match under.count() {
            0 => (String::new(), "it"),
            n => (format!(" and {n} more"), "them"),
        };
        causes.push(format!(
            "{}{more} in tier3_paths ({}), until the change leaves {them} out",
            shown(path),
            shown(prefix)
        ));
    }
    let all = || {
        [&labels.issue, &labels.pr]
            .into_iter()
            .chain(&labels.closing)
    };
    causes.extend(all().filter_map(|s| s.sensitive.clone()));
    if highest_tier(&labels.issue.current) == Some(3) {
        let task = &labels.task;
        causes.push(format!("tier-3 on task {task}, until it is removed"));
    }
    causes.extend(all().filter_map(|s| s.high.clone()));
    causes
}

// Matched as in units/forge/src/adaptor/ready.rs, Assignment::owns. The scope is the
// unit that the gate was chosen for, as exact filenames and directory prefixes. No
// assignment names paths. What the task's labels allow is Forge's check at Ready.
fn clean_path(path: &str) -> bool {
    !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// The scope of the unit `repository`, alone in its list. The owner's rows
/// have chosen the gate of each path by then (`plan::unit_of`).
pub const WHOLE: &str = "/";

fn check_scope(scope: &[&str], files: &BTreeSet<String>) -> Result<()> {
    let whole = scope == [WHOLE];
    ensure!(
        whole
            || !scope.is_empty()
                && scope
                    .iter()
                    .all(|p| clean_path(p.strip_suffix('/').unwrap_or(p))),
        "invalid landing path scope"
    );
    ensure!(
        files.iter().all(|path| clean_path(path)
            && (whole
                || scope.iter().any(|p| {
                    if p.ends_with('/') {
                        path.starts_with(p)
                    } else {
                        path == p
                    }
                }))),
        "Git comparison outside landing path scope"
    );
    Ok(())
}

/// Scope covers both comparisons. A train must also prove that each
/// independently selects the same target and repository trigger.
#[derive(Clone)]
pub(crate) struct MemberPaths {
    pub fork: String,
    pub branch: BTreeSet<String>,
    pub merged: BTreeSet<String>,
}

impl MemberPaths {
    pub fn combined(&self) -> BTreeSet<String> {
        &self.branch | &self.merged
    }
}

pub(crate) fn check_target_refs(
    t: Target<'_>,
    mark: Option<&str>,
    stage: Stage<'_>,
    lookup: impl Fn(&str) -> Result<Option<String>>,
) -> Result<()> {
    let pull = pull_ref(t.pr);
    let main = match stage {
        Stage::Single | Stage::Unasked { .. } => t.main,
        Stage::Member { base, .. } => base,
    };
    let targets = [(MAIN, Some(main)), (&pull, Some(t.head)), (MARK, mark)];
    for (name, expected) in targets {
        ensure!(
            expected.is_none() || lookup(name)?.as_deref() == expected,
            "landing ref moved or missing: {name}"
        );
    }
    Ok(())
}

impl Remotes {
    pub(crate) async fn verify_target(
        &self,
        t: Target<'_>,
        mark: Option<&str>,
        stage: Stage<'_>,
    ) -> Result<String> {
        let pull = pull_ref(t.pr);
        let refs = self
            .ws
            .run_checked(
                &["ls-remote", "--", &self.forge.url, MAIN, &pull, MARK],
                Some(&self.forge),
                None,
            )
            .await?;
        check_target_refs(t, mark, stage, |name| parse_ls_remote_head(&refs, name))?;
        if let Stage::Member { merge, .. } | Stage::Unasked { merge } = stage {
            return Ok(merge.to_owned());
        }
        self.ws
            .remote_ref(&self.mirror, &landing_ref(t.pr))
            .await?
            .context("missing staged merge")
    }

    pub(crate) async fn landing_paths(
        &self,
        t: Target<'_>,
        merge: &str,
        stage: Stage<'_>,
    ) -> Result<BTreeSet<String>> {
        Ok(self.landing_changes(t, merge, stage).await?.combined())
    }

    pub(crate) async fn landing_changes(
        &self,
        t: Target<'_>,
        merge: &str,
        stage: Stage<'_>,
    ) -> Result<MemberPaths> {
        let (tree, paths) = self.merged_paths(t.main, t.head, stage).await?;
        ensure!(
            self.matches_merge(merge, t.main, t.head, &tree).await?,
            "staged merge changed"
        );
        Ok(paths)
    }

    /// The tree of the head's merge with this main, and the paths that it changes.
    pub(crate) async fn merged_paths(
        &self,
        main: &str,
        head: &str,
        stage: Stage<'_>,
    ) -> Result<(String, MemberPaths)> {
        let (fork, branch) = carry::comparison(&self.ws, main, head).await?;
        let tree = match stage {
            Stage::Single | Stage::Unasked { .. } => self.ws.merge_tree(main, head).await?,
            Stage::Member { .. } => self.ws.batch_tree(main, head).await?,
        }
        .context("the head conflicts with main")?;
        // Main can rename a file edited on the branch. Preserve the original
        // name and include the edit's destination, excluding unrelated changes
        // already present on main.
        let merged = carry::files(&self.ws, main, &tree, false).await?;
        Ok((
            tree,
            MemberPaths {
                fork,
                branch,
                merged,
            },
        ))
    }

    /// Call inside the repository lease, after staging the merge.
    /// Supply the scope of the gate's unit and unfiltered EVT history. Read the
    /// current EVT position independently from the source after checking Git.
    /// Reopen the root-owned file each time, including the final dispatch check.
    /// The Git mark detects takeover and does not grant the lease. `risk` is
    /// the document of a refresh asked for under that lease, `full` the full
    /// name of the repository.
    #[allow(clippy::too_many_arguments)]
    pub async fn landing_tier(
        &self,
        t: Target<'_>,
        mark: &str,
        events: &[Message],
        settings: &Path,
        scope: &[&str],
        (full, risk): (&str, &Value),
        current_evt: impl AsyncFnOnce() -> Result<u64>,
    ) -> Result<Assessment> {
        let seen = facts::seen(t, events)?;
        // These are all the events there are, so also those of every issue.
        let read = risk::Read {
            events,
            issues: &risk::named(risk),
            seen: &seen,
        };
        let labels = risk::judge(risk, t, full, &read)?;
        let (assessment, _, questions) = self
            .landing_tier_snapshot(t, Some(mark), &labels, settings, scope, Stage::Single)
            .await?;
        let assessment = assessment?;
        questions?;
        require_current(events, &[], current_evt().await?)?;
        Ok(assessment)
    }

    // Dispatch must compare the actual settings used for tier and bar
    // with those used for disjointness and platform selection. A refusal of the
    // tier comes with them too.
    pub(crate) async fn landing_tier_snapshot(
        &self,
        t: Target<'_>,
        mark: Option<&str>,
        labels: &Labels,
        settings: &Path,
        scope: &[&str],
        stage: Stage<'_>,
    ) -> Result<(Result<Assessment>, String, Result<()>)> {
        ensure!(
            hub::is_repo(t.repo)
                && t.issue > 0
                && t.pr > 0
                && t.head != t.main
                && [t.head, t.main].into_iter().chain(mark).all(full_head),
            "invalid tier target"
        );
        let merge = self.verify_target(t, mark, stage).await?;
        let files = self.landing_paths(t, &merge, stage).await?;
        check_scope(scope, &files)?;
        let text = std::fs::read_to_string(settings).context("cannot read landing settings")?;
        let settings =
            toml::from_str::<Value>(&text).map_err(|_| anyhow::anyhow!("invalid landing TOML"))?;
        let gate = Gate::read(&settings, t.repo)?;
        let result = gate.assess(&files, labels);
        // A minimum too is only of the comparison that still stands.
        ensure!(
            self.verify_target(t, mark, stage).await? == merge,
            "staged merge moved"
        );
        Ok((result, text, gate.check_questions(labels)))
    }
}

/// The last place read. Include redeliveries even though only originals count.
pub(crate) fn covered<M: std::borrow::Borrow<Message>>(
    events: &[M],
    passed: &Passed,
) -> Option<u64> {
    events
        .iter()
        .map(std::borrow::Borrow::borrow)
        .filter(|m| m.place.stream == hub::EVENTS)
        .map(|m| m.place.seq)
        .chain(passed.iter().map(|r| *r.end()))
        .max()
}

pub(crate) fn require_current<M: std::borrow::Borrow<Message>>(
    events: &[M],
    passed: &Passed,
    position: u64,
) -> Result<()> {
    ensure!(
        covered(events, passed) == Some(position),
        "landing evidence is not current"
    );
    Ok(())
}
