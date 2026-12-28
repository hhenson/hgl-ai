//! Recreate the event after a restart solely from the saved attempt.
use super::{Outcome, Record, attempt};
use anyhow::{Result, ensure};
use hgl_ai_kit::{Draft, hub::Seat};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The id of the event of a merge, whoever made it.
pub(crate) fn landed_id(repo: &str, pr: u64, merge: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(format!("{repo}\0{pr}\0{merge}")));
    format!("merged-{}", &digest[..24])
}

pub(super) fn visit_bound(train: &attempt::Train) -> Result<&attempt::Bound> {
    let mut bounds = train
        .land
        .evidence
        .hub
        .iter()
        .filter(|b| b.stream == "EVT" && b.subject == "evt.forge.pr");
    let Some(bound) = bounds.next() else {
        anyhow::bail!("train lacks the Forge event bound")
    };
    ensure!(bounds.next().is_none(), "ambiguous Forge event bound");
    Ok(bound)
}

/// The identity comes from the atomic mark. The entry and task must
/// come from the decision or independent evidence of that same push.
pub(super) fn remaining<'a>(
    train: &attempt::Train,
    index: usize,
    entries: impl Iterator<Item = (Option<u64>, Option<&'a str>)>,
) -> Result<Value> {
    let bound = visit_bound(train)?;
    let suffix = &train.land.members[index + 1..];
    let mut members = Vec::new();
    for (member, (issue, request)) in suffix.iter().zip(entries) {
        let mut row = json!({"pr":member.pr,"head":member.head,"merge_commit":member.merge});
        if let Some(task) = issue {
            ensure!(task != 0 && task != member.pr, "invalid train task");
            row["issue"] = json!(task);
        }
        if let Some(id) = request {
            ensure!(hgl_ai_kit::hub::is_id(id), "invalid train entry");
            row["request"] = json!(id);
        }
        members.push(row);
    }
    ensure!(
        !members.is_empty() && members.len() == suffix.len(),
        "incomplete train suffix"
    );
    Ok(json!({"created":bound.created,"after":bound.after,"members":members}))
}

impl Record {
    pub(super) fn events(&self) -> Result<Vec<Draft>> {
        let mut events = Vec::new();
        for (i, member) in self.prefix().enumerate() {
            let mut body = json!({"units":[],"mark":"rules"});
            if let Some(saved) = self.train.as_ref().filter(|s| s.remaining) {
                let later = self
                    .asks()
                    .skip(i + 1)
                    .map(|ask| (ask.issue, Some(ask.request.as_str())));
                body["train_remaining"] = remaining(&saved.attempt, i, later)?;
            }
            if let Some(review) = Self::landed_review(&member.ask, &member.review)? {
                body["review"] = review;
            }
            events.push(self.event(&member.ask, &member.staged, body)?);
        }
        events.push(self.landed()?);
        Ok(events)
    }

    pub fn landed_id(&self) -> String {
        landed_id(&self.ask.repo, self.ask.pr, &self.staged.merge)
    }

    /// The event of this landing: the same for the same saved attempt.
    pub fn landed(&self) -> Result<Draft> {
        if let Some(over) = &self.over {
            return self.stated(json!({
                "units":over.units,
                "mark":"override",
                "override":{
                    "request":self.ask.request,
                    "by":over.by,
                    "reason":over.reason,
                    "unmet":over.unmet
                }
            }));
        }
        let review = Self::landed_review(&self.ask, &self.review)?;
        let platforms = &self.unit.platforms;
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
        let deployed: Vec<_> = [&self.unit]
            .into_iter()
            .filter(|u| crate::plan::is_unit(&u.unit))
            .collect();
        let mut body = json!({"units":deployed,"mark":"rules"});
        if let Some(review) = review {
            body["review"] = review;
        }
        self.stated(body)
    }

    /// The event with this body, and the merge.
    fn stated(&self, body: Value) -> Result<Draft> {
        self.event(&self.ask, &self.staged, body)
    }

    fn event(&self, ask: &super::LandAsk, s: &super::Staged, mut body: Value) -> Result<Draft> {
        body["merge"] = json!({
            "merge_commit":s.merge,
            "resulting_main":self.staged.merge,
            "previous_main":s.main
        });
        ensure!(
            crate::schema::accepts("evt.lander.landed.v1", &body),
            "invalid landed event"
        );
        Ok(Draft::new("evt.lander.landed", body)
            .id(landed_id(&ask.repo, ask.pr, &s.merge))
            .about(ask.about()))
    }

