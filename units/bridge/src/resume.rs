//! Verify a reassignment before taking its note. Tree owns the origin,
//! clone lock and proof. No seat waits for another seat's network call.
use super::*;
use std::io::Write as _;
use tokio::task::JoinSet;

#[derive(Default)]
pub(super) struct Verification {
    running: JoinSet<(Value, Result<()>)>,
    finished: Option<(Value, Result<()>)>,
}

impl Verification {
    /// The ordinary admission pass builds the job afresh. Only consume a
    /// result for the same pending note or override and the same seat state.
    pub fn ready(
        &mut self,
        bus: &Bus,
        opts: &Options,
        state: &RunState,
        at: Revision,
        job: &Job,
    ) -> Result<bool> {
        let Some(head) = job.request["target"]["resume_head"].as_str() else {
            *self = Self::default();
            return Ok(true);
        };
        let key = json!([
            at.0,
            state.revision,
            job.request["seat"],
            job.turn["binding"],
            job.turn["notes"],
            job.turn["override"],
            head
        ]);
        if let Some((checked, result)) = self.finished.take()
            && checked == key
        {
            result?;
            return Ok(true);
        }
        if self.running.is_empty() {
            let repo = job.request["seat"]["repo"]
                .as_str()
                .context("missing repository")?;
            let request = json!({"repo":repo,"head":head});
            let why = format!("cannot resume {repo} at last pushed commit {head}");
            let tree = ways::tree(opts);
            let bus = bus.clone();
            let limit = state.tuning.tree_limit_s;
            self.running.spawn(async move {
                let clock = bus.hub.clock();
                let until = clock.now() + chrono::Duration::seconds(limit.into());
                let result = tokio::select! {
                    verified = verify(&bus, &*tree, &request) => verified,
                    () = clock.until(until) => Err(anyhow::anyhow!("tree did not answer in {limit} s")),
                };
                (key, result.context(why))
            });
        }
        Ok(false)
    }

    /// Cancellation safe when the loop takes a note or watch update first.
    pub async fn next(&mut self) -> Result<()> {
        if self.running.is_empty() {
            return std::future::pending().await;
        }
        self.finished = Some(self.running.join_next().await.context("no check")??);
        Ok(())
    }
}

async fn verify(bus: &Bus, tree: &dyn accounts::Adaptor, request: &Value) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new()?;
    file.write_all(request.to_string().as_bytes())?;
    let path = file.path().to_str().context("no path for the request")?;
    let said = tree
        .ask(&["verify-head", "--request", path, "--json"])
        .await
        .map_err(|_| anyhow::anyhow!("tree verification failed"))?;
    let record = json!({"args":["--request","verify.json","--json"],"request":request,
        "exit":said.exit,"result":said.result});
    bus.check("cmd.tree.verify-head.v1", &record)?;
    if said.exit != 0 {
        // Only a definitive refusal says anything about availability.
        // Keep origin diagnostics out of the seat's health report.
        let reason = match said.result["code"].as_str() {
            Some("not-on-forge") => "commit unavailable on origin",
            Some("not-clean") => "could not consult origin",
            Some("bad-request") => "tree rejected the verification request",
            _ => "tree could not verify the commit",
        };
        anyhow::bail!("{reason}");
    }
    ensure!(
        said.result["repo"] == request["repo"] && said.result["head"] == request["head"],
        "tree verified another repository or commit"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn only_an_exact_origin_proof_allows_admission() {
        let bus = Bus::test_bus();
        let head = "a".repeat(40);
        let request = json!({"repo":"demo","head":head});
        for (exit, result, why) in [
            (
                0,
                json!({"repo":"other","head":head}),
                "another repository or commit",
            ),
            (
                0,
                json!({"repo":"demo","head":"b".repeat(40)}),
                "another repository or commit",
            ),
            (
                1,
                json!({"code":"not-on-forge","error":"private"}),
                "unavailable on origin",
            ),
            (
                1,
                json!({"code":"not-clean","error":"private"}),
                "could not consult origin",
            ),
            (
                1,
                json!({"code":"other","error":"private"}),
                "could not verify",
            ),
        ] {
            let tree = ways::played(Arc::new(move |_| (exit, result.clone())));
            let error = verify(&bus, &*tree, &request)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(why), "{error}");
            assert!(!error.contains("private"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn verification_is_not_reused_after_a_note_or_binding_change() {
        let bus = Bus::test_bus();
        let state = RunState::default();
        let mut opts: Options = serde_json::from_value(json!({
            "host":bus.host().unwrap(), "data_dir":"data", "roles":"roles"
        }))
        .unwrap();
        let head = "a".repeat(40);
        let mut job = Job {
            id: "pending".into(),
            turn: json!({"binding":2,"notes":["first"]}),
            request: json!({"seat":{"repo":"demo"},"target":{"resume_head":head}}),
            delivered: false,
            ready: false,
            read: None,
            tree: None,
        };
        opts.played_tree = Some(Arc::new(|words| {
            assert_eq!(words[0], "verify-head");
            let input = std::fs::read(words[2]).unwrap();
            (0, serde_json::from_slice(&input).unwrap())
        }));
        let mut check = Verification::default();
        let ready = |c: &mut Verification, job: &Job, revision| {
            c.ready(&bus, &opts, &state, Revision(revision), job)
                .unwrap()
        };
        assert!(!ready(&mut check, &job, 1));
        check.next().await.unwrap();
        job.turn["notes"] = json!(["second"]);
        assert!(!ready(&mut check, &job, 1));
        check.next().await.unwrap();
        job.turn["binding"] = json!(3);
        assert!(!ready(&mut check, &job, 2));
        check.next().await.unwrap();
        assert!(ready(&mut check, &job, 2));
        assert!(!ready(&mut check, &job, 2));
        job.request["target"] = json!({});
        assert!(ready(&mut check, &job, 2));
        assert!(check.running.is_empty());
    }
}
