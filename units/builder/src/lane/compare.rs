//! A marked step's comparison base in work identity and Ready reuse (hgl-ai#2913).
use crate::{driver::Options, exec::Workspace, recipe::Recipe, request};
use anyhow::Result;
use serde_json::{Value, json};

/// The options that decide a request's base-marker handling. `Lane::prepare`
/// extends them, and placement reads the same ones before delivery.
pub(crate) fn planning(b: &Value, purpose: &str) -> Result<Options> {
    Ok(Options {
        gate: purpose == "gate",
        ready: purpose == "ready",
        only: serde_json::from_value(b["steps"].clone())?,
        trigger: request::trigger(b),
        ..Default::default()
    })
}

/// Placement's view: the request skips a strict marker on its lane.
pub(crate) fn unbased_request(b: &Value) -> bool {
    b["base"].is_null()
        && b["purpose"]
            .as_str()
            .and_then(|p| planning(b, p).ok())
            .is_some_and(|o| o.implicit_iteration())
}

fn marked(recipe: &Recipe) -> bool {
    recipe.steps.iter().any(|s| s.requires_base())
}

/// What a marked recipe's result depends on besides its tree: the exact
/// prepared base and whether an unbased iteration skipped its strict steps.
/// Without a base, a fallback reads a shared ref such as `origin/main`
/// while it runs, which another task can move after preparation. Nothing
/// pins that input, so the job's own `id` keeps it from sharing or replay.
/// `None` for an unmarked recipe keeps its earlier identity.
pub(crate) fn comparison(
    recipe: &Recipe,
    ws: &Workspace,
    opts: &Options,
    id: &str,
) -> Option<Value> {
    marked(recipe).then(|| {
        let mut c = json!({"base":ws.base_sha,"unbased":opts.unbased_iteration(ws)});
        if ws.base_sha.is_none() {
            c["unshared"] = id.into();
        }
        c
    })
}

