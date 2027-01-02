//! End-to-end unit tests for judging Ready heads before a land ask arrives (L4).
use super::counts::{id as sha, take_git_calls, with_git};
use super::*;

const MAIN_ID: u64 = 100;
const CONFLICT_PR: u64 = 99;

struct Harness {
    memory: MemoryHub,
    lander: Arc<Lander>,
    lane: Lane,
    _landing: tempfile::NamedTempFile,
    _host: tempfile::NamedTempFile,
}

impl Harness {
    async fn new() -> Result<Self> {
        let (memory, _) = MemoryHub::scripted();
        memory.only("req.builder.run", &["lander"]);
        memory.answered_by(&["builder".to_owned()]);
        let landing = tempfile::NamedTempFile::new()?;
        std::fs::write(
            landing.path(),
            "[github.gate.demo]\n\
             tier3_paths = []\n\
             owner_bar = false\n\
             [github.gate.demo.units.repository]\n\
             verdicts = ['linux-x86_64']\n\
             [landing]\n\
             overriders = ['operator']\n",
        )?;
        let host = tempfile::NamedTempFile::new()?;
        std::fs::write(
            host.path(),
            format!(
                "[lander]\nlanding='{}'\nfull_name='acme/{{repo}}'\n\
                 hub={{url='nats://hub',credential='seed'}}\n\
                 forge={{url='https://forge/{{repo}}.git'}}\n\
                 mirror={{url='https://second/{{repo}}.git'}}\n",
                landing.path().display()
            ),
        )?;
        let rules = memory.connect("rules");
        rules
            .doc_create(
                crate::review_policy::PolicyDoc::RULES,
                fixture!("rules/doc.rules.v2.examples/ok/review-2026-12-19"),
            )
            .await?;
        let lander = Lander::open(
            Arc::new(memory.connect("lander")),
            Box::new(Hosts),
            Live::open(host.path())?,
        )
        .await?;
        let mut lane = Lane::new("demo".into());
        lane.remotes = Hosts
            .remotes("demo", &lander.settings.current(), None)
            .await?;
        Ok(Self {
            memory,
            lander,
            lane,
            _landing: landing,
            _host: host,
        })
    }

    async fn take(&self, place: Place) -> Result<u64> {
        let m = self.lander.hub.read_at(&place).await?.context("event")?;
        self.lander
            .history
            .lock()
            .await
            .take(&m, &Figures::default())
            .await?;
        Ok(place.seq)
    }

    async fn seed_pr(&self, pr: u64, issue: u64, with_ready: bool) -> Result<u64> {
        let head = sha(pr);
        let forge = self.memory.connect("forge");

        // Risk document with risk:ordinary on task and tier-2 on PR.
        let mut risk = fixture!("forge/doc.forge.risk.v1.examples/ok/closes-nothing");
        risk["pr"] = json!(pr);
        risk["read"]["head"] = json!(head);
        risk["read"]["task"]["named"]["number"] = json!(issue);
        risk["read"]["task"]["to"]["number"] = json!(issue);
        risk["read"]["subjects"][0]["number"] = json!(pr);
        risk["read"]["subjects"][0]["labels"]["names"] = json!(["tier-2"]);
        risk["read"]["subjects"][0]["transitions"]["latest"] = json!([{
            "label": "tier-2",
            "action": "added",
            "id": 300,
            "at": "2026-12-20T09:00:00Z",
            "actor": {"id": 21, "login": "dev-1", "owner": false}
        }]);
        risk["read"]["subjects"][1]["number"] = json!(issue);
        risk["read"]["subjects"][1]["labels"]["names"] = json!(["bug", "risk:ordinary"]);
        risk["read"]["subjects"][1]["transitions"]["latest"] = json!([
            {
                "label": "bug",
                "action": "added",
                "id": 301,
                "at": "2026-12-20T09:00:00Z",
                "actor": {"id": 21, "login": "dev-1", "owner": false}
            },
            {
                "label": "risk:ordinary",
                "action": "added",
                "id": 302,
                "at": "2026-12-20T09:00:00Z",
                "actor": {"id": 21, "login": "dev-1", "owner": false}
            }
        ]);
        forge
            .doc_create(&format!("doc.forge.risk.demo.{pr}"), risk)
            .await?;

        let about = hub::About {
            repo: Some("demo".into()),
            issue: Some(issue),
            pr: Some(pr),
            head: Some(head.clone()),
            ..Default::default()
        };
        for body in [
            json!({"kind": "pull-request-opened", "files": ["change.txt"], "whole": true, "mergeable": null}),
            fixture!("forge/evt.forge.pr.v1.examples/ok/read")["body"].clone(),
        ] {
            let place = forge
                .publish(Draft::new("evt.forge.pr", body).about(about.clone()))
                .await?
                .place;
            self.take(place).await?;
        }
        let threads = Draft::new(
            "evt.forge.review",
            json!({"kind": "review-threads", "blocking": 0}),
        )
        .about(about.clone());
        self.take(forge.publish(threads).await?.place).await?;

        // Writer turn from main to head so the writer chain is whole.
        let mut turn = fixture!("bridge/evt.bridge.turn.v3.examples/ok/ended");
        turn["env"]["id"] = json!(format!("turn-{pr}"));
        turn["env"]["about"] = json!({"repo": "demo", "issue": issue});
        turn["body"]["id"] = json!(format!("20261219T083000Z-host-a-impl-demo-{issue}-1-1"));
        turn["body"]["seat"] =
            json!({"kind": "worker", "role": "impl", "repo": "demo", "issue": issue});
        turn["body"]["target"] = json!({"kind": "tree", "repo": "demo", "issue": issue});
        turn["body"]["task"] = json!({"repo": "demo", "issue": issue});
        turn["body"]["start_head"] = json!(sha(MAIN_ID));
        turn["body"]["end_head"] = json!(head);
        let place = self
            .memory
            .inject("evt.bridge.turn", serde_json::to_vec(&turn)?);
        let mut last = self.take(place).await?;

        if with_ready {
            let mut ready = fixture!("roles/evt.roles.ready.v1.examples/ok/v3-no-authors");
            ready["env"]["id"] = json!(format!("ready-{pr}"));
            ready["env"]["role"] = json!("implementor");
            ready["env"]["seat_parts"] =
                json!({"kind": "worker", "role": "impl", "repo": "demo", "issue": issue});
            ready["env"]["about"] = json!({"repo": "demo", "issue": issue, "pr": pr, "head": head});
            let place = self
                .memory
                .inject("evt.roles.ready", serde_json::to_vec(&ready)?);
            last = self.take(place).await?;
        }
        Ok(last)
    }

