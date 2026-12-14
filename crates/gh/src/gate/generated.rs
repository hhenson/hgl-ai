//! A clean review carries over files a repository declares as generated (hgl-ai#1750).
//!
//! The recipe declares the files and the step that checks them ([`Generated`]). A change
//! in those files alone does not need another review when that step passed in a build of
//! the exact tree that lands. [`super::carry`] proves the history; this module proves the
//! check, from the build's own summary, never from a verdict's prose.

use hgl_ai_build_client::recipe::Generated;
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{StepStatus, VerdictValue};

use crate::builds::VerdictState;
use crate::{Error, Result};

/// A chain that carried only because of a declaration: the files it changed and the steps
/// that must have passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GeneratedCarry {
    /// The first-parent commits from the head's parent to the reviewed commit, last.
    pub(crate) ancestors: Vec<String>,
    /// The declared files that differ from the reviewed change.
    pub(crate) files: Vec<String>,
    /// The steps that check them, once each.
    pub(crate) steps: Vec<String>,
}

pub(crate) fn paths(declared: &[Generated]) -> Vec<String> {
    declared
        .iter()
        .flat_map(|g| g.paths.iter().cloned())
        .collect()
}

/// Bind the step summaries to the landing tree of the exact pair being judged.
pub(crate) async fn verify(
    carry: &GeneratedCarry,
    trees: &crate::builds::LandingTrees,
    bus: Option<&Bus>,
    repo: &str,
    head: &str,
    base: &str,
    states: &[(String, VerdictState)],
) -> Result<Proof> {
    let landing = trees.of(head, base).await;
    let seen = evidence(bus, repo, states).await?;
    Ok(judge(carry, landing.as_deref(), &seen))
}

impl GeneratedCarry {
    pub(crate) fn new(
        declared: &[Generated],
        ancestors: Vec<String>,
        files: &std::collections::BTreeSet<String>,
    ) -> GeneratedCarry {
        let mut steps: Vec<String> = Vec::new();
        for g in declared {
            if g.paths.iter().any(|p| files.contains(p)) && !steps.contains(&g.step) {
                steps.push(g.step.clone());
            }
        }
        GeneratedCarry {
            ancestors,
            files: files.iter().cloned().collect(),
            steps,
        }
    }
}

/// What the gate's builds say about the checks of a [`GeneratedCarry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Proof {
    /// Each step passed in a build of the tree that lands.
    Passed(Vec<Check>),
    /// A build may still come: why.
    Waiting(String),
    /// No check, no carry: why.
    Refused(String),
}

/// One step that passed, and the build that ran it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Check {
    pub(crate) step: String,
    pub(crate) build: String,
    pub(crate) verdict: String,
    pub(crate) tree: String,
}

/// What one required build verdict holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Evidence {
    /// A judged build, from its summary.
    Built {
        verdict: String,
        id: String,
        tree: Option<String>,
        steps: Vec<(String, StepStatus)>,
    },
    /// Being built or not asked yet: what.
    Open(String),
    /// Judged nothing: why.
    Unjudged(String),
}