    /// `None`: the landing settings waived it, so the event has none.
    fn landed_review(ask: &super::LandAsk, review: &super::Judgement) -> Result<Option<Value>> {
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
                    *repo==ask.repo && *issue==ask.task())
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
        journal::{GateUnit, LandAsk, Proved, Staged, State, override_nonce},
        review_facts::{Carry, Proof},
        review_judge::{Judgement, Taken},
    };
    use hgl_ai_kit::{Message, Place, Time};

    /// The record of a request with a repository and an ID of the greatest length.
    #[test]
    fn the_command_past_an_attempt_stays_whole_in_a_status_line() {
        let ask = LandAsk {
            repo: "r".repeat(100),
            pr: 1_234_567,
            head: "a".repeat(40),
            issue: None,
            asked_at: Time::UNIX_EPOCH,
            request: "i".repeat(160),
            revision: 12_345,
            under_way: true,
        };
        let id = "0123456789abcdef".repeat(2);
        let forced = override_nonce(&ask.request);
        let mut record = Record {
            nonce: id.clone(),
            train: None,
            ask,
            staged: Staged {
                pr: 1_234_567,
                main: "b".repeat(40),
                head: "a".repeat(40),
                tree: "c".repeat(40),
                merge: "d".repeat(40),
            },
            primary: id.clone(),
            mark: "e".repeat(40),
            state: State::Landed,
            unit: GateUnit {
                unit: "tree".into(),
                platforms: Vec::new(),
            },
            proofs: Vec::new(),
            read: None,
            over: None,
            review: Judgement {
                revision: None,
                outcome: Outcome::Waived { tier: 1 },
            },
        };
        let long = "a long reason ".repeat(60);
        // An override's attempt has a nonce of its own form.
        for (nonce, why) in [&id, &forced]
            .into_iter()
            .flat_map(|nonce| [(nonce, "no answer"), (nonce, &*long)])
        {
            record.nonce.clone_from(nonce);
            let said = record.stuck(why, &id).to_string();
            assert!(said.len() <= crate::standing::LINE, "{said}");
            assert!(said.starts_with(&why[..9]), "{said}");
            let end = format!("--attempt {nonce} --was {id} --receiver {id} --reason TEXT");
            assert!(said.ends_with(&end), "{said}");
            // The command shows it whole too.
            assert_eq!(crate::overrides::refusal_reason(Some(&said)), said);
        }
    }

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
            train: None,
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
            unit: GateUnit {
                unit: "tree".into(),
                platforms: vec!["linux-x86_64".into(), "macos-arm64".into()],
            },
            proofs: Vec::new(),
            read: None,
            over: None,
            review: Judgement {
                revision: Some(17),
                outcome: Outcome::Holds {
                    rule: "gpt-only".into(),
                    path: "first-then-carbon".into(),
                    stages: vec![
                        stage("first", 41, "review", "gemini-4-neon"),
                        stage("final", 53, "review-final", "gemini-4-carbon"),
                    ],
                },
            },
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
            record.unit.unit = target.into();
            record.validate("demo")?;
            assert_eq!(record.landed()?.body["units"], json!([]), "{target}");
        }
        // The other proofs of the kit's gate are no release artifacts.
        let proof = |unit: &str, platform: &str| Proved {
            unit: unit.into(),
            platform: platform.into(),
            build: 7,
            verdict: 8,
            main: None,
            records: [("doc.builder.build.x".to_owned(), 1)].into(),
        };
        record.unit.unit = "kit".into();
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
        let judged = record.review.clone();
        record.review = judged.clone().waived(2);
        let saved = serde_json::to_value(&record)?;
        assert_eq!(
            saved["review"],
            json!({"revision":17,"outcome":{"waived":{"tier":2}}})
        );
        let restored: Record = serde_json::from_value(saved)?;
        assert_eq!(restored, record);
        restored.validate("demo")?;
        assert!(restored.landed()?.body.get("review").is_none());
        // An override has its own mark and record, and no review.
        let mut forced = record.clone();
        let line = json!({"item":5,"name":"gate","status":"missing","record":"no build yet"});
        forced.proofs = Vec::new();
        forced.over = Some(crate::journal::Over {
            by: "operator".into(),
            reason: "the builder is down".into(),
            unmet: vec![line.clone()],
            units: vec![],
        });
        forced.validate("demo")?;
        let body = forced.landed()?.body;
        assert_eq!(body["mark"], "override");
        assert_eq!(body["override"]["request"], "land");
        assert_eq!(body["override"]["unmet"], json!([line]));
        assert!(body.get("review").is_none());
        record.review = judged.clone().waived(0);
        assert!(record.validate("demo").is_err());
        for revision in [None, Some(0)] {
            record.review = judged.clone().waived(2);
            record.review.revision = revision;
            assert!(record.validate("demo").is_err());
        }
        Ok(())
    }
}
