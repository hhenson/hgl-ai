//! A release cut gates on the steps the nightly runs (hgl-ai#2441).
//!
//! The recipe declares which paths make a pull request a release cut and which steps its
//! passing builds must hold ([`Release`]). The builder plans such a pull request as the
//! nightly. This module is the gate's side: a `pass` whose own summary lacks any of those
//! steps, passed, on its platform is no pass of a release cut.

use hgl_ai_build_client::recipe::{Recipe, Release};
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{StepStatus, VerdictValue, verdict_platform};

use super::VerdictResult;
use crate::builds::VerdictState;
use crate::forge::ChangedPath;

/// The active recipe of a repository that declares a release gate.
pub(crate) struct Declared {
    recipe: Recipe,
    release: Release,
}

/// The repository's release declaration in its active recipe. A recipe the hub cannot give
/// declares none: the gate is as it was.
pub(crate) async fn declared(bus: Option<&Bus>, repo: &str) -> Option<Declared> {
    let stored = hgl_ai_build_client::store::recipe_get(bus?, repo, None)
        .await
        .ok()??;
    let recipe = stored.recipe;
    let release = recipe.release.clone()?;
    Some(Declared { recipe, release })
}

impl Declared {
    /// Whether the change touches a release path, by either name of a moved file.
    pub(crate) fn cuts_a_release(&self, changed: &[ChangedPath]) -> bool {
        changed.iter().any(|c| {
            self.release.covers(&c.path)
                || c.previous_path
                    .as_deref()
                    .is_some_and(|p| self.release.covers(p))
        })
    }

    /// The required steps of `platform` that `steps` do not show passed.
    fn lacking(
        &self,
        platform: hgl_ai_proto::build::Platform,
        steps: &[(String, StepStatus)],
    ) -> Vec<String> {
        self.release
            .steps_on(&self.recipe, platform)
            .into_iter()
            .filter(|n| {
                !steps
                    .iter()
                    .any(|(name, status)| name == n && *status == StepStatus::Pass)
            })
            .map(str::to_string)
            .collect()
    }

    /// `states` of a release cut, each `pass` held to the required steps. One that lacks
    /// them, or whose build cannot be read, is a build that did not judge the release.
    pub(crate) async fn demand(
        &self,
        bus: Option<&Bus>,
        repo: &str,
        changed: &[ChangedPath],
        states: Vec<VerdictResult>,
    ) -> Vec<VerdictResult> {
        if !self.cuts_a_release(changed) {
            return states;
        }
        let mut out = Vec::with_capacity(states.len());
        for (name, state) in states {
            let state = match state {
                VerdictState::Pass(raw) => self.held(bus, repo, &name, raw).await,
                other => other,
            };
            out.push((name, state));
        }
        out
    }

