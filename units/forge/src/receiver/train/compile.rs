//! v8 replaces only the full gate of a scoped train.
use super::{Bound, Train};
use crate::receiver::{Config, flow, hub::Reader, unique};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    Message, Place,
    hub::{EVENTS, is_host},
    testing::player::Contracts,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const EVENT: &str = "evt.builder.compiled";
const DOCUMENT: &str = "$KV.doc_builder.compile.";

#[derive(Serialize, Deserialize)]
pub(in crate::receiver) struct Compile {
    pub rules_rev: u64,
    #[serde(skip)]
    pub(super) nightly: Option<bool>,
    mode: String,
    gate: Vec<Job>,
}

#[derive(Serialize, Deserialize)]
struct Job {
    unit: String,
    platform: String,
    compiled: u64,
}

fn bound<'a>(bounds: &'a [Bound], subject: &str) -> Result<&'a Bound> {
    let mut found = bounds.iter().filter(|b| b.subject == subject);
    let first = found.next().context("missing compile bound")?;
    ensure!(
        first.after > 0 && found.all(|b| b == first),
        "ambiguous compile bound"
    );
    Ok(first)
}

fn decode(bytes: &[u8]) -> Result<Value> {
    unique::check(bytes)?;
    serde_json::from_slice(bytes).context("invalid compile evidence")
}

impl Compile {
    pub(in crate::receiver) fn units(&self) -> bool {
        self.mode == "units"
    }

    pub(super) fn has_repository(&self) -> bool {
        self.gate.iter().any(|j| j.unit == "repository")
    }

    pub(super) fn targets(&self, mut required: BTreeSet<(String, String)>) -> Result<()> {
        ensure!(
            self.gate.len() == required.len()
                && self
                    .gate
                    .iter()
                    .all(|j| required.remove(&(j.unit.clone(), j.platform.clone()))),
            "wrong compile targets"
        );
        Ok(())
    }

    pub(in crate::receiver) fn check(&self, bounds: &[Bound]) -> Result<()> {
        ensure!(
            bound(bounds, flow::RULES)?.after == self.rules_rev,
            "wrong compile rules revision"
        );
        let through = bound(bounds, EVENT)?.after;
        let mut pairs = BTreeSet::new();
        let mut places = BTreeSet::new();
        for job in &self.gate {
            ensure!(
                (self.units() || job.unit == "repository")
                    && pairs.insert((&job.unit, &job.platform))
                    && job.compiled <= through
                    && places.insert(job.compiled),
                "invalid or repeated compilation"
            );
        }
        let mut docs = BTreeSet::new();
        for b in bounds {
            ensure!(
                !b.subject.starts_with("$KV.doc_builder.build.")
                    && !b.subject.starts_with("$KV.doc_tester.run."),
                "mixed compile and full evidence"
            );
            if let Some(id) = b.subject.strip_prefix(DOCUMENT) {
                ensure!(
                    !id.contains(['*', '>', '.']) && bound(bounds, &b.subject)?.after > 0,
                    "invalid compile record"
                );
                docs.insert(id);
            }
        }
        ensure!(
            !docs.is_empty() && docs.len() == self.gate.len(),
            "wrong compile record count"
        );
        Ok(())
    }

    fn rules(cfg: &Config, repo: &str, rules: &Value) -> Result<()> {
        flow::legacy(rules, repo)?;
        let lander = &rules["lander"];
        for key in ["train_repositories", "group_proof"] {
            if let Some(map) = lander.get(key) {
                ensure!(
                    map.as_object()
                        .context("invalid lander settings")?
                        .keys()
                        .all(|name| hgl_ai_kit::hub::is_repo(name)
                            && (name == repo || !name.eq_ignore_ascii_case(repo))),
                    "ambiguous lander settings"
                );
            }
        }
        ensure!(
            cfg.train_repositories
                .iter()
                .chain(cfg.group_proof.keys())
                .all(|name| name == repo || !name.eq_ignore_ascii_case(repo)),
            "ambiguous train defaults"
        );
        let train = match lander["train_repositories"].get(repo) {
            Some(v) => v.as_bool().context("invalid train setting")?,
            None => cfg.train_repositories.iter().any(|name| name == repo),
        };
        let proof = match lander["group_proof"].get(repo) {
            Some(v) => v.as_str().context("invalid group proof")?,
            None => cfg.group_proof.get(repo).map_or("full", String::as_str),
        };
        ensure!(train && proof == "compile", "compile train is not enabled");
        Ok(())
    }

