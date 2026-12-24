//! Recreate the event after a restart solely from the saved attempt.
use super::{Outcome, Record};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{Draft, hub::Seat};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The id of the event of a merge, whoever made it.
pub(crate) fn landed_id(repo: &str, pr: u64, merge: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(format!("{repo}\0{pr}\0{merge}")));
    format!("merged-{}", &digest[..24])
}

impl Record {
    pub fn landed_id(&self) -> String {
        landed_id(&self.ask.repo, self.ask.pr, &self.staged.merge)
    }

    pub(super) fn landed(&self) -> Result<Draft> {
        let s = &self.staged;
        let merge = json!({
            "merge_commit":s.merge,
            "resulting_main":s.merge,
            "previous_main":s.main
        });
        if let Some(o) = &self.overridden {
            return self.event(json!({
                "merge":merge,
                "units":o.units,
                "mark":"override",
                "override":{
                    "request":o.request,
                    "by":o.by,
                    "reason":o.reason,
                    "unmet":o.unmet
                }
            }));
        }
        let review = self.landed_review()?;
        let unit = self.unit.as_ref().context("no gate target")?;
        let platforms = &unit.platforms;
        ensure!(
            !platforms.is_empty()
                && platforms
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    == platforms.len(),
            "invalid gate platforms"
        );
        // Nothing is deployed from `repository`, the kit or the contracts. The other
        // targets of the kit's gate are proofs (`Record::proofs`) and did not change.
        let deployed: Vec<_> = [unit]
            .into_iter()
            .filter(|u| crate::plan::is_unit(&u.unit))
            .collect();
        let mut body = json!({
            "merge":merge,
            "units":deployed,
            "mark":"rules"
        });
        if let Some(review) = review {
            body["review"] = review;
        }
        self.event(body)
    }

    fn event(&self, body: Value) -> Result<Draft> {
        ensure!(
            crate::schema::accepts("evt.lander.landed.v1", &body),
            "invalid landed event"
        );
        Ok(Draft::new("evt.lander.landed", body)
            .id(self.landed_id())
            .about(self.ask.about()))
    }

