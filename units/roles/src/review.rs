//! One coordinator request, one worker and one receipt. Neither the checkout's
//! old sessions nor the agent's headers select the worker or the pull request.
use crate::{
    TaskFile, Trees, check_head,
    job::{Job, id},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub struct Review {
    pub pr: u64,
    pub head: String,
    pub stamp: ReviewStamp,
    base: String,
}

#[derive(Deserialize)]
pub struct ReviewStamp {
    pub round: u32,
    pub earlier: Option<String>,
    pub earlier_scope: Option<Value>,
    pub review_base: Option<String>,
    stream: Option<String>,
    #[serde(default)]
    pub findings: Vec<StampedFinding>,
}

#[derive(Deserialize)]
pub struct StampedFinding {
    pub seq: u64,
    pub reviewer: Value,
    pub link: String,
    pub text: String,
}

impl Review {
    pub fn parse(j: &Job) -> Result<Self> {
        let [item] = j.items() else {
            anyhow::bail!("expected one review request")
        };
        let env = &item.note["env"];
        let about = &env["about"];
        let body = &item.note["body"];
        ensure!(
            j.create.is_none()
                && j.owed.is_none()
                && item.delivery > 0
                && item.seq > 0
                && env["id"].as_str().is_some_and(id)
                && env["kind"] == "note.review"
                && env["v"] == 2
                && env["sender"] == "coordinator"
                && env.get("to").is_none()
                && env.get("to_parts").is_none_or(|s| s == &j.seat)
                && about["repo"] == j.repo()
                && about["issue"] == j.issue()
                && j.target.get("head").is_none_or(|h| h == &about["head"])
                && j.target.get("pr").is_none_or(|p| p == &about["pr"])
                && body["text"].as_str().is_some_and(|s| !s.trim().is_empty())
                && body["review"].get("set").is_none(),
            "bad or foreign review request"
        );
        let pr = about["pr"]
            .as_u64()
            .filter(|n| *n > 0)
            .context("missing review PR")?;
        let head = about["head"].as_str().context("missing review head")?;
        check_head(head)?;
        let base = body
            .get("base")
            .map_or(Some("main"), Value::as_str)
            .filter(|s| !s.is_empty() && !s.contains(char::is_control))
            .context("invalid review base")?;
        let stamp: ReviewStamp = serde_json::from_value(
            body.get("review")
                .cloned()
                .unwrap_or_else(|| json!({"round":1})),
        )?;
        ensure!(
            stamp.round > 0
                && (stamp.round > 1) == stamp.earlier.is_some()
                && (stamp.earlier.is_some() || stamp.findings.is_empty())
                && stamp.stream.as_deref() != Some("")
                && stamp.findings.len() <= 6
                && stamp.findings.iter().all(|f| f.link.len() <= 515
                    && f.text.len() <= 1200
                    && (f.reviewer.is_object() || f.reviewer.is_string())),
            "bad review stamp"
        );
        for hash in stamp.earlier.iter().chain(&stamp.review_base) {
            check_head(hash)?;
        }
        if let Some(session) = &j.binding.session {
            ensure!(
                stamp.round > 1 && session == &j.session_name(),
                "foreign reviewer session"
            );
        } else {
            ensure!(j.thread.is_some(), "new session needs the task thread");
        }
        Ok(Self {
            pr,
            head: head.into(),
            stamp,
            base: base.into(),
        })
    }
}

pub struct Scope {
    pub main: String,
    pub earlier_fetched: bool,
    branch: Option<String>,
}

impl Scope {
    pub fn checkout(trees: &Trees, file: &TaskFile, meta: &Value, review: &Review) -> Result<Self> {
        let src = &trees.checkout;
        let head = &review.head;
        ensure!(
            meta.get("head").is_none_or(|h| h == head)
                && meta
                    .get("conflicts")
                    .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty)),
            "different or conflicted review checkout"
        );
        // On a host without a writer tree make(at) detaches the one task
        // tree. There file.base and file.main both name 'at', not main.
        let main = if file.review {
            ensure!(
                file.local().is_none()
                    && file.start == *head
                    && meta["head"] == *head
                    && meta["base"] == *head
                    && meta["main"] == *head,
                "unexpected review copy"
            );
            let base = review.base.strip_prefix("origin/").unwrap_or(&review.base);
            let reference = format!("refs/remotes/origin/{base}");
            trees.git.run(src, ["check-ref-format", &reference])?;
            trees.rev(src, reference)?
        } else {
            ensure!(
                file.branch.as_deref().is_some_and(|s| !s.is_empty()),
                "missing task branch"
            );
            let main = meta["main"].as_str().context("missing checkout main")?;
            let base = meta["base"].as_str().context("missing checkout base")?;
            ensure!(
                base.strip_prefix("origin/").unwrap_or(base)
                    == review.base.strip_prefix("origin/").unwrap_or(&review.base),
                "different review base"
            );
            main.to_owned()
        };
        check_head(&main)?;
        ensure!(trees.rev(src, &main)? == main, "unavailable checkout main");
        if let Some(base) = &review.stamp.review_base {
            ensure!(trees.rev(src, base)? == *base, "missing stack predecessor");
        }
        let earlier_fetched = review
            .stamp
            .earlier
            .as_ref()
            .is_some_and(|oid| trees.rev(src, oid).is_ok_and(|actual| actual == *oid));
        let scope = Self {
            main,
            earlier_fetched,
            branch: file.local().map(str::to_owned),
        };
        scope.check(trees, review)?;
        Ok(scope)
    }

    pub fn check(&self, trees: &Trees, review: &Review) -> Result<()> {
        let src = &trees.checkout;
        let on = trees.git.output(src, ["symbolic-ref", "--quiet", "HEAD"])?;
        ensure!(
            match &self.branch {
                Some(branch) => on.ok && on.stdout.trim() == format!("refs/heads/{branch}"),
                None => on.code == Some(1),
            },
            "different task branch"
        );
        ensure!(
            trees
                .git
                .run(
                    src,
                    [
                        "--no-optional-locks",
                        "-c",
                        "core.fsmonitor=false",
                        "status",
                        "--porcelain",
                        "--untracked-files=all",
                        "--ignore-submodules=none"
                    ]
                )?
                .is_empty(),
            "dirty review checkout"
        );
        ensure!(trees.head()? == review.head, "different review head");
        Ok(())
    }

    pub fn receipt(&self, j: &Job, review: &Review, text: &str) -> Result<Value> {
        let receipt: ReviewReceipt =
            serde_json::from_str(text).context("invalid review receipt")?;
        ensure!(
            receipt.kind == "review"
                && receipt.repo == j.repo()
                && receipt.pr == review.pr
                && receipt.reviewer == j.seat
                && receipt.family == j.binding.family
                && receipt.model == j.binding.model,
            "wrong receipt kind, task, PR or reviewer"
        );
        ensure!(
            receipt.head == review.head
                && receipt.main == self.main
                && receipt.review_base == review.stamp.review_base,
            "wrong receipt head or scope"
        );
        ensure!(
            !receipt.evidence.trim().is_empty()
                && receipt
                    .findings
                    .iter()
                    .all(|f| f.rule.as_ref().is_none_or(|r| !r.trim().is_empty())),
            "missing receipt evidence or finding rule"
        );
        let mut body = serde_json::to_value(receipt)?;
        let mut checkout = json!({"request":j.items()[0].seq,"base":review.base,"main":self.main});
        if let Some(stream) = &review.stamp.stream {
            checkout["stream"] = json!(stream);
        }
        body["receipt_checkout"] = checkout;
        if let Some(effort) = &j.binding.effort {
            body["receipt_effort"] = json!(effort);
        }
        Ok(body)
    }
}

