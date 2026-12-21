use crate::{
    evidence::{Target, originals},
    schema,
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::Message;

pub(super) struct Labels {
    pub issue: Vec<String>,
    pub pr: Vec<String>,
}

fn names(m: &Message, schema_id: &str) -> Result<Vec<String>> {
    ensure!(schema::accepts(schema_id, &m.body), "invalid label event");
    let names: Vec<String> = serde_json::from_value(m.body["names"].clone())?;
    ensure!(
        m.body["labels"]
            .as_array()
            .is_some_and(|ids| ids.len() == names.len())
            && names.iter().all(|s| !s.is_empty()),
        "incomplete labels"
    );
    Ok(names)
}

/// Fold originals in EVT order. A later partial comparison or label removal
/// invalidates prior evidence. The comparison is a completeness check only:
/// Git supplies the paths for both tier and signoff.
pub(super) fn labels(t: Target<'_>, events: &[Message]) -> Result<Labels> {
    let mut issue = None;
    let mut pr = None;
    let mut comparison = None;
    for m in originals(events).map_err(anyhow::Error::msg)? {
        let Some(a) = &m.env.about else { continue };
        if a.repo.as_deref() != Some(t.repo) || m.env.sender != "forge" || m.env.v != 1 {
            continue;
        }
        let kind = m.body["kind"].as_str();
        if m.env.kind == "evt.forge.issue"
            && kind == Some("issue-labelled")
            && m.body["number"] == t.issue
        {
            issue = Some(m);
        }
        if m.env.kind != "evt.forge.pr" || a.pr != Some(t.pr) {
            continue;
        }
        match kind {
            Some("pull-request-labelled") => pr = Some(m),
            Some("pull-request-opened" | "pull-request-synchronized") => comparison = Some(m),
            Some("pull-request-closed" | "pull-request-merged") => anyhow::bail!("PR closed"),
            _ => {}
        }
    }
    let comparison = comparison.context("missing PR comparison")?;
    ensure!(
        comparison
            .env
            .about
            .as_ref()
            .and_then(|a| a.head.as_deref())
            == Some(t.head),
        "stale PR comparison"
    );
    let body = &comparison.body;
    ensure!(
        schema::accepts("evt.forge.pr.v1", body) && body["whole"] == true,
        "incomplete PR comparison"
    );
    let pr = pr.context("missing PR labels")?;
    ensure!(
        pr.env
            .about
            .as_ref()
            .and_then(|a| a.head.as_deref())
            .is_none_or(|head| head == t.head),
        "stale PR labels"
    );
    Ok(Labels {
        issue: names(issue.context("missing task labels")?, "evt.forge.issue.v1")?,
        pr: names(pr, "evt.forge.pr.v1")?,
    })
}
