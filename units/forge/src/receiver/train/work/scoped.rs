//! Resolve the task of each locked PR and the repository gate's records.
//! Flow marks also cite the repository gate events for the train.
use super::*;
use crate::receiver::flow::identity;
use crate::receiver::train::Landing;
use crate::receiver::train::scope::RepositoryGate;

pub(in crate::receiver::train) fn verify(
    cfg: &Config,
    tasks: &hub::Tasks,
    owner: &str,
    dir: &std::path::Path,
    land: &Landing,
    tree: &str,
    repository: Option<&RepositoryGate>,
) -> Result<(
    Option<hub::Related>,
    std::collections::BTreeSet<String>,
    Vec<hub::Bound>,
)> {
    let (_, bounds) = land.evidence().context("missing scoped evidence")?;
    let canonical = tasks
        .compile
        .as_ref()
        .map_or(tasks.repo.as_str(), |c| c.repo.as_str());
    ensure!(!canonical.is_empty(), "missing canonical repository");
    let full = format!("{owner}/{canonical}");
    let mut schemas = Contracts::built().ok().context("missing proof contracts")?;
    let mut related = None;
    let mut compile_events = std::collections::BTreeSet::new();
    let mut compile_docs = Vec::new();
    hub::within(&hub::runtime()?, wait(&cfg.hub_wait)?, async {
        let source = hub::Reader::open(cfg).await?;
        let inputs = land.inputs();
        let mut risks = Vec::new();
        for member in &inputs {
            let bound = tasks.risk_for(bounds, canonical, member.pr)?;
            let data = source
                .exact(&bound.stream, &bound.subject, bound.after)
                .await?;
            crate::receiver::unique::check(&data)?;
            let doc: Value = serde_json::from_slice(&data)
                .ok()
                .context("invalid risk record")?;
            ensure!(
                schemas.check_value("doc.forge.risk.v2", &doc).is_empty(),
                "invalid risk document"
            );
            risk(
                &doc,
                &full,
                member.pr,
                *tasks
                    .members
                    .get(&member.pr)
                    .context("missing task for PR")?,
                member.head,
            )?;
            risks.push(doc);
        }
        related = hub::related(&risks);
        if let Some(all) = &mut related {
            // The issues whose labels the Forge facts cover.
            let issues = inputs.iter().flat_map(|member| member.issues);
            all.extend(issues.map(|n| identity(canonical, *n)));
        }
        if tasks.flow.is_some() {
            crate::receiver::flow::verify(&source, tasks, bounds, &risks, dir, cfg, &mut schemas)
                .await?;
        }
        if let Some(proof) = &tasks.compile {
            let Landing::Train(train) = land else {
                anyhow::bail!("expected compile train")
            };
            (compile_events, compile_docs) = proof
                .verify(&source, cfg, train, &mut schemas, &tasks.history)
                .await?;
            return Ok(());
        }
        // Unit mode already verifies every event and record in verify_all.
        let Some(gate) = repository else {
            return Ok(());
        };
        let last = inputs.last().context("missing routing PR")?;
        let target = match land {
            Landing::Single(s) => Target {
                head: &s.head,
                base: &s.base,
                tree,
                bounds,
                pr: s.pr,
                train: false,
            },
            Landing::Train(t) => Target::train(t)?,
            Landing::Units(..) => anyhow::bail!("unexpected unit proof"),
        };
        let task = *tasks
            .members
            .get(&last.pr)
            .context("missing routing task")?;
        let proof = Proof::new(&source, &tasks.repo, target, None, Some(task), schemas);
        let Some(flow) = &tasks.flow else {
            return proof.repository(gate).await;
        };
        let mut citations = None;
        for m in flow["members"].as_array().context("missing members")? {
            for need in m["judged"]["needs"].as_array().context("missing needs")? {
                if need["name"] == "tested" && need.get("proof").is_some() {
                    let places = &need["proof"]["places"];
                    ensure!(
                        citations
                            .replace(places)
                            .is_none_or(|prior| prior == places),
                        "inconsistent tested places"
                    );
                }
            }
        }
        let mut ids = BTreeMap::new();
        for at in citations
            .and_then(Value::as_array)
            .context("missing tested places")?
        {
            let seq = at.as_u64().context("invalid tested place")?;
            let (subject, data) = source.event_at(seq).await?;
            ensure!(
                bounds
                    .iter()
                    .any(|b| b.subject == subject && seq <= b.after),
                "unbound tested place {seq}"
            );
            let event: Value = serde_json::from_slice(&data)?;
            let id = event["body"]["id"].as_str().context("missing work id")?;
            ensure!(
                ids.insert((subject, id.to_owned()), seq).is_none(),
                "repeated tested event"
            );
        }
        proof
            .repository_cited(gate, Some(ids), || {
                use crate::receiver::train::scope::{Objects, Source as _};
                let recipe = Objects(cfg).file(proof.target.base, "recipe.toml")?;
                let candidate = Objects(cfg).file(proof.target.tree, "recipe.toml")?;
                gate.root.full_repository(
                    &tasks.repo,
                    &recipe,
                    &candidate,
                    cfg.judge_repository.as_deref() == Some(tasks.repo.as_str()),
                )
            })
            .await
    })?;
    Ok((related, compile_events, compile_docs))
}