    async fn seed_receipt(&self, pr: u64, issue: u64) -> Result<u64> {
        let head = sha(pr);
        let mut receipt = fixture!("roles/evt.roles.receipt.v2.examples/ok/v3-review-final-of-x");
        receipt["env"]["id"] = json!(format!("receipt-{pr}"));
        receipt["env"]["account"] = json!("gpt-a");
        receipt["env"]["model"] = json!("gpt-5");
        receipt["env"]["seat_parts"] =
            json!({"kind": "worker", "role": "review", "repo": "demo", "issue": issue});
        receipt["env"]["about"] = json!({"repo": "demo", "issue": issue, "pr": pr, "head": head});
        receipt["body"]["repo"] = json!("demo");
        receipt["body"]["pr"] = json!(pr);
        receipt["body"]["head"] = json!(head);
        receipt["body"]["main"] = json!(sha(MAIN_ID));
        receipt["body"]["reviewer"] =
            json!({"kind": "worker", "role": "review", "repo": "demo", "issue": issue});
        receipt["body"]["receipt_checkout"] = json!({
            "request": 1,
            "main": sha(MAIN_ID),
            "base": sha(MAIN_ID),
        });
        let place = self
            .memory
            .inject("evt.roles.receipt", serde_json::to_vec(&receipt)?);
        self.take(place).await
    }

    async fn enqueue_ask(&self, pr: u64, issue: u64) -> Result<String> {
        let id = format!("land-demo-{pr}");
        let mut ask = fixture!("lander/req.lander.land.v1.examples/ok/reopened-task");
        ask["env"]["id"] = json!(id);
        ask["env"]["about"] = json!({"repo": "demo", "issue": issue, "pr": pr, "head": sha(pr)});
        let msg = Message::decode(
            ask.to_string().as_bytes(),
            Place::new(hub::memory::REQUESTS, pr),
        )
        .map_err(anyhow::Error::msg)?;
        let repo = self.lander.repo("demo");
        let mut slot = self
            .lander
            .free_slot(&repo, "demo", &Figures::default())
            .await?;
        slot.journal
            .as_mut()
            .unwrap()
            .enqueue(&msg, self.lander.now())
            .await?;
        Ok(id)
    }

    async fn lander_events(&self) -> Result<Vec<Message>> {
        let own = self.memory.connect("lander");
        let tail = own.events_tail().await?.seq;
        let mut out = Vec::new();
        for seq in 1..=tail {
            if let Some(m) = own.read_at(&Place::new(hub::EVENTS, seq)).await?
                && m.env.kind.starts_with("evt.lander.")
            {
                out.push(m);
            }
        }
        Ok(out)
    }

