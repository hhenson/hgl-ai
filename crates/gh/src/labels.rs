//! Rename the repository's label objects in place, preserving their issue and PR history.
use std::collections::BTreeSet;

use hgl_ai_config::WorkLabel;
use serde::Serialize;

use crate::forge::{self, ForgeWrite};
use crate::{Result, Settings, exec, invalid};

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Rename {
    pub from: &'static str,
    pub to: String,
}

pub async fn migrate(
    gh: &impl exec::Gh,
    settings: &Settings,
    repo: &str,
    apply: bool,
) -> Result<Vec<Rename>> {
    if !settings.repos.iter().any(|configured| configured == repo) {
        return Err(invalid("expected a configured repository"));
    }
    let forge = forge::for_repo(gh, settings, repo)?;
    let existing = forge
        .repo_label_names(repo)
        .await?
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    let labels = settings.work_labels(repo);
    let mut plan = Vec::new();
    for kind in WorkLabel::ALL {
        let from = kind.legacy();
        if existing.contains(from) {
            let to = labels.name(kind);
            if existing.contains(&to.to_ascii_lowercase()) {
                return Err(invalid(format!(
                    "cannot rename {from} to {to}: both labels exist"
                )));
            }
            plan.push(Rename {
                from,
                to: to.to_owned(),
            });
        }
    }
    if apply {
        for rename in &plan {
            forge.rename_label(repo, rename.from, &rename.to).await?;
        }
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::http::Method;
    use crate::testutil::forgejo::Fixture;
    use serde_json::json;

    fn demo(labels: &[&str]) -> Fixture {
        let mut fx = Fixture::new(&["demo"]);
        fx.s.work_labels.insert(
            "demo".into(),
            serde_json::from_str(r#"{"ready":"Up next"}"#).unwrap(),
        );
        fx.api
            .set(|r| r.labels = (1..).zip(labels.iter().map(|s| s.to_string())).collect());
        fx
    }

    #[tokio::test]
    async fn preview_apply_and_retry_rename_only_existing_legacy_objects() {
        // The mixed-case apply remains on GitHub pending #1837.
        let fx = demo(&["codex", "priority", "codex-ready"]);
        for apply in [false, true] {
            let plan = fx.run(migrate(&fx.gh, &fx.s, "demo", apply)).await.unwrap();
            assert_eq!(
                plan.iter()
                    .map(|r| (r.from, r.to.as_str()))
                    .collect::<Vec<_>>(),
                [("codex", "Up next"), ("codex-ready", "pr-ready")]
            );
            let calls = fx.api.calls();
            // One list per plan, plus a fresh ID lookup before each PATCH.
            assert_eq!(calls.len(), if apply { 6 } else { 1 });
            if apply {
                for (i, id, name) in [(3, 1, "Up next"), (5, 3, "pr-ready")] {
                    assert_eq!(calls[i].method, Method::Patch);
                    assert_eq!(
                        calls[i].path,
                        format!("repos/{}/labels/{id}", fx.s.full("demo"))
                    );
                    assert_eq!(calls[i].body, Some(json!({"name":name})));
                }
            }
        }
        assert!(
            fx.run(migrate(&fx.gh, &fx.s, "demo", true))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(fx.api.calls().len(), 7);
    }

    #[tokio::test]
    async fn collision_refuses_the_whole_plan_before_writing() {
        let fx = demo(&["codex", "codex-ready", "PR-Ready"]);
        assert!(
            fx.run(migrate(&fx.gh, &fx.s, "demo", true))
                .await
                .unwrap_err()
                .to_string()
                .contains("both labels exist")
        );
        let calls = fx.api.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, Method::Get);
    }
}