/// A Ready result answers a gate only for the base it compared, so a marked
/// recipe needs a prepared base. `ready_key` then binds that exact base.
pub(crate) fn ready_reusable(recipe: &Recipe, ws: &Workspace) -> bool {
    ws.base_sha.is_some() || !marked(recipe)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admit::{Identity, LaneFacts};
    use crate::build::Trigger;

    const ID: &str = "20261218-163500-4c2a19";

    fn ws(base: Option<&str>) -> Workspace {
        Workspace {
            src: "src".into(),
            build: "build".into(),
            tmp: "tmp".into(),
            job: Some("job".into()),
            clone: None,
            base_sha: base.map(String::from),
            slot: true,
        }
    }

    fn iterate() -> Options {
        Options {
            trigger: Trigger::PullRequest {
                base: None,
                full: false,
            },
            ..Default::default()
        }
    }

    fn gate() -> Options {
        Options {
            gate: true,
            ..iterate()
        }
    }

    /// The work and admission identity of one tree, as `Lane::prepare` forms it.
    fn key_at(recipe: &Recipe, ws: &Workspace, opts: &Options, id: &str) -> String {
        let mut inputs = json!({"tree":"t".repeat(40),"recipe":7});
        if let Some(c) = comparison(recipe, ws, opts, id) {
            inputs["compare"] = c;
        }
        let body = json!({"repo":"fixture","unit":"demo","purpose":"gate"});
        Identity::of(
            &body,
            &inputs,
            recipe,
            &LaneFacts::default(),
            None,
            &Value::Null,
        )
        .key()
    }

    fn key(recipe: &Recipe, ws: &Workspace, opts: &Options) -> String {
        key_at(recipe, ws, opts, ID)
    }

    fn marked_recipe() -> Recipe {
        Recipe::parse(include_str!("../../tests/fixtures/base-markers.toml")).unwrap()
    }

    /// The contract's Ready request body, unchanged.
    fn ready_body() -> Value {
        let ask: Value = serde_json::from_str(include_str!(
            "../../../../contracts/builder/req.builder.run.v2.examples/ok/ready.json"
        ))
        .unwrap();
        ask["body"].clone()
    }

    #[test]
    fn a_comparison_is_not_reused_across_bases_of_an_identical_tree() {
        let recipe = marked_recipe();
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        assert_eq!(
            key(&recipe, &ws(Some(&a)), &gate()),
            key(&recipe, &ws(Some(&a)), &gate())
        );
        assert_ne!(
            key(&recipe, &ws(Some(&a)), &gate()),
            key(&recipe, &ws(Some(&b)), &gate())
        );
        // Without a base, a verdict runs the strict guard while an
        // iteration skips it: neither may answer the other.
        assert_ne!(
            key(&recipe, &ws(None), &gate()),
            key(&recipe, &ws(None), &iterate())
        );
        // An explicit check also runs the guard.
        let explicit = Options {
            only: Some(vec!["compare".into()]),
            ..iterate()
        };
        assert_ne!(
            key(&recipe, &ws(None), &explicit),
            key(&recipe, &ws(None), &iterate())
        );
        assert_ne!(
            key(&recipe, &ws(None), &gate()),
            key(&recipe, &ws(Some(&a)), &gate())
        );
    }

    /// Two jobs at the same head, tree and fetched main: the shared ref can
    /// move after the first is prepared, while the second is attached or
    /// replays it. Neither may answer the other without a prepared base.
    #[test]
    fn an_unbased_fallback_shares_with_no_other_job() {
        let mut recipe = marked_recipe();
        recipe.steps.retain(|s| s.name != "compare");
        const LATER: &str = "20261218-163500-4c2a20";
        let ready = Options {
            ready: true,
            ..iterate()
        };
        for opts in [iterate(), gate(), ready] {
            let at = |id| key_at(&recipe, &ws(None), &opts, id);
            // A retaken checkout of the same job keeps its admission name.
            assert_eq!(at(ID), at(ID));
            assert_ne!(at(ID), at(LATER));
        }
        // A prepared base pins the comparison, so such jobs still share.
        let a = "a".repeat(40);
        let based = |id| key_at(&recipe, &ws(Some(&a)), &gate(), id);
        assert_eq!(based(ID), based(LATER));
    }

    #[test]
    fn a_fallback_marker_alone_still_binds_the_base() {
        let mut recipe = marked_recipe();
        recipe.steps.retain(|s| s.name != "compare");
        assert!(recipe.steps.iter().all(|s| !s.skip_without_base()));
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        assert_ne!(
            key(&recipe, &ws(Some(&a)), &gate()),
            key(&recipe, &ws(Some(&b)), &gate())
        );
        assert!(!ready_reusable(&recipe, &ws(None)));
    }

    #[test]
    fn an_unmarked_recipe_keeps_its_tree_identity() {
        let mut recipe = marked_recipe();
        recipe.steps.retain(|s| s.name == "ordinary");
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        assert_eq!(comparison(&recipe, &ws(Some(&a)), &gate(), ID), None);
        assert_eq!(comparison(&recipe, &ws(None), &iterate(), ID), None);
        assert_eq!(
            key(&recipe, &ws(Some(&a)), &gate()),
            key(&recipe, &ws(Some(&b)), &gate())
        );
        assert!(ready_reusable(&recipe, &ws(None)));
    }

    #[test]
    fn ready_answers_a_gate_only_with_a_prepared_base() {
        let recipe = marked_recipe();
        assert!(!ready_reusable(&recipe, &ws(None)));
        assert!(ready_reusable(&recipe, &ws(Some(&"a".repeat(40)))));
    }

    #[test]
    fn the_contract_ready_request_is_proof_not_an_iteration() {
        let b = ready_body();
        let ready = planning(&b, "ready").unwrap();
        assert!(ready.ready && !ready.implicit_iteration());
        assert!(!ready.unbased_iteration(&ws(None)));
        assert!(!unbased_request(&b));
        // The same body as an iteration is unbased; a base, steps or a
        // full flag make it explicit.
        let mut b = b;
        b["purpose"] = "iterate".into();
        assert!(
            planning(&b, "iterate")
                .unwrap()
                .unbased_iteration(&ws(None))
        );
        assert!(unbased_request(&b));
        for (field, value) in [
            ("base", json!("a".repeat(40))),
            ("steps", json!(["compare"])),
            ("full", json!(true)),
        ] {
            let mut explicit = b.clone();
            explicit[field] = value;
            assert!(!unbased_request(&explicit), "{field}");
        }
        assert!(!unbased_request(&json!({"purpose":"gate"})));
    }
}