    pub(super) async fn verify(
        &self,
        source: &Reader,
        cfg: &Config,
        repo: &str,
        train: &Train,
        schemas: &mut Contracts,
    ) -> Result<()> {
        let bounds = &train.evidence.hub;
        let rules = decode(
            &source
                .exact("KV_doc_rules", flow::RULES, self.rules_rev)
                .await?,
        )?;
        ensure!(
            schemas.check_value("doc.rules.v2", &rules).is_empty(),
            "invalid compile rules"
        );
        Self::rules(cfg, repo, &rules)?;
        let mut ids = BTreeMap::new();
        for job in &self.gate {
            let event = decode(&source.exact(EVENTS, EVENT, job.compiled).await?)?;
            let id = event["body"]["job"]["id"]
                .as_str()
                .context("missing compile id")?;
            let b = bound(bounds, &format!("{DOCUMENT}{id}"))?;
            let doc = decode(&source.exact(&b.stream, &b.subject, b.after).await?)?;
            ensure!(
                schemas
                    .check_value("doc.builder.compile.v1", &doc)
                    .is_empty(),
                "invalid compile document"
            );
            job.matches(repo, train, self.rules_rev, &event, &doc)?;
            let nightly =
                job.unit == "repository" && self.nightly.context("missing compile trigger")?;
            super::plan::compile::check(cfg, repo, train, &event["body"], nightly)?;
            ensure!(
                ids.insert(id.to_owned(), job.compiled).is_none(),
                "repeated compile id"
            );
        }
        let b = bound(bounds, EVENT)?;
        let mut start = source.coverage(b, b.after).await?;
        let floor = start;
        while start <= b.after {
            let Some((seq, _, bytes)) = source.next_value(b, start).await? else {
                break;
            };
            if seq > b.after {
                break;
            }
            let wire = decode(&bytes)?;
            let job = &wire["body"]["job"];
            let id = job["id"].as_str().context("missing compiled job")?;
            if let Some(original) = ids.get(id) {
                ensure!(seq == *original, "repeated compile publication");
            } else if job["repo"] == repo && job["head"] == train.tip {
                ensure!(
                    !self.gate.iter().any(|j| j.compiled < seq && j.pair(job)),
                    "superseded compilation"
                );
            }
            start = seq.checked_add(1).context("invalid event place")?;
        }
        ensure!(
            source.coverage(b, b.after).await? == floor,
            "lost compile history"
        );
        Ok(())
    }
}

impl Job {
    fn pair(&self, job: &Value) -> bool {
        let Some((os, cpu)) = self.platform.split_once('-') else {
            return false;
        };
        job["unit"] == self.unit
            && job["platform"] == os
            && job["arch"] == if cpu == "arm64" { "aarch64" } else { cpu }
    }