// v2 ReviewReceipt. A single-review turn takes no batch, sign-off or
// agent-supplied bridge stamps. A reviewer is identified by all its parts.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReviewReceipt {
    #[serde(default = "review_kind")]
    kind: String,
    repo: String,
    pr: u64,
    head: String,
    main: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    review_base: Option<String>,
    reviewer: Value,
    family: String,
    model: String,
    verdict: Verdict,
    evidence: String,
    #[serde(default)]
    limitations: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    findings: Vec<ReceiptFinding>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    disputes: BTreeMap<String, DisputeOutcome>,
}

fn review_kind() -> String {
    "review".into()
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Verdict {
    Clean,
    Findings,
}

#[derive(Deserialize, Serialize)]
struct ReceiptFinding {
    #[serde(skip_serializing_if = "Option::is_none")]
    rule: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum DisputeOutcome {
    Upheld,
    FalsePositive,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{job::example, prompt};

    fn request() -> Value {
        let mut j = example("assign");
        j.as_object_mut().unwrap().remove("create");
        j["role"] = json!("reviewer");
        j["seat"]["role"] = json!("review");
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../contracts/roles/note.review.v2.examples/ok/round-1.json");
        let mut note: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        note["env"].as_object_mut().unwrap().remove("to");
        note["env"]["to_parts"] = j["seat"].clone();
        j["target"]["head"] = note["env"]["about"]["head"].clone();
        j["notes"][0]["note"] = note;
        j
    }

    #[test]
    fn review_needs_the_bound_worker_and_one_matching_delivery() {
        let j = request();
        let job = Job::parse(&j).unwrap();
        assert_eq!(job.make()["at"], j["target"]["head"]);
        assert_eq!(job.make()["task"], json!({"repo":"demo","issue":12}));
        for (path, value) in [
            ("/binding/number", json!(0)),
            ("/binding/model", Value::Null),
            ("/binding/account", Value::Null),
            ("/thread", Value::Null),
            ("/seat/role", json!("review-")),
            ("/seat/role", json!("impl")),
            ("/role", json!("implementor")),
            ("/seat/issue", json!(40)),
            ("/target/issue", json!(40)),
            ("/target/head", json!("f".repeat(40))),
            ("/notes/0/note/env/about/head", json!("abcd")),
            ("/notes/0/note/env/about/pr", json!(0)),
            ("/notes/0/note/env/about/issue", json!(40)),
            ("/notes/0/note/env/about/repo", json!("other")),
            ("/notes/0/note/env/to_parts/role", json!("review-final")),
            ("/notes/0/note/env/kind", json!("note.assign")),
            ("/notes/0/note/env/v", json!(1)),
            ("/notes/0/note/env/sender", json!("tester")),
            ("/notes/0/note/body/review/round", json!(2)),
        ] {
            let mut bad = j.clone();
            *bad.pointer_mut(path).unwrap() = value;
            assert!(Job::parse(&bad).is_err(), "{path}");
        }
        for copy in ["debug", "test"] {
            let mut bad = j.clone();
            bad["target"]["tree"] = json!(format!("host-a=demo=12={copy}"));
            assert!(Job::parse(&bad).is_err());
        }
        let mut bad = j.clone();
        bad["notes"]
            .as_array_mut()
            .unwrap()
            .push(j["notes"][0].clone());
        assert!(Job::parse(&bad).is_err());
        let mut bad = j;
        bad["binding"]["session"] = json!(job.session_name());
        assert!(Job::parse(&bad).is_err());
    }

    fn scope() -> Scope {
        Scope {
            main: "b".repeat(40),
            earlier_fetched: true,
            branch: None,
        }
    }

    #[test]
    fn renewed_or_widened_review_covers_the_whole_new_scope() {
        let mut j = request();
        let render = |j: &Value, scope: &Scope| {
            let job = Job::parse(j).unwrap();
            prompt::review(&job, job.review.as_ref().unwrap(), scope)
        };
        let mut scope = scope();
        let first = render(&j, &scope);
        assert!(first.contains("Read the whole diff and report every finding now"));
        assert!(!first.contains("git diff"));
        let head = j["target"]["head"].clone();
        let stamp = json!({"round":3,"earlier":"d".repeat(40),"earlier_scope":[scope.main,null],
            "findings":[{"seq":41,"reviewer":j["seat"],"link":"pulls/40","text":"src/x.rs:4 P2 leaks\u{1b}"}]});
        j["notes"][0]["note"]["body"]["review"] = stamp.clone();
        let prompt = render(&j, &scope);
        assert!(prompt.contains("After round 2 a P2"));
        assert!(prompt.contains("Findings receipt 41") && !prompt.contains('\u{1b}'));
        assert!(prompt.contains("Do not review the rest"));
        scope.earlier_fetched = false;
        let gone = render(&j, &scope);
        assert!(gone.contains("is not in this checkout") && gone.contains("whole assigned diff"));
        scope.earlier_fetched = true;
        for (key, change) in [
            ("earlier", head),
            ("earlier_scope", json!(["f".repeat(40), null])),
            ("review_base", json!("e".repeat(40))),
            ("earlier_scope", Value::Null),
        ] {
            let mut changed = j.clone();
            changed["notes"][0]["note"]["body"]["review"][key] = change;
            let prompt = render(&changed, &scope);
            assert!(
                prompt.contains("whole assigned diff")
                    && !prompt.contains("Do not review the rest")
            );
        }
        j["notes"][0]["note"]["body"]["review"]["earlier"] = json!("abc");
        assert!(Job::parse(&j).is_err());
    }

    #[test]
    fn the_endpoint_checks_receipts_against_the_whole_scope_and_binding() {
        let mut v = request();
        v["notes"][0]["note"]["body"]["review"]["review_base"] = json!("e".repeat(40));
        let j = Job::parse(&v).unwrap();
        let review = j.review.as_ref().unwrap();
        let scope = scope();
        let receipt = json!({"repo":j.repo(),"pr":40,"head":review.head,"main":scope.main,
            "review_base":review.stamp.review_base,"reviewer":j.seat,"family":j.binding.family,
            "model":j.binding.model,"verdict":"findings","evidence":"one P1",
            "findings":[{"rule":"PC-12"}],"disputes":{"PC-10":"false-positive"}});
        let check = |v: &Value| scope.receipt(&j, review, &v.to_string());
        let accepted = check(&receipt).unwrap();
        assert_eq!(accepted["disputes"], receipt["disputes"]);
        assert_eq!(accepted["receipt_checkout"]["request"], j.items()[0].seq);
        for field in [
            "head",
            "main",
            "reviewer",
            "review_base",
            "pr",
            "model",
            "family",
            "verdict",
            "evidence",
        ] {
            let mut bad = receipt.clone();
            bad.as_object_mut().unwrap().remove(field);
            assert!(check(&bad).is_err(), "{field}");
        }
        for (key, value) in [
            ("kind", json!("signoff")),
            ("repo", json!("other")),
            ("pr", json!(12)),
            ("reviewer", json!(j.serves())),
            ("model", json!("other")),
            ("family", json!("other")),
            ("head", json!("f".repeat(40))),
            ("main", json!("f".repeat(40))),
            ("review_base", json!("f".repeat(40))),
            ("verdict", json!("maybe")),
            ("evidence", json!(" \n")),
            ("receipt_checkout", json!({})),
            ("receipt_identity", json!([])),
            ("receipt_effort", json!("high")),
            ("batch", json!(1)),
            ("disputes", json!({"a":"unknown"})),
        ] {
            let mut bad = receipt.clone();
            bad[key] = value;
            assert!(check(&bad).is_err(), "{key}");
        }
    }
}
