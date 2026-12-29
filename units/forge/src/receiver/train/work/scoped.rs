//! Resolve the task of each locked PR and the repository gate's records.
//! These marks carry exact document revisions, without unit gate EVT pairs.
use super::*;
use crate::receiver::train::Landing;
use hgl_ai_kit::hub::key_token;
use std::collections::BTreeSet;

pub(in crate::receiver::train) fn verify(
    cfg: &Config,
    tasks: &hub::Tasks,
    owner: &str,
    land: &Landing,
    tree: &str,
    platforms: Option<&BTreeSet<String>>,
) -> Result<()> {
    let (_, bounds) = land.evidence().context("missing scoped evidence")?;
    let full = format!("{owner}/{}", tasks.repo);
    let token = key_token(&tasks.repo).map_err(anyhow::Error::msg)?;
    let mut schemas = Contracts::built().ok().context("missing proof contracts")?;
    hub::within(&hub::runtime()?, wait(&cfg.hub_wait)?, async {
        let source = hub::Reader::open(cfg).await?;
        let inputs = land.inputs();
        for member in &inputs {
            let subject = format!("$KV.doc_forge.risk.{token}.{}", member.pr);
            let mut matches = bounds.iter().filter(|b| b.subject == subject);
            let bound = matches.next().context("missing member risk")?;
            ensure!(
                bound.after > 0 && matches.all(|b| b == bound),
                "ambiguous risk revision"
            );
            let data = source.exact(&bound.stream, &subject, bound.after).await?;
            crate::receiver::unique::check(&data)?;
            let doc: Value = serde_json::from_slice(&data)
                .ok()
                .context("invalid risk record")?;
            ensure!(
                schemas.check_value("doc.forge.risk.v1", &doc).is_empty(),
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
        }
        // Unit mode already verifies every event and record in verify_all.
        let Some(platforms) = platforms else {
            return Ok(());
        };
        let last = inputs.last().context("missing routing PR")?;
        let (head, base) = match land {
            Landing::Single(s) => (&s.head, &s.base),
            Landing::Train(t) => (&t.tip, &t.base),
            Landing::Units(..) => anyhow::bail!("unexpected unit proof"),
        };
        let proof = Proof {
            source: &source,
            plans: None,
            repo: &tasks.repo,
            head,
            base,
            tree,
            bounds,
            pr: last.pr,
            schemas: RefCell::new(schemas),
            task: Cell::new(Some(
                *tasks
                    .members
                    .get(&last.pr)
                    .context("missing routing task")?,
            )),
            triggers: RefCell::default(),
            revisions: RefCell::default(),
        };
        proof.repository(platforms).await
    })
}

fn risk(doc: &Value, full: &str, pr: u64, issue: u64, head: &str) -> Result<()> {
    let read = &doc["read"];
    let (_, repo) = full.split_once('/').context("missing owner")?;
    ensure!(
        doc["state"] == "read"
            && read["complete"] == true
            && doc["repo"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(repo))
            && doc["pr"] == pr
            && read["head"] == head
            && read["full_repo"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(full)),
        "risk record does not cover this PR"
    );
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

impl<S: Source> Proof<'_, S> {
    // Start from the bound test records. Follow both reuse links and the
    // build of each original run, using the same reader as the unit gate.
    pub(super) async fn repository(&self, required: &BTreeSet<String>) -> Result<()> {
        let mut covered = BTreeSet::new();
        let mut builds = BTreeSet::new();
        let mut used = BTreeSet::new();
        let (_, build_prefix, _) = Build.record();
        let (stream, run_prefix, _) = Run.record();
        for bound in self.bounds {
            if let Some(id) = bound.subject.strip_prefix(build_prefix) {
                builds.insert(id.to_owned());
            }
            let Some(id) = bound.subject.strip_prefix(run_prefix) else {
                continue;
            };
            ensure!(bound.after > 0, "missing test revision");
            let bytes = self
                .source
                .read(stream, &bound.subject, bound.after)
                .await?;
            let row: Value = serde_json::from_slice(&bytes)
                .ok()
                .context("invalid test record")?;
            let os = row["platform"].as_str().context("missing test platform")?;
            let arch = match row["arch"].as_str().context("missing test architecture")? {
                "aarch64" => "arm64",
                arch => arch,
            };
            // Only the unit and platform select records. No event position
            // is inferred from a repository mark.
            let pass = Pass {
                unit: "repository".into(),
                platform: format!("{os}-{arch}"),
                build: 0,
                verdict: 0,
            };
            ensure!(
                required.contains(&pass.platform),
                "unexpected gate platform"
            );
            let run = self.work(&pass, Run, &Value::from(id)).await?;
            let build = self.work(&pass, Build, &run.row["build"]).await?;
            self.check_artifact(&pass, &build, &run).await?;
            for record in [&build.row, build.producer()] {
                used.insert(
                    record["id"]
                        .as_str()
                        .context("missing build ID")?
                        .to_owned(),
                );
            }
            covered.insert(pass.platform);
        }
        ensure!(
            !covered.is_empty() && &covered == required && builds == used,
            "incomplete repository work"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
