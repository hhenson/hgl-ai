//! Rename the repository's label objects in place, preserving their issue and PR history.
use std::collections::BTreeSet;

use hgl_ai_config::WorkLabel;
use serde::Serialize;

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
    let path = format!("repos/{}/labels", settings.full(repo));
    let existing = exec::get_list(gh, &format!("{path}?per_page=100"))
        .await?
        .into_iter()
        .map(|label| {
            label["name"]
                .as_str()
                .map(str::to_ascii_lowercase)
                .ok_or_else(|| invalid("invalid GitHub label response"))
        })
        .collect::<Result<BTreeSet<_>>>()?;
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
            exec::write(
                gh,
                "PATCH",
                &format!("{path}/{}", rename.from),
                &[("new_name", &rename.to)],
            )
            .await?;
        }
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{exec::fake::FakeGh, testutil::settings};

    #[tokio::test]
    async fn preview_apply_and_retry_rename_only_existing_legacy_objects() {
        let mut s = settings();
        s.repos = vec!["demo".into()];
        s.work_labels.insert(
            "demo".into(),
            serde_json::from_str(r#"{"ready":"Up next"}"#).unwrap(),
        );
        let list = "/labels?per_page=100";
        for apply in [false, true] {
            let gh = FakeGh::default()
                .on(
                    list,
                    r#"[{"name":"CODEX"},{"name":"priority"},{"name":"codex-ready"}]"#,
                )
                .on("-X PATCH", "{}");
            let plan = migrate(&gh, &s, "demo", apply).await.unwrap();
            assert_eq!(
                plan.iter()
                    .map(|r| (r.from, r.to.as_str()))
                    .collect::<Vec<_>>(),
                [("codex", "Up next"), ("codex-ready", "pr-ready")]
            );
            let calls = gh.calls();
            assert_eq!(calls.len(), if apply { 3 } else { 1 });
            if apply {
                assert!(calls[1].ends_with("/labels/codex -f new_name=Up next"));
                assert!(calls[2].ends_with("/labels/codex-ready -f new_name=pr-ready"));
            }
        }
        let gh = FakeGh::default().on(list, r#"[{"name":"Up next"},{"name":"pr-ready"}]"#);
        assert!(migrate(&gh, &s, "demo", true).await.unwrap().is_empty());
        assert_eq!(gh.calls().len(), 1);
    }

    #[tokio::test]
    async fn collision_refuses_the_whole_plan_before_writing() {
        let mut s = settings();
        s.repos = vec!["demo".into()];
        let gh = FakeGh::default().on(
            "/labels?",
            r#"[{"name":"codex"},{"name":"codex-ready"},{"name":"PR-Ready"}]"#,
        );
        assert!(
            migrate(&gh, &s, "demo", true)
                .await
                .unwrap_err()
                .to_string()
                .contains("both labels exist")
        );
        assert_eq!(gh.calls().len(), 1);
    }
}
