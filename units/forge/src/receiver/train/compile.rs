//! v8 replaces only the full gate of a scoped train.
use super::{Bound, Train};
use crate::receiver::{Config, facts::Database, flow, hub::Reader, index, unique};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    Message, Place,
    hub::{EVENTS, is_host},
    testing::player::Contracts,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::Path, time::Duration};

const EVENT: &str = "evt.builder.compiled";
const DOCUMENT: &str = "$KV.doc_builder.compile.";

#[derive(Serialize, Deserialize)]
pub(in crate::receiver) struct Compile {
    pub rules_rev: u64,
    #[serde(skip)]
    pub(super) nightly: Option<bool>,
    /// The repository as the protected settings spell it.
    #[serde(skip)]
    pub(super) repo: String,
    mode: String,
    gate: Vec<Job>,
}

/// One delivery of a compilation in the index. All but the place is in hex.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct Entry {
    seq: u64,
    id: String,
    job: String,
    /// The repository, the head, the unit and the platform.
    scope: String,
    digest: String,
}

const COMPILED: &str = "CREATE TABLE IF NOT EXISTS compiled(stream TEXT, seq INTEGER, id TEXT, job TEXT, scope TEXT, digest TEXT, PRIMARY KEY(stream,seq))";

impl Entry {
    fn read(msg: &Message) -> Result<Self> {
        let seq = msg.place.seq;
        let job = &msg.body["job"];
        let text = |key: &str| {
            job[key]
                .as_str()
                .with_context(|| format!("compiled job without {key} at {seq}"))
        };
        let repo = text("repo")?.to_ascii_lowercase();
        let scope = [
            repo.as_str(),
            text("head")?,
            text("unit")?,
            text("platform")?,
            text("arch")?,
        ];
        Ok(Self {
            seq,
            id: hex::encode(&msg.env.id),
            job: hex::encode(text("id")?),
            scope: hex::encode(Sha256::digest(serde_json::to_vec(&scope)?)),
            digest: index::digest(msg)?,
        })
    }

    fn row(stream: &str, msg: &Message) -> Result<String> {
        let Self {
            seq,
            id,
            job,
            scope,
            digest,
        } = Self::read(msg)?;
        Ok(format!(
            "INSERT OR IGNORE INTO compiled VALUES('{stream}',{seq},'{id}','{job}','{scope}','{digest}');"
        ))
    }

    /// Every delivery that can bear on the cited ones.
    fn query(cited: &[Self], stream: &str, after: u64) -> String {
        let any = |field: fn(&Self) -> &String| {
            let all: Vec<_> = cited.iter().map(|e| format!("'{}'", field(e))).collect();
            all.join(",")
        };
        format!(
            "SELECT seq, id, job, scope, digest FROM compiled
             WHERE stream='{stream}' AND seq<={after}
             AND (id IN ({}) OR job IN ({}) OR scope IN ({})) ORDER BY seq;",
            any(|e| &e.id),
            any(|e| &e.job),
            any(|e| &e.scope)
        )
    }
}

/// One cited compilation with the hub timestamps of its stored record and
/// cited event.
struct Cited {
    entry: Entry,
    doc_at: chrono::DateTime<chrono::Utc>,
    event_at: chrono::DateTime<chrono::Utc>,
}