    async fn held(&self, bus: Option<&Bus>, repo: &str, name: &str, raw: String) -> VerdictState {
        let refuse = |why: String| VerdictState::NotRun(format!("a release cut: {why}"));
        let (Some(platform), Some(id)) = (
            verdict_platform(name),
            VerdictValue::parse(&raw).and_then(|v| v.id),
        ) else {
            return refuse(format!("{name} verdict names no build or platform"));
        };
        let summary = match bus {
            Some(bus) => hgl_ai_build_client::store::run_get(bus, &id).await,
            None => return refuse(format!("{name} build {id} cannot be read without a hub")),
        };
        let Some(s) = summary.ok().flatten().filter(|s| s.repo == repo) else {
            return refuse(format!(
                "{name} build {id} has no record of this repository"
            ));
        };
        let steps: Vec<_> = s.steps.iter().map(|x| (x.name.clone(), x.status)).collect();
        let lacking = self.lacking(platform, &steps);
        if lacking.is_empty() {
            VerdictState::Pass(raw)
        } else {
            refuse(format!(
                "{name} build {id} lacks passed {} (the nightly's steps)",
                lacking.join(", ")
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::build::Platform;

    const RECIPE: &str = r#"
repo = "demo"
[release]
paths = ["docs/releases", "VERSION"]
steps = ["test-full", "sdk-full", "macos-sdk-full"]
[[step]]
name = "test"
on = ["pull-request"]
run = "true"
[[step]]
name = "test-full"
on = ["nightly", "release"]
run = "true"
[[step]]
name = "sdk-full"
on = ["nightly"]
platforms = ["linux"]
run = "true"
[[step]]
name = "macos-sdk-full"
on = ["nightly"]
platforms = ["macos"]
run = "true"
"#;

    fn declared() -> Declared {
        let recipe = Recipe::parse(RECIPE).unwrap();
        let release = recipe.release.clone().unwrap();
        Declared { recipe, release }
    }

    fn changed(path: &str, previous: Option<&str>) -> ChangedPath {
        ChangedPath {
            path: path.into(),
            previous_path: previous.map(str::to_string),
            status: "modified".into(),
        }
    }

    fn passed(names: &[&str]) -> Vec<(String, StepStatus)> {
        names
            .iter()
            .map(|n| (n.to_string(), StepStatus::Pass))
            .collect()
    }

    #[test]
    fn a_release_path_or_what_moved_from_one_cuts_a_release() {
        let d = declared();
        for (path, previous, cut) in [
            ("docs/releases/2026.12.6.md", None, true),
            ("docs/releases/2026.12.6/guards.hgl", None, true),
            ("VERSION", None, true),
            ("docs/releases", None, true),
            ("docs/releases-old.md", None, false),
            ("crates/a.rs", None, false),
            ("docs/x.md", Some("docs/releases/a.md"), true),
        ] {
            assert_eq!(d.cuts_a_release(&[changed(path, previous)]), cut, "{path}");
        }
        assert!(!d.cuts_a_release(&[]));
    }

    #[test]
    fn each_platform_is_held_to_the_required_steps_that_run_on_it() {
        let d = declared();
        assert!(
            d.lacking(Platform::Linux, &passed(&["test-full", "sdk-full"]))
                .is_empty()
        );
        assert!(
            d.lacking(Platform::Macos, &passed(&["test-full", "macos-sdk-full"]))
                .is_empty()
        );
        // The reduced gate's steps are not the nightly's.
        assert_eq!(
            d.lacking(Platform::Linux, &passed(&["test"])),
            ["test-full", "sdk-full"]
        );
        assert_eq!(
            d.lacking(Platform::Macos, &passed(&["test-full", "sdk-full"])),
            ["macos-sdk-full"]
        );
        // Present but not passed is lacking.
        let skipped = vec![
            ("test-full".to_string(), StepStatus::Pass),
            ("sdk-full".to_string(), StepStatus::Skipped),
        ];
        assert_eq!(d.lacking(Platform::Linux, &skipped), ["sdk-full"]);
    }

    #[tokio::test]
    async fn without_a_release_path_the_reduced_gate_stands() {
        let d = declared();
        let states = vec![("linux".to_string(), VerdictState::Pass("raw".into()))];
        let out = d
            .demand(
                None,
                "demo",
                &[changed("crates/a.rs", None)],
                states.clone(),
            )
            .await;
        assert_eq!(out, states);
    }

    #[tokio::test]
    async fn a_release_cut_refuses_a_pass_it_cannot_show_held_to_the_steps() {
        let d = declared();
        let states = vec![
            ("linux".to_string(), VerdictState::Pass("raw".into())),
            ("mac".to_string(), VerdictState::Fail("raw".into())),
        ];
        let out = d
            .demand(None, "demo", &[changed("VERSION", None)], states)
            .await;
        assert!(matches!(&out[0].1, VerdictState::NotRun(why) if why.contains("a release cut")));
        assert!(matches!(&out[1].1, VerdictState::Fail(_)));
    }
}
