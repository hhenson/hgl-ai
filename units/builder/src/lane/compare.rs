//! A marked step's comparison base in work identity and Ready reuse (hgl-ai#2913).
use crate::{driver::Options, exec::Workspace, recipe::Recipe};
use serde_json::{Value, json};

fn marked(recipe: &Recipe) -> bool {
    recipe.steps.iter().any(|s| s.requires_base())
}

/// What a marked recipe's result depends on besides its tree: the exact
/// prepared base and whether an unbased iteration skipped its strict steps.
/// `None` for an unmarked recipe keeps its earlier identity.
pub(crate) fn comparison(recipe: &Recipe, ws: &Workspace, opts: &Options) -> Option<Value> {
    marked(recipe).then(|| json!({"base":ws.base_sha,"unbased":opts.unbased_iteration(ws)}))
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

    /// The work and admission identity of one tree, as `Lane::prepare` forms it.
    fn key(recipe: &Recipe, ws: &Workspace, opts: &Options) -> String {
        let mut inputs = json!({"tree":"t".repeat(40),"recipe":7});
        if let Some(c) = comparison(recipe, ws, opts) {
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

    fn marked_recipe() -> Recipe {
        Recipe::parse(include_str!("../../tests/fixtures/base-markers.toml")).unwrap()
    }

    #[test]
    fn a_comparison_is_not_reused_across_bases_of_an_identical_tree() {
        let recipe = marked_recipe();
        let gate = Options {
            gate: true,
            ..iterate()
        };
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        assert_eq!(
            key(&recipe, &ws(Some(&a)), &gate),
            key(&recipe, &ws(Some(&a)), &gate)
        );
        assert_ne!(
            key(&recipe, &ws(Some(&a)), &gate),
            key(&recipe, &ws(Some(&b)), &gate)
        );
        // Without a base, a verdict runs the strict guard while an
        // iteration skips it: neither may answer the other.
        assert_ne!(
            key(&recipe, &ws(None), &gate),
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
            key(&recipe, &ws(None), &gate),
            key(&recipe, &ws(Some(&a)), &gate)
        );
    }

    #[test]
    fn a_fallback_marker_alone_still_binds_the_base() {
        let mut recipe = marked_recipe();
        recipe.steps.retain(|s| s.name != "compare");
        assert!(recipe.steps.iter().all(|s| !s.skip_without_base()));
        let gate = Options {
            gate: true,
            ..iterate()
        };
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        assert_ne!(
            key(&recipe, &ws(Some(&a)), &gate),
            key(&recipe, &ws(Some(&b)), &gate)
        );
        assert!(!ready_reusable(&recipe, &ws(None)));
    }

    #[test]
    fn an_unmarked_recipe_keeps_its_tree_identity() {
        let mut recipe = marked_recipe();
        recipe.steps.retain(|s| s.name == "ordinary");
        let gate = Options {
            gate: true,
            ..iterate()
        };
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        assert_eq!(comparison(&recipe, &ws(Some(&a)), &gate), None);
        assert_eq!(
            key(&recipe, &ws(Some(&a)), &gate),
            key(&recipe, &ws(Some(&b)), &gate)
        );
        assert!(ready_reusable(&recipe, &ws(None)));
    }

    #[test]
    fn ready_answers_a_gate_only_with_a_prepared_base() {
        let recipe = marked_recipe();
        assert!(!ready_reusable(&recipe, &ws(None)));
        assert!(ready_reusable(&recipe, &ws(Some(&"a".repeat(40)))));
    }
}