    /// `None`: the landing settings waived it, so the event has none.
    fn landed_review(&self) -> Result<Option<Value>> {
        let review = self.review.as_ref().context("missing saved judgement")?;
        let (rule, path, stages) = match &review.outcome {
            Outcome::Holds { rule, path, stages } => (rule, path, stages),
            Outcome::Waived { .. } => return Ok(None),
            _ => anyhow::bail!("missing saved judgement"),
        };
        let mut taken = Vec::with_capacity(stages.len());
        for t in stages {
            let seat = Seat::from_key(&t.seat).map_err(anyhow::Error::msg)?;
            ensure!(
                matches!(&seat,Seat::Worker{role,repo,issue} if
                    (role=="review" || role.starts_with("review-")) &&
                    *repo==self.ask.repo && *issue==self.ask.task())
                    && t.proof == crate::review_facts::Proof::Bridge,
                "invalid saved reviewer"
            );
            let mut stage = serde_json::to_value(t)?;
            stage["seat"] = json!(seat);
            taken.push(stage);
        }
        Ok(Some(json!({
            "revision":review.revision,
            "rule":rule,
            "path":path,
            "stages":taken
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        journal::{GateUnit, LandAsk, Overridden, Proved, Staged, State},
        review_facts::{Carry, Proof},
        review_judge::{Judgement, Taken},
    };
    use hgl_ai_kit::{Message, Place, Time};

    #[test]
    fn original_receipts_match_the_two_stage_contract() -> Result<()> {
        let example = include_bytes!(
            "../../../../contracts/lander/evt.lander.landed.v1.examples/ok/review-two-stages.json"
        );
        let expected = Message::decode(example, Place::new("EVT", 60)).unwrap();
        let stage = |stage: &str, seq, role: &str, model: &str| Taken {
            stage: stage.into(),
            seq,
            seat: Seat::Worker {
                role: role.into(),
                repo: "demo".into(),
                issue: 12,
            }
            .key()
            .unwrap(),
            family: "gemini".into(),
            model: model.into(),
            proof: Proof::Bridge,
            carry: Carry::Exact,
        };
        let head = expected.env.about.as_ref().unwrap().head.clone().unwrap();
        let mut record = Record {
            nonce: "n-0001".into(),
            ask: LandAsk {
                repo: "demo".into(),
                pr: 34,
                head: head.clone(),
                issue: Some(12),
                asked_at: Time::UNIX_EPOCH,
                request: "land".into(),
                revision: 2,
                under_way: true,
            },
            staged: Staged {
                pr: 34,
                main: expected.body["merge"]["previous_main"]
                    .as_str()
                    .unwrap()
                    .into(),
                head,
                tree: "b".repeat(40),
                merge: "0a".repeat(20),
            },
            primary: "primary".into(),
            mark: "c".repeat(40),
            state: State::Landed,
            unit: Some(GateUnit {
                unit: "tree".into(),
                platforms: vec!["linux-x86_64".into(), "macos-arm64".into()],
            }),
            overridden: None,
            proofs: Vec::new(),
            read: None,
            review: Some(Judgement {
                revision: Some(17),
                outcome: Outcome::Holds {
                    rule: "gpt-only".into(),
                    path: "first-then-carbon".into(),
                    stages: vec![
                        stage("first", 41, "review", "gemini-4-neon"),
                        stage("final", 53, "review-final", "gemini-4-carbon"),
                    ],
                },
            }),
        };
        record.validate("demo")?;
        let draft = record.landed()?;
        assert_eq!(draft.id, Some(expected.env.id));
        assert_eq!(draft.about, expected.env.about);
        // The example names the contracts there. This lander names units alone.
        let mut body = expected.body;
        body["units"][0]["unit"] = json!("tree");
        assert_eq!(draft.body, body);
        // As evt.lander.landed.v1.examples/ok/repository.json has it.
        for target in ["repository", "kit", "contracts"] {
            record.unit.as_mut().unwrap().unit = target.into();
            record.validate("demo")?;
            assert_eq!(record.landed()?.body["units"], json!([]), "{target}");
        }
        // The other proofs of the kit's gate are no release artifacts.
        let proof = |unit: &str, platform: &str| Proved {
            unit: unit.into(),
            platform: platform.into(),
            build: 7,
            verdict: 8,
            records: [("doc.builder.build.x".to_owned(), 1)].into(),
        };
        record.unit.as_mut().unwrap().unit = "kit".into();
        record.proofs = vec![
            proof("kit", "linux-x86_64"),
            proof("kit", "macos-arm64"),
            proof("tree", "linux-x86_64"),
        ];
        record.validate("demo")?;
        assert_eq!(record.landed()?.body["units"], json!([]));
        // Each once, and none of the changed target left out.
        let whole = record.proofs.clone();
        for gone in [0, 1] {
            record.proofs = whole.clone();
            record.proofs.remove(gone);
            assert!(record.validate("demo").is_err());
        }
        record.proofs = whole.clone();
        record.proofs.push(whole[2].clone());
        assert!(record.validate("demo").is_err());
        record.proofs = whole;

        // A review that the settings waive leaves the event without one.
        let judged = record.review.clone().unwrap();
        record.review = Some(judged.clone().waived(2));
        let saved = serde_json::to_value(&record)?;
        assert_eq!(
            saved["review"],
            json!({"revision":17,"outcome":{"waived":{"tier":2}}})
        );
        let restored: Record = serde_json::from_value(saved)?;
        assert_eq!(restored, record);
        restored.validate("demo")?;
        assert!(restored.landed()?.body.get("review").is_none());
        record.review = Some(judged.clone().waived(0));
        assert!(record.validate("demo").is_err());
        for revision in [None, Some(0)] {
            let mut review = judged.clone().waived(2);
            review.revision = revision;
            record.review = Some(review);
            assert!(record.validate("demo").is_err());
        }
        Ok(())
    }

    #[test]
    fn an_override_states_who_why_and_what_did_not_hold() -> Result<()> {
        let example = include_bytes!(
            "../../../../contracts/lander/evt.lander.landed.v1.examples/ok/by-override.json"
        );
        let expected = Message::decode(example, Place::new("EVT", 60)).unwrap();
        let (merge, of) = (&expected.body["merge"], &expected.body["override"]);
        let text = |v: &Value| v.as_str().unwrap().to_owned();
        let head = expected.env.about.as_ref().unwrap().head.clone().unwrap();
        let mut record = Record {
            nonce: "n-0002".into(),
            ask: LandAsk {
                repo: "hgl-ai".into(),
                pr: 2411,
                head: head.clone(),
                issue: None,
                asked_at: Time::UNIX_EPOCH,
                request: text(&of["request"]),
                revision: 1,
                under_way: true,
            },
            staged: Staged {
                pr: 2411,
                main: text(&merge["previous_main"]),
                head,
                tree: "b".repeat(40),
                merge: text(&merge["merge_commit"]),
            },
            primary: "primary".into(),
            mark: "c".repeat(40),
            state: State::Dispatched,
            unit: None,
            proofs: Vec::new(),
            read: None,
            review: None,
            overridden: Some(Overridden {
                request: text(&of["request"]),
                by: text(&of["by"]),
                reason: text(&of["reason"]),
                unmet: of["unmet"].as_array().unwrap().clone(),
                units: serde_json::from_value(expected.body["units"].clone())?,
            }),
        };
        record.validate("hgl-ai")?;
        let draft = record.landed()?;
        assert_eq!(draft.id, Some(expected.env.id));
        assert_eq!(draft.about, expected.env.about);
        assert_eq!(draft.body, expected.body);
        let restored: Record = serde_json::from_value(serde_json::to_value(&record)?)?;
        assert_eq!(restored, record);
        // It never has evidence of its own, nor another's ask.
        record.unit = Some(GateUnit {
            unit: "rules".into(),
            platforms: vec!["linux-x86_64".into()],
        });
        assert!(record.validate("hgl-ai").is_err());
        record.unit = None;
        record.ask.request = "land".into();
        assert!(record.validate("hgl-ai").is_err());
        Ok(())
    }
}