fn risk(doc: &Value, full: &str, pr: u64, issue: u64, head: &str) -> Result<()> {
    let read = &doc["read"];
    let (_, repo) = full.split_once('/').context("missing owner")?;
    ensure!(
        doc["state"] == "read"
            && doc["repo"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(repo))
            && doc["pr"] == pr
            && read["head"] == head
            && read["full_repo"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(full)),
        "risk record does not cover PR #{pr} at this head"
    );
    if read["complete"] != true {
        if let Some(reason) = crate::adaptor::missing_label(doc) {
            anyhow::bail!("{reason}");
        }
        anyhow::bail!("PR #{pr} has incomplete risk evidence");
    }
    let task = read.get("task").context("missing risk task")?;
    ensure!(
        if task.is_null() {
            issue == pr
        } else {
            issue != pr
                && task["is"] == "issue"
                && task["named"]["number"] == issue
                && task["named"]["full_repo"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(full))
        },
        "risk task disagrees with landing"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_landing_refusal_identifies_the_member_and_the_unexplained_label() {
        let doc = json!({"repo":"demo","pr":7587,"state":"read",
            "read":{"complete":false,"full_repo":"acme/demo","head":"head",
                "subjects":[{"full_repo":"acme/demo","number":7587,
                    "transitions":{"state":"unknown","reason":
                        crate::adaptor::UNACCOUNTED}}]},
            "seen":{"whole":true,"labels":[{"full_repo":"acme/demo","number":7587,
                "label":"tier-2","from":243260}]}});
        let reason = risk(&doc, "acme/demo", 7587, 12, "head")
            .unwrap_err()
            .to_string();
        assert!(reason.contains("PR #7587") && reason.contains("tier-2"));
        assert!(reason.contains("owner add and remove"));
        let other = risk(&doc, "acme/demo", 99, 12, "head")
            .unwrap_err()
            .to_string();
        assert!(other.contains("PR #99") && !other.contains("tier-2"));
    }

    #[test]
    fn a_task_is_bound_to_one_pr_and_an_absent_task_falls_back_to_that_pr() {
        let mut doc: Value = serde_json::from_str(include_str!(
            "../../../../../../contracts/forge/doc.forge.risk.v1.examples/ok/closes-nothing.json"
        ))
        .unwrap();
        let head = doc["read"]["head"].as_str().unwrap().to_owned();
        let check = |doc: &Value, issue| risk(doc, "acme/Demo", 40, issue, &head);
        check(&doc, 12).unwrap();
        assert!(check(&doc, 99).is_err());
        assert!(check(&doc, 40).is_err());
        doc["read"]["task"]["named"]["full_repo"] = json!("other/demo");
        assert!(check(&doc, 12).is_err());
        doc["read"]["task"] = Value::Null;
        check(&doc, 40).unwrap();
        assert!(check(&doc, 12).is_err());
        doc["read"].as_object_mut().unwrap().remove("task");
        assert!(check(&doc, 40).is_err());
    }
}