    fn matches(
        &self,
        repo: &str,
        train: &Train,
        rev: u64,
        event: &Value,
        doc: &Value,
    ) -> Result<()> {
        let last = train.members.last().context("missing train member")?;
        let body = &event["body"];
        let job = &body["job"];
        let host = body["host"].as_str().context("missing compile host")?;
        let request = &doc["request"];
        let about = &event["env"]["about"];
        for wire in [event, request] {
            let message = Message::decode(
                &serde_json::to_vec(wire)?,
                Place::new(EVENTS, self.compiled),
            )
            .map_err(anyhow::Error::msg)?;
            ensure!(
                message.env.from_seat().is_none() && message.env.v == 1,
                "wrong compile envelope"
            );
        }
        ensure!(
            doc["event"] == *event
                && request["body"] == *job
                && request["env"]["sender"] == "lander"
                && request["env"]["kind"] == "req.builder.compile"
                && request["env"]["about"] == *about
                && event["env"]["kind"] == EVENT
                && is_host(host)
                && event["env"]["sender"] == format!("builder.{host}")
                && about["repo"] == repo
                && about["head"] == train.tip
                && about["pr"] == last.pr
                && about["issue"] == last.issue.context("missing task")?,
            "wrong compile routing"
        );
        ensure!(
            body["status"] == "pass"
                && body["proof"] == "compile"
                && job["issue"] == last.pr
                && job["repo"] == repo
                && job["head"] == train.tip
                && job["tree"] == train.tree
                && job["base_sha"] == train.base
                && job["purpose"] == "gate"
                && job["group_proof"] == "compile"
                && self.pair(job)
                && job["rules_rev"].as_u64().is_some_and(|n| n > 0 && n <= rev)
                && [job, body, doc].iter().all(|v| [
                    "reused",
                    "replaces",
                    "superseded",
                    "superseded_by",
                    "replaced",
                    "for",
                    "verdict",
                    "gate",
                    "compile_only"
                ]
                .iter()
                .all(|k| v.get(*k).is_none())),
            "wrong compile job"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receiver::{tests::config, train::Mark};
    use serde_json::json;

    fn mark() -> Value {
        serde_json::from_str(include_str!(
            "../../../../../contracts/lander/landing-attempt.v8.examples/ok/later-rules.json"
        ))
        .unwrap()
    }

    #[test]
    fn compile_scope_needs_each_member_and_the_final_merge() {
        let read = |body: &Value| Mark::read(&format!("lander mark\n\n{body}"), |_, _| {});
        let body = mark();
        let parsed = read(&body).unwrap();
        assert_eq!(parsed.land.unwrap().inputs().len(), 2);
        let proof = parsed.tasks.unwrap().compile.unwrap();
        assert!(proof.targets(BTreeSet::new()).is_err());
        assert!(
            proof
                .targets(BTreeSet::from([(
                    "repository".into(),
                    "macos-arm64".into()
                )]))
                .is_err()
        );
        for pointer in ["/land/tip", "/land/members/1/merge"] {
            let mut bad = body.clone();
            *bad.pointer_mut(pointer).unwrap() = body["land"]["base"].clone();
            assert!(read(&bad).is_err());
        }
        let mut bad = body.clone();
        bad["land"]["members"].as_array_mut().unwrap().remove(0);
        assert!(read(&bad).is_err());
        bad["land"]["mode"] = json!("units");
        bad["land"]["gate"][0]["unit"] = json!("demo");
        let unit = read(&bad).unwrap().tasks.unwrap().compile.unwrap();
        assert!(unit.units());
        unit.targets(BTreeSet::from([("demo".into(), "linux-x86_64".into())]))
            .unwrap();
        let mut bad = body.clone();
        bad["land"]["gate"][0]["compiled"] = json!(4101);
        assert!(read(&bad).is_err());
        for subject in [
            "evt.builder.compiled",
            "$KV.doc_forge.risk.demo.12",
            "$KV.doc_rules.rules",
            "$KV.doc_builder.compile.20261231-120000-ab7606",
        ] {
            let mut bad = body.clone();
            bad["land"]["evidence"]["hub"]
                .as_array_mut()
                .unwrap()
                .retain(|b| b["subject"] != subject);
            assert!(read(&bad).is_err(), "{subject}");
        }
    }

    #[test]
    fn a_later_revision_can_retain_the_same_job_only_for_this_train() {
        let land = mark()["land"].take();
        let train: Train = serde_json::from_value(land.clone()).unwrap();
        let proof: Compile = serde_json::from_value(land).unwrap();
        let doc: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/builder/doc.builder.compile.v1.examples/ok/build-only.json"
        ))
        .unwrap();
        let check =
            |doc: &Value, rev| proof.gate[0].matches("demo", &train, rev, &doc["event"], doc);
        check(&doc, 31).unwrap();
        check(&doc, 32).unwrap();
        assert!(check(&doc, 30).is_err());
        for (field, value) in [
            ("head", json!(train.members[0].merge)),
            ("tree", json!(train.tip)),
            ("base_sha", json!(train.tip)),
            ("issue", json!(12)),
            ("unit", json!("other")),
            ("arch", json!("aarch64")),
            ("reused", json!(true)),
        ] {
            let mut bad = doc.clone();
            bad["event"]["body"]["job"][field] = value.clone();
            bad["request"]["body"][field] = value;
            assert!(check(&bad, 32).is_err(), "{field}");
        }
        for pointer in [
            "/request/env/sender",
            "/event/env/sender",
            "/event/env/about/issue",
            "/request/body/tree",
            "/event/body/status",
        ] {
            let mut bad = doc.clone();
            *bad.pointer_mut(pointer).unwrap() = json!("other");
            assert!(check(&bad, 32).is_err(), "{pointer}");
        }
    }

    #[test]
    fn compile_needs_train_membership_and_effective_rules() {
        let defaults = config("train_repositories=['demo']\ngroup_proof.demo='compile'").unwrap();
        let empty = config("").unwrap();
        Compile::rules(&defaults, "demo", &json!({})).unwrap();
        assert!(Compile::rules(&empty, "demo", &json!({})).is_err());
        Compile::rules(&empty, "demo", &json!({"lander":{"group_proof":{"demo":"compile"},"train_repositories":{"demo":true}}})).unwrap();
        for rules in [
            json!({"lander":{"group_proof":{"demo":"full"}}}),
            json!({"lander":{"train_repositories":{"demo":false}}}),
            json!({"lander":{"group_proof":{"Demo":"compile"}}}),
            json!({"flow":[{"steps":{"land":{}}}]}),
        ] {
            assert!(Compile::rules(&defaults, "demo", &rules).is_err());
        }
    }
}