/// The steps' proof from `evidence`, for the tree that lands (`None` when Git cannot say).
pub(crate) fn judge(carry: &GeneratedCarry, landing: Option<&str>, evidence: &[Evidence]) -> Proof {
    if evidence.is_empty() {
        return Proof::Refused(
            "no gate build is required here, so none checked the generated files".into(),
        );
    }
    if carry.steps.is_empty() {
        return Proof::Refused("no declared step checks the generated files".into());
    }
    let Some(landing) = landing else {
        return Proof::Refused("the tree that lands cannot be computed".into());
    };
    let mut checks = Vec::new();
    for step in &carry.steps {
        let mut open = Vec::new();
        let mut why = Vec::new();
        let mut passed = None;
        for e in evidence {
            match e {
                Evidence::Open(d) => open.push(d.clone()),
                Evidence::Unjudged(d) => why.push(d.clone()),
                Evidence::Built {
                    verdict,
                    id,
                    tree,
                    steps,
                } => {
                    if tree.as_deref() != Some(landing) {
                        why.push(format!(
                            "{verdict} build {id} ran {step} on {}, not the tree that lands {}",
                            tree.as_deref().map_or("an unrecorded tree", short),
                            short(landing)
                        ));
                        continue;
                    }
                    match steps.iter().find(|(n, _)| n == step).map(|(_, s)| *s) {
                        Some(StepStatus::Pass) => {
                            passed.get_or_insert_with(|| Check {
                                step: step.clone(),
                                build: id.clone(),
                                verdict: verdict.clone(),
                                tree: landing.to_string(),
                            });
                        }
                        Some(status) => why.push(format!(
                            "{verdict} build {id}: step {step} {}",
                            status.as_str()
                        )),
                        None => why.push(format!("{verdict} build {id} has no step {step}")),
                    }
                }
            }
        }
        match passed {
            Some(check) => checks.push(check),
            None if !open.is_empty() => return Proof::Waiting(open.join("; ")),
            None => return Proof::Refused(why.join("; ")),
        }
    }
    Proof::Passed(checks)
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

/// The evidence of each required verdict, read from the builds' summaries.
pub(crate) async fn evidence(
    bus: Option<&Bus>,
    repo: &str,
    verdicts: &[(String, VerdictState)],
) -> Result<Vec<Evidence>> {
    let mut out = Vec::new();
    for (name, state) in verdicts {
        out.push(match state {
            VerdictState::Pass(raw) | VerdictState::Fail(raw) => {
                built(bus, repo, name, raw).await?
            }
            VerdictState::Building(d) => Evidence::Open(format!("{name}: {d}")),
            VerdictState::Missing(d) => Evidence::Open(match d {
                Some(d) => format!("{name}: {d}"),
                None => format!("{name}: no build yet"),
            }),
            VerdictState::NotRun(d) => Evidence::Unjudged(format!("{name} not run: {d}")),
        });
    }
    Ok(out)
}

async fn built(bus: Option<&Bus>, repo: &str, name: &str, raw: &str) -> Result<Evidence> {
    let Some(id) = VerdictValue::parse(raw).and_then(|v| v.id) else {
        return Ok(Evidence::Unjudged(format!("{name} verdict names no build")));
    };
    let Some(bus) = bus else {
        return Ok(Evidence::Unjudged(format!("{name}: no hub connection")));
    };
    let summary = hgl_ai_build_client::store::run_get(bus, &id)
        .await
        .map_err(|e| Error::Invalid(e.to_string()))?;
    let Some(s) = summary.filter(|s| s.repo == repo && !s.dirty && !s.worktree) else {
        return Ok(Evidence::Unjudged(format!(
            "{name} build {id} has no record of this repository"
        )));
    };
    Ok(Evidence::Built {
        verdict: name.to_string(),
        id,
        tree: s.tree,
        steps: s.steps.iter().map(|x| (x.name.clone(), x.status)).collect(),
    })
}

/// The repository's declaration in its active recipe. A recipe the hub cannot give is no
/// declaration: the carry is as it was.
pub(crate) async fn declared(bus: Option<&Bus>, repo: &str) -> Vec<Generated> {
    let Some(bus) = bus else { return Vec::new() };
    hgl_ai_build_client::store::recipe_get(bus, repo, None)
        .await
        .ok()
        .flatten()
        .map(|r| r.recipe.generated)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LANDS: &str = "1111111111111111111111111111111111111111";
    const OTHER: &str = "2222222222222222222222222222222222222222";

    fn carry() -> GeneratedCarry {
        GeneratedCarry {
            ancestors: vec!["a".repeat(40)],
            files: vec!["map.json".into()],
            steps: vec!["check".into()],
        }
    }

    fn built(tree: &str, status: Option<StepStatus>) -> Evidence {
        Evidence::Built {
            verdict: "linux".into(),
            id: "b1".into(),
            tree: Some(tree.into()),
            steps: status.map(|s| ("check".into(), s)).into_iter().collect(),
        }
    }

    #[test]
    fn a_passed_step_on_the_landing_tree_proves_the_check() {
        let proof = judge(
            &carry(),
            Some(LANDS),
            &[built(LANDS, Some(StepStatus::Pass))],
        );
        assert_eq!(
            proof,
            Proof::Passed(vec![Check {
                step: "check".into(),
                build: "b1".into(),
                verdict: "linux".into(),
                tree: LANDS.into(),
            }])
        );
    }

    #[test]
    fn no_check_no_carry_and_the_reason_says_which() {
        for (status, word) in [
            (Some(StepStatus::Skipped), "skipped"),
            (Some(StepStatus::Fail), "fail"),
            (Some(StepStatus::NotRun), "not-run"),
            (None, "has no step check"),
        ] {
            let Proof::Refused(why) = judge(&carry(), Some(LANDS), &[built(LANDS, status)]) else {
                panic!("{word}");
            };
            assert!(why.contains(word), "{word}: {why}");
        }
        let Proof::Refused(why) = judge(
            &carry(),
            Some(LANDS),
            &[built(OTHER, Some(StepStatus::Pass))],
        ) else {
            panic!("another tree");
        };
        assert!(why.contains("not the tree that lands"), "{why}");
        assert!(matches!(
            judge(&carry(), None, &[built(LANDS, Some(StepStatus::Pass))]),
            Proof::Refused(_)
        ));
        assert!(matches!(
            judge(&carry(), Some(LANDS), &[]),
            Proof::Refused(_)
        ));
        assert!(matches!(
            judge(
                &carry(),
                Some(LANDS),
                &[Evidence::Unjudged("linux not run".into())]
            ),
            Proof::Refused(_)
        ));
    }

    #[test]
    fn a_build_still_to_come_waits_and_a_passing_one_elsewhere_wins() {
        let open = Evidence::Open("linux: queued".into());
        assert!(matches!(
            judge(&carry(), Some(LANDS), std::slice::from_ref(&open)),
            Proof::Waiting(_)
        ));
        assert!(matches!(
            judge(
                &carry(),
                Some(LANDS),
                &[open, built(LANDS, Some(StepStatus::Pass))]
            ),
            Proof::Passed(_)
        ));
    }

    #[test]
    fn a_carry_with_no_step_to_check_proves_nothing() {
        let none = GeneratedCarry {
            steps: Vec::new(),
            ..carry()
        };
        for evidence in [
            vec![built(LANDS, Some(StepStatus::Pass))],
            vec![Evidence::Open("linux: queued".into())],
        ] {
            assert!(matches!(
                judge(&none, Some(LANDS), &evidence),
                Proof::Refused(_)
            ));
        }
    }

    #[test]
    fn every_step_of_the_files_must_pass() {
        let mut two = carry();
        two.steps.push("other".into());
        let Proof::Refused(why) = judge(&two, Some(LANDS), &[built(LANDS, Some(StepStatus::Pass))])
        else {
            panic!("second step");
        };
        assert!(why.contains("no step other"), "{why}");
    }

    #[test]
    fn steps_come_from_the_declarations_that_own_the_files() {
        let declared = [
            Generated {
                step: "one".into(),
                paths: vec!["a".into()],
            },
            Generated {
                step: "two".into(),
                paths: vec!["b".into()],
            },
        ];
        let files = ["b".to_string()].into();
        let c = GeneratedCarry::new(&declared, vec![], &files);
        assert_eq!(
            (c.files, c.steps),
            (vec!["b".to_string()], vec!["two".to_string()])
        );
    }
}
