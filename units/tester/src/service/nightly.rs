//! Commit the whole tick before the first run. A later delivery must
//! resume that selection even if the builder's inventory has changed.
use super::*;

pub(super) async fn runs(h: &dyn Hub, lane: &Lane, m: &Message) -> Result<Vec<Value>> {
    let host = &lane.cfg.host;
    let id = &m.env.id;
    let name = format!("doc.tester.nightly.{id}");
    let tick = json!({"env":m.env.fixed(),"body":m.body});
    let read = || async { Ok(h.doc_get(&name).await?) };
    let mut saved = match retry_unreachable(h, id, read).await? {
        Some(doc) => doc,
        None => {
            let runs = select(h, lane, m).await?;
            let plan = json!({"tick": tick, "host":host, "runs": runs});
            ensure!(
                serde_json::to_vec(&plan)?.len() <= hgl_ai_kit::hub::nats::MAX_DOC_BYTES,
                "nightly plan exceeds hub document limit"
            );
            match h.doc_create(&name, plan).await {
                Ok(_) => return Ok(runs),
                Err(e @ (HubError::Conflict { .. } | HubError::Unreachable { .. })) => {
                    retry_unreachable(h, id, read).await?.ok_or(e)?
                }
                Err(e) => return Err(e.into()),
            }
        }
    };
    ensure!(saved.value["tick"] == tick, "tick id names another nightly");
    ensure!(saved.value["host"] == *host, "wrong nightly host");
    Ok(serde_json::from_value(saved.value["runs"].take())?)
}

/// Why a recipe gave no answer, for the log. The parser quotes the line it
/// refuses, with any environment values in it, so only the place is told.
fn why(e: &anyhow::Error) -> String {
    use crate::recipe::RecipeError::Parse;
    let text = match e.downcast_ref() {
        Some(Parse(text)) => {
            let place = text.lines().next().unwrap_or_default();
            match place.starts_with("TOML parse error at line ") {
                true => place.to_owned(),
                false => "TOML parse error".into(),
            }
        }
        _ => e.to_string(),
    };
    crate::redact::single_line(&text, HUB_MESSAGE)
}

async fn select(h: &dyn Hub, lane: &Lane, m: &Message) -> Result<Vec<Value>> {
    // The plan is final. A host that can check no document plans nothing
    // now, and the tick comes again.
    lane.can_check_builds()?;
    let mut newest = std::collections::BTreeMap::new();
    for name in h.doc_keys(lane::BUILDS).await? {
        let Some(doc) = h.doc_get(&name).await? else {
            continue;
        };
        let build = doc.value;
        if build["purpose"] != "artifact"
            || build["status"] != "pass"
            || !lane::compatible(&build)
            || !build["replaced"].is_null()
            // An omission leaves the artifact incomplete, and no proof.
            || !build["without"].is_null()
        {
            continue;
        }
        // One bad document must not cost the other units their night.
        if let Err(e) = lane.check_build(&name, &build) {
            tracing::warn!(%name, %e, "build left out of the night");
            continue;
        }
        // No seat asks for an artifact, and a run for one could not be planned.
        if !matches!(crate::asker::target(&build), Ok(None)) {
            tracing::warn!(%name, "build with an asking seat left out of the night");
            continue;
        }
        let k = (
            field(&build, "repo")?.to_owned(),
            field(&build, "unit")?.to_owned(),
        );
        let stamp = (
            field(&build, "started_at")?.to_owned(),
            field(&build, "id")?.to_owned(),
        );
        if newest.get(&k).is_none_or(|(s, _)| &stamp > s) {
            newest.insert(k, (stamp, build));
        }
    }
    // Ask for the recipes together: a builder that is away costs the tick
    // one wait, not one for each unit.
    let platform = crate::build::Platform::current().context("unsupported platform")?;
    let mut runs = Vec::new();
    let read = newest.into_values().map(|((_, id), b)| async move {
        let recipe = lane.recipe(h, &b).await;
        (id, b, recipe)
    });
    for (build, b, recipe) in futures::future::join_all(read).await {
        match recipe {
            Ok(r) if !crate::driver::has_night_tests(&r, platform) => continue,
            Ok(_) => {}
            // The run states what is wrong with its artifact. Leaving it
            // out here would hide a night that was due.
            Err(e) => {
                tracing::warn!(%build, why = %why(&e), "night planned without its recipe");
            }
        }
        let id = next_id(m, &build);
        runs.push(plan::event(h, &lane.cfg.host, &id, m, &b)?);
    }
    Ok(runs)
}

#[test]
fn a_refused_recipe_is_logged_without_its_text() {
    let secret = "hunter2-plain-value";
    let long = "x".repeat(4000);
    for (text, told) in [
        (
            format!("repo='demo'\nenv={{A='{secret}' B='{long}'}}\n"),
            "TOML parse error at line 2",
        ),
        (
            format!("repo='demo'\nenv='{secret}'\n"),
            "TOML parse error at line 2",
        ),
        (format!("repo=1\n#{secret}\n"), "TOML parse error at line 1"),
        ("env={}\n".into(), "TOML parse error"),
    ] {
        let e = crate::Recipe::parse(&text).unwrap_err();
        let told_now = why(&e.into());
        assert!(told_now.starts_with(told), "{told_now}");
        assert!(!told_now.contains(secret) && told_now.len() <= HUB_MESSAGE);
    }
    let other = why(&anyhow::anyhow!("token=abc\n{long}"));
    assert!(other.starts_with("[redacted]\\n") && other.len() <= HUB_MESSAGE);
}
