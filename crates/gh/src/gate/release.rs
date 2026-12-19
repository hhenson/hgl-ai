//! A release cut gates on the steps the nightly runs (hgl-ai#2441).
//!
//! The recipe declares which paths make a pull request a release cut and which steps its
//! passing builds must hold ([`Release`]). The builder plans such a pull request as the
//! nightly and, when every required step of its platform passed, writes `scope=release` in
//! its verdict: the protected value, never the build's run record, is the evidence. This
//! module is the gate's side: what a release cut is, and what a verdict of one must say.

use hgl_ai_bus::Bus;
use hgl_ai_proto::build::VerdictValue;

use crate::builds::{LandingTrees, VerdictState};

/// Whether a head merged onto its base is a release cut.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Cut {
    /// No declaration, or the landing tree changes no release path.
    No,
    /// The landing tree changes a release path.
    Yes,
    /// The recipe declares a release gate and the change could not be classified: why.
    Unknown(String),
}

/// `state` of one verdict as the gate may accept it for a pull request that is `cut`.
/// A `pass` of a release cut counts only with `scope=release`; where the change cannot be
/// classified no `pass` counts. Other states stand: they hold the merge already.
pub(crate) fn judge(state: VerdictState, cut: &Cut) -> VerdictState {
    match (cut, state) {
        (Cut::No, state) => state,
        (Cut::Yes, VerdictState::Pass(raw)) => {
            if VerdictValue::parse(&raw).is_some_and(|v| v.release) {
                VerdictState::Pass(raw)
            } else {
                VerdictState::NotRun(
                    "a release cut: the pass lacks scope=release, the nightly's steps passed"
                        .into(),
                )
            }
        }
        (Cut::Unknown(why), VerdictState::Pass(_)) => {
            VerdictState::Missing(Some(format!("release status unknown: {why}")))
        }
        (_, state) => state,
    }
}

/// Whether `head` merged onto `base` is a release cut under the recipe `revision` (the
/// active one when `None`): [`Cut::No`] where it declares no release gate. A recipe the hub
/// cannot give is an error, and so is a pinned revision it no longer holds.
pub(crate) async fn cut_of(
    bus: &Bus,
    trees: &LandingTrees,
    repo: &str,
    head: &str,
    base: &str,
    revision: Option<u64>,
) -> crate::Result<Cut> {
    let stored = hgl_ai_build_client::store::recipe_get(bus, repo, revision)
        .await
        .map_err(crate::store_err)?;
    if stored.is_none() && revision.is_some() {
        return Err(crate::Error::LandingStopped(
            "the pinned build recipe is gone".into(),
        ));
    }
    Ok(match stored.and_then(|s| s.recipe.release) {
        Some(release) => trees.release_cut(&release, head, base).await,
        None => Cut::No,
    })
}

/// The classification of a queue position, read from the projection at `url` that holds
/// its landing tree, under the recipe `recipe` its verdicts resolve: [`Cut::No`] where it
/// declares no release gate.
pub(crate) async fn position_cut(
    bus: &Bus,
    url: &str,
    repo: &str,
    head: &str,
    base: &str,
    recipe: u64,
) -> crate::Result<Cut> {
    cut_of(
        bus,
        &LandingTrees::local(url.to_owned()),
        repo,
        head,
        base,
        Some(recipe),
    )
    .await
}

/// Whether a path exemption must give way to the release gate: the active recipe
/// declares one and `head` merged onto `base` is, or may be, a release cut. A recipe the
/// hub cannot give is treated as declaring one: no build is skipped on a guess.
pub(crate) async fn precedes_exemption(
    bus: Option<&Bus>,
    trees: &LandingTrees,
    repo: &str,
    head: &str,
    base: &str,
    revision: Option<u64>,
) -> bool {
    let Some(bus) = bus else { return false };
    cut_of(bus, trees, repo, head, base, revision)
        .await
        .map_or(true, |cut| cut != Cut::No)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass(release: bool) -> VerdictState {
        let h = "a".repeat(40);
        VerdictState::Pass(format!(
            "{h} {h} pass 20261219-020000-a58a1a lab1 r5 tree={h}{}",
            if release { " scope=release" } else { "" }
        ))
    }

    #[test]
    fn a_release_cuts_pass_needs_the_builders_release_scope() {
        assert_eq!(judge(pass(false), &Cut::No), pass(false));
        assert_eq!(judge(pass(true), &Cut::Yes), pass(true));
        assert!(matches!(
            judge(pass(false), &Cut::Yes),
            VerdictState::NotRun(why) if why.contains("release cut")
        ));
    }

    #[test]
    fn an_unclassified_change_accepts_no_pass_and_other_states_stand() {
        let unknown = Cut::Unknown("git fetch failed".into());
        for release in [false, true] {
            assert!(matches!(
                judge(pass(release), &unknown),
                VerdictState::Missing(Some(why)) if why.contains("git fetch failed")
            ));
        }
        for state in [
            VerdictState::Fail("f".into()),
            VerdictState::Building("b".into()),
            VerdictState::NotRun("n".into()),
            VerdictState::Missing(None),
        ] {
            for cut in [Cut::Yes, unknown.clone()] {
                assert_eq!(judge(state.clone(), &cut), state);
            }
        }
    }
}