/// A builder that recovers publishes the same event again, which changes
/// nothing. The mark cites the first place. Another event under the same
/// identities conflicts, and a later compilation of the pair replaces this one.
/// Across a coverage gap, first publication holds only when the immutable
/// compile record was written strictly after the first retained event following
/// the gap.
fn originals(cited: &[Cited], all: &[Entry], gap: Option<index::Gap>) -> Result<()> {
    for item in cited {
        let entry = &item.entry;
        let seq = entry.seq;
        if let Some(gap) = gap {
            ensure!(
                seq > gap.seq && item.doc_at > gap.at && item.doc_at <= item.event_at,
                "cannot prove first publication of {seq} across coverage gap through {}",
                gap.seq
            );
        }
        let same = || {
            all.iter()
                .filter(|e| e.id == entry.id || e.job == entry.job)
        };
        ensure!(
            same().all(|e| e.digest == entry.digest),
            "conflicting compile publications under the identity of {seq}"
        );
        ensure!(
            same().map(|e| e.seq).min() == Some(seq),
            "compilation {seq} is not its first publication"
        );
        let first = |e: &Entry| {
            !all.iter()
                .any(|old| old.seq < e.seq && old.digest == e.digest)
        };
        ensure!(
            !all.iter().any(|e| e.seq > seq
                && e.scope == entry.scope
                && e.digest != entry.digest
                && first(e)),
            "superseded compilation"
        );
    }
    Ok(())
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
        train: &Train,
        schemas: &mut Contracts,
        history: &Path,
    ) -> Result<BTreeSet<String>> {
        let repo = self.repo.as_str();
        ensure!(!repo.is_empty(), "missing compile repository");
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
        let mut cited = Vec::new();
        let mut event_ids = BTreeSet::new();
        for job in &self.gate {
            let (event_bytes, event_at) = source.exact_timed(EVENTS, EVENT, job.compiled).await?;
            let event = decode(&event_bytes)?;
            let id = event["body"]["job"]["id"]
                .as_str()
                .context("missing compile id")?;
            let b = bound(bounds, &format!("{DOCUMENT}{id}"))?;
            let (doc_bytes, doc_at) = source.exact_timed(&b.stream, &b.subject, b.after).await?;
            let doc = decode(&doc_bytes)?;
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
            let msg = Message::from_value(event, Place::new(EVENTS, job.compiled))
                .map_err(anyhow::Error::msg)?;
            event_ids.insert(msg.env.id.clone());
            cited.push(Cited {
                entry: Entry::read(&msg)?,
                doc_at,
                event_at,
            });
        }
        let b = bound(bounds, EVENT)?;
        let tables = format!("{}{COMPILED}", index::COVERAGE);
        let mut db = Database::at(history, &tables, Duration::from_millis(250))?;
        let gap = index::extend_checked(source, b, &mut db, Entry::row).await?;
        let entries: Vec<Entry> = cited.iter().map(|c| c.entry.clone()).collect();
        let all: Vec<Entry> = db.rows(&Entry::query(&entries, &b.created.to_rfc3339(), b.after))?;
        originals(&cited, &all, gap)?;
        // Older events may expire meanwhile, but not those that the mark cites.
        // A later one of the same pair is then retained too.
        let floor = source.coverage(b, b.after).await?;
        ensure!(
            cited.iter().all(|c| c.entry.seq >= floor),
            "compile evidence expired during the check"
        );
        Ok(event_ids)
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
        // The evidence keeps the spelling of the settings.
        let mut cased = body.clone();
        cased["land"]["repo"] = json!("Demo");
        let parsed_cased = read(&cased).unwrap();
        let cased_bounds: Vec<Bound> =
            serde_json::from_value(cased["land"]["evidence"]["hub"].clone()).unwrap();
        // Resolving evidence requires the exact canonical settings key.
        parsed_cased
            .tasks
            .as_ref()
            .unwrap()
            .risk_for(&cased_bounds, "demo", 12)
            .unwrap();
        assert!(
            parsed_cased
                .tasks
                .as_ref()
                .unwrap()
                .risk_for(&cased_bounds, "Demo", 12)
                .is_err()
        );
        // Folded prefix or non-canonical escape is rejected even before settings.
        let mut bad_prefix = body.clone();
        for b in bad_prefix["land"]["evidence"]["hub"]
            .as_array_mut()
            .unwrap()
        {
            if b["subject"] == "$KV.doc_forge.risk.demo.12" {
                b["subject"] = json!("$kv.doc_forge.risk.demo.12");
            }
        }
        assert!(read(&bad_prefix).is_err());
        let mut bad_escape = body.clone();
        bad_escape["land"]["repo"] = json!("demo.one");
        for b in bad_escape["land"]["evidence"]["hub"]
            .as_array_mut()
            .unwrap()
        {
            if b["subject"] == "$KV.doc_forge.risk.demo.12" {
                b["subject"] = json!("$KV.doc_forge.risk.demo_2Eone.12");
            } else if b["subject"] == "$KV.doc_forge.risk.demo.14" {
                b["subject"] = json!("$KV.doc_forge.risk.demo_2eone.14");
            }
        }
        assert!(read(&bad_escape).is_err());
        // Older scoped versions keep exact case-sensitive risk subjects.
        let mut v7: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/lander/landing-attempt.v7.examples/ok/units.json"
        ))
        .unwrap();
        v7["land"]["repo"] = json!("Demo");
        assert!(read(&v7).is_err());
        let hub = cased["land"]["evidence"]["hub"].as_array_mut().unwrap();
        let mut second = hub
            .iter()
            .find(|b| b["subject"] == "$KV.doc_forge.risk.demo.12")
            .unwrap()
            .clone();
        second["subject"] = json!("$KV.doc_forge.risk.Demo.12");
        hub.push(second);
        assert!(read(&cased).is_err());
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

    fn delivery(seq: u64, change: impl Fn(&mut Value)) -> Entry {
        let mut event: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/builder/evt.builder.compiled.v1.examples/ok/build-only.json"
        ))
        .unwrap();
        change(&mut event);
        Entry::read(&Message::from_value(event, Place::new(EVENTS, seq)).unwrap()).unwrap()
    }

    fn stamp(secs: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(secs, 0).unwrap()
    }

    fn cited_at(entry: Entry, doc_secs: i64, event_secs: i64) -> Cited {
        Cited {
            entry,
            doc_at: stamp(doc_secs),
            event_at: stamp(event_secs),
        }
    }

    #[test]
    fn a_repeated_publication_changes_nothing_and_a_conflicting_one_refuses() {
        let again = |seq| delivery(seq, |_| {});
        let cited = [cited_at(again(5), 10, 11)];
        let refusal = |all: &[Entry]| originals(&cited, all, None).unwrap_err().to_string();
        originals(&cited, &[again(5)], None).unwrap();
        originals(&cited, &[again(5), again(9)], None).unwrap();
        for all in [vec![], vec![again(3), again(5)]] {
            assert_eq!(refusal(&all), "compilation 5 is not its first publication");
        }
        for (pointer, value) in [
            ("/env/id", "other"),
            ("/body/job/id", "20261231-120000-ab7607"),
            ("/body/status", "fail"),
        ] {
            for seq in [3, 9] {
                let other = delivery(seq, |e| *e.pointer_mut(pointer).unwrap() = json!(value));
                assert_eq!(
                    refusal(&[again(5), other]),
                    "conflicting compile publications under the identity of 5",
                    "{pointer}"
                );
            }
        }
    }

    #[test]
    fn a_cold_index_across_a_gap_refuses_unproved_recovery_and_admits_newer_work() {
        // Original pass at 5 (doc saved at t=100) expired before a cold index
        // started at 7 (fail for the same pair at t=200), then recovery
        // republished the old pass at 9 (t=300).
        let fail = delivery(7, |e| {
            e["env"]["id"] = json!("compiled-fail");
            e["body"]["job"]["id"] = json!("20261231-120000-ab7607");
            e["body"]["status"] = json!("fail");
        });
        let recovered = delivery(9, |_| {});
        let gap = Some(index::Gap {
            seq: 6,
            at: stamp(200),
        });
        let err = originals(
            &[cited_at(recovered.clone(), 100, 300)],
            &[fail.clone(), recovered.clone()],
            gap,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "cannot prove first publication of 9 across coverage gap through 6"
        );
        // Boundary timestamp equality and backward clock steps refuse too.
        assert!(
            originals(
                &[cited_at(recovered.clone(), 200, 300)],
                std::slice::from_ref(&recovered),
                gap
            )
            .is_err()
        );
        assert!(
            originals(
                &[cited_at(recovered.clone(), 301, 300)],
                std::slice::from_ref(&recovered),
                gap
            )
            .is_err()
        );
        // A brand-new compilation persisted strictly after the gap boundary passes.
        originals(
            &[cited_at(recovered.clone(), 201, 300)],
            &[fail, recovered],
            gap,
        )
        .unwrap();
    }

    #[test]
    fn only_new_work_on_the_same_pair_supersedes_a_compilation() {
        let other = |seq, key: &str, value: &str| {
            delivery(seq, |e| {
                e["env"]["id"] = json!("compiled-other");
                e["body"]["job"]["id"] = json!("20261231-120000-ab7607");
                e["body"]["job"][key] = json!(value);
            })
        };
        let entry = delivery(5, |_| {});
        let cited = [cited_at(entry.clone(), 10, 11)];
        let check =
            |others: &[Entry]| originals(&cited, &[&[entry.clone()][..], others].concat(), None);
        let pair = |seq| other(seq, "unit", "repository");
        assert_eq!(
            check(&[pair(9)]).unwrap_err().to_string(),
            "superseded compilation"
        );
        assert_eq!(
            check(&[other(9, "repo", "Demo")]).unwrap_err().to_string(),
            "superseded compilation"
        );
        // An older compilation that is published again is no new work.
        check(&[pair(3), pair(9)]).unwrap();
        for (key, value) in [
            ("repo", "other"),
            ("head", "other"),
            ("unit", "other"),
            ("platform", "macos"),
            ("arch", "aarch64"),
        ] {
            check(&[other(9, key, value)]).unwrap();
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