    async fn judgement(&self, pr: u64) -> Result<Option<Value>> {
        let key = crate::queue::judgement_key("demo", pr)?;
        Ok(self.lander.hub.doc_get(&key).await?.map(|d| d.value))
    }
}

fn non_probe_pushes() -> Vec<String> {
    take_git_calls()
        .into_keys()
        .filter(|cmd| cmd.starts_with("push ") && !cmd.contains("refs/lander/probe/"))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn unasked_ready_head_gets_evidence_lines_without_staging_gating_or_status() -> Result<()> {
    with_git(async {
        let mut h = Harness::new().await?;
        let ready_seq = h.seed_pr(40, 12, true).await?;
        take_git_calls();

        let result = h.lander.round(&mut h.lane).await?;
        assert_eq!(result, (false, None));

        // Document is written with all evidence lines and missing land ask.
        let doc = h.judgement(40).await?.context("missing judgement")?;
        assert!(schema::accepts("doc.lander.judgement.v1", &doc));
        assert_eq!(doc["repo"], "demo");
        assert_eq!(doc["pr"], 40);
        assert_eq!(doc["issue"], 12);
        assert_eq!(doc["head"], sha(40));
        assert_eq!(doc["serial"], 1);
        assert_eq!(doc["ask"], Value::Null);
        assert_eq!(doc["answer"], "waits");
        assert_eq!(doc["judged"]["through"], ready_seq);
        assert_eq!(doc["judged"]["rules"], 1);
        assert!(doc["judged"]["settings"].is_string());
        assert_eq!(doc["judged"]["main"], sha(MAIN_ID));
        assert_eq!(doc["lines"][0]["status"], "holds", "{doc}");
        assert_eq!(doc["lines"][1]["status"], "missing");
        assert_eq!(doc["lines"][2]["status"], "holds");
        assert_eq!(doc["lines"][3]["status"], "holds");
        assert_eq!(doc["lines"][4]["status"], "missing");
        assert_eq!(doc["lines"][4]["record"], "the gate has not been asked");
        assert_eq!(doc["lines"][5]["status"], "holds");
        assert_eq!(doc["lines"][6]["status"], "holds");
        assert_eq!(doc["lines"][7]["name"], "batch");
        assert_eq!(doc["lines"][7]["status"], "missing");
        assert_eq!(doc["lines"][7]["record"], "land ask: missing");
        assert_eq!(doc["lines"][7]["needs"], json!(["ask"]));

        // No merge staged, no mark pushed, no gate asked, no status/refusal published.
        let pushes = non_probe_pushes();
        assert!(pushes.is_empty(), "unexpected pushes: {pushes:?}");
        assert!(h.lander_events().await?.is_empty());
        assert!(
            !h.memory
                .writes()
                .iter()
                .any(|w| w.name.starts_with("doc.builder."))
        );

        // Repeating the round with unchanged evidence writes no new revision.
        assert_eq!(h.lander.round(&mut h.lane).await?, (false, None));
        let same = h.judgement(40).await?.unwrap();
        assert_eq!(same["serial"], 1);
        assert!(h.lander_events().await?.is_empty());

        // A clean review receipt updates evidence and `through`, still with no status.
        let receipt_seq = h.seed_receipt(40, 12).await?;
        take_git_calls();
        assert_eq!(h.lander.round(&mut h.lane).await?, (false, None));
        let updated = h.judgement(40).await?.unwrap();
        assert!(schema::accepts("doc.lander.judgement.v1", &updated));
        assert_eq!(updated["serial"], 2);
        assert_eq!(updated["ask"], Value::Null);
        assert_eq!(updated["judged"]["through"], receipt_seq);
        assert_eq!(updated["lines"][1]["status"], "holds");
        assert_eq!(updated["lines"][4]["status"], "missing");
        assert_eq!(updated["lines"][7]["record"], "land ask: missing");
        assert_eq!(updated["lines"][7]["needs"], json!(["ask"]));
        let pushes = non_probe_pushes();
        assert!(pushes.is_empty(), "unexpected pushes: {pushes:?}");
        assert!(h.lander_events().await?.is_empty());

        // Once a land ask arrives, the asked path takes over, continues serial,
        // and publishes `evt.lander.status`.
        let req = h.enqueue_ask(40, 12).await?;
        assert_eq!(h.lander.round(&mut h.lane).await?, (false, None));
        let asked = h.judgement(40).await?.unwrap();
        assert!(schema::accepts("doc.lander.judgement.v1", &asked));
        assert_eq!(asked["serial"], 3);
        assert_eq!(asked["ask"], json!({"request": req, "place": 1, "of": 1}));
        assert_eq!(asked["lines"][7]["needs"], json!([]));
        let events = h.lander_events().await?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].env.kind, "evt.lander.status");
        Ok(())
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn conflicting_unasked_ready_head_writes_failure_without_staging_or_events() -> Result<()> {
    with_git(async {
        let mut h = Harness::new().await?;
        let ready_seq = h.seed_pr(CONFLICT_PR, 199, true).await?;
        take_git_calls();
        assert_eq!(h.lander.round(&mut h.lane).await?, (false, None));

        let doc = h
            .judgement(CONFLICT_PR)
            .await?
            .context("missing judgement")?;
        assert!(schema::accepts("doc.lander.judgement.v1", &doc));
        assert_eq!(doc["serial"], 1);
        assert_eq!(doc["ask"], Value::Null);
        assert_eq!(doc["answer"], "fails");
        assert_eq!(doc["gone"], true);
        assert_eq!(doc["judged"]["through"], ready_seq);
        assert_eq!(doc["lines"][5]["name"], "merges");
        assert_eq!(doc["lines"][5]["status"], "fails");
        assert_eq!(doc["lines"][7]["status"], "missing");
        assert_eq!(doc["lines"][7]["record"], "land ask: missing");
        assert_eq!(doc["lines"][7]["needs"], json!(["ask"]));

        let pushes = non_probe_pushes();
        assert!(pushes.is_empty(), "unexpected pushes: {pushes:?}");
        assert!(h.lander_events().await?.is_empty());
        Ok(())
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn ready_head_beside_asked_head_and_racing_ask_in_tell_ready() -> Result<()> {
    with_git(async {
        let mut h = Harness::new().await?;
        // PR 1: asked; PR 2: Ready without ask; PR 3: open without Ready.
        h.seed_pr(1, 101, true).await?;
        h.enqueue_ask(1, 101).await?;
        h.seed_pr(2, 102, true).await?;
        h.seed_pr(3, 103, false).await?;

        assert_eq!(h.lander.round(&mut h.lane).await?, (false, None));

        // PR 1 (asked) has ask + status event.
        let doc1 = h.judgement(1).await?.context("missing PR 1 judgement")?;
        assert_eq!(doc1["ask"]["request"], "land-demo-1");
        let events = h.lander_events().await?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].env.kind, "evt.lander.status");
        assert_eq!(events[0].body["pr"], 1);

        // PR 2 (Ready, unasked) has judgement doc with ask: null and NO status event.
        let doc2 = h.judgement(2).await?.context("missing PR 2 judgement")?;
        assert_eq!(doc2["serial"], 1);
        assert_eq!(doc2["ask"], Value::Null);
        assert_eq!(doc2["lines"][7]["record"], "land ask: missing");
        assert_eq!(doc2["lines"][7]["needs"], json!(["ask"]));

        // PR 3 (no Ready) has no judgement document at all.
        assert!(h.judgement(3).await?.is_none());

        // A racing ask arriving before tell_ready prevents overwriting PR 2 with ask: null.
        h.enqueue_ask(2, 102).await?;
        let mut stale_unasked = doc2.clone();
        stale_unasked["judged"]["through"] = json!(999);
        let repo = h.lander.repo("demo");
        let s = h.lander.settings.current();
        assert!(
            !h.lander
                .tell_ready(&repo, &s, "demo", 2, stale_unasked)
                .await?
        );
        assert_eq!(h.judgement(2).await?.unwrap()["serial"], 1);

        // Train mode also judges unasked Ready heads beside asked train members without
        // publishing status events for them.
        h.seed_pr(4, 104, true).await?;
        h.lane.train = Some(train::Train::default());
        assert_eq!(h.lander.round(&mut h.lane).await?, (false, None));
        let doc4 = h.judgement(4).await?.context("missing PR 4 judgement")?;
        assert_eq!(doc4["serial"], 1);
        assert_eq!(doc4["ask"], Value::Null);
        assert_eq!(doc4["lines"][7]["record"], "land ask: missing");
        assert_eq!(doc4["lines"][7]["needs"], json!(["ask"]));
        let events = h.lander_events().await?;
        assert!(
            events.iter().all(|m| m.body["pr"] != 4),
            "unasked Ready head must not publish evt.lander.* in train mode"
        );
        Ok(())
    })
    .await
}
