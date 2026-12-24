//! Override delivery across a lost record or reply.
use super::*;

enum LostRead {
    Run,
    Snapshot,
}

#[tokio::test]
async fn end_replay_preserves_the_run_before_cancellation() {
    replay_end(None).await;
}

#[tokio::test]
async fn end_replay_reconciles_a_lost_read_after_cancellation() {
    replay_end(Some(LostRead::Run)).await;
    replay_end(Some(LostRead::Snapshot)).await;
}

async fn replay_end(loss: Option<LostRead>) {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let build = built["body"]["id"].as_str().unwrap();
    let gate = p.hub.gate(&format!("get:doc.builder.build.{build}"));
    deliver_build(&mut p, &mut service, &built).await;
    gate.reached().await;
    let id = "20261219-101502-3cb902";
    let run = format!("doc.tester.run.{id}");
    let before = h.doc_get(&run).await.unwrap().unwrap().value;
    assert_eq!(before["status"], "queued");
    let _hook = w.run_cancel(id).hook(move || gate.open());
    let mut ov = fixture(&p, "override.tester.v2", "end.json");
    ov["body"]["item"]["id"] = id.into();
    let request = ov["env"]["id"].as_str().unwrap();
    let record = format!("doc.tester.override.{request}");
    p.hub.cut(&record, 0);
    let place = p.give_raw("override.tester.v2", &ov).unwrap();
    let err = service.join().await.unwrap_err();
    assert!(err.to_string().contains(&record), "{err}");
    w.shutdown().await;
    let after = h.doc_get(&run).await.unwrap().unwrap();
    assert_eq!(after.value["status"], "not-run");
    assert_eq!(after.value["reason"], "ended");
    assert_eq!(events(&p, "evt.tester.not_run").len(), 1);
    assert!(h.doc_get(&record).await.unwrap().is_none());

    let w = worker(dir.path());
    w.start(h.clone()).await.unwrap();
    let cut = cut::Cut::new(h.clone());
    match loss {
        Some(LostRead::Run) => cut.fail_read_after(&run, 1),
        Some(LostRead::Snapshot) => {
            cut.fail_next_read(&format!("doc.tester.override-before.{request}"))
        }
        None => {}
    }
    let replies = p.hub.replies().len();
    let mut service = serve(cut.clone(), &e, &w).await;
    if loss.is_some() {
        cut.read_failed.notified().await;
        assert!(h.doc_get(&record).await.unwrap().is_none());
        p.clock.advance(chrono::Duration::seconds(1));
    }
    let reply = answer(&p, &mut service, &ov, replies, place).await;
    assert_eq!(reply, Reply::done());
    assert_eq!(
        ask(&mut p, &mut service, "override.tester.v2", &ov).await,
        reply.repeated()
    );
    let changes = events(&p, "evt.tester.override");
    assert_eq!(changes.len(), 1);
    let change = &changes[0].body;
    assert_eq!(change["before"], before);
    assert_eq!(change["after"], after.value);
    assert_eq!(change["revision"], after.revision.0);
    assert_eq!(events(&p, "evt.tester.not_run").len(), 1);
    assert!(events(&p, "req.builder.artifact").is_empty());
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn end_is_refused_once_the_run_has_a_result() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    let mut p = Player::new(&e.roots()).unwrap();
    p.limit_reads(&manifest);
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let (built, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    let verdict = events(&p, "evt.tester.verdict")[0].body.clone();
    assert_eq!(verdict["status"], "pass");
    let run = format!("doc.tester.run.{}", verdict["id"].as_str().unwrap());
    let before = h.doc_get(&run).await.unwrap().unwrap();
    let mut ov = fixture(&p, "override.tester.v2", "end.json");
    ov["body"]["item"]["id"] = verdict["id"].clone();
    let reply = ask(&mut p, &mut service, "override.tester.v2", &ov).await;
    let why = reply.reason.clone().unwrap();
    assert!(
        why.starts_with("run already has a result: `hgl-ai test override fresh"),
        "{why}"
    );
    assert_eq!(
        ask(&mut p, &mut service, "override.tester.v2", &ov).await,
        reply.repeated()
    );
    let after = h.doc_get(&run).await.unwrap().unwrap();
    assert_eq!(after.value, before.value);
    assert_eq!(after.revision, before.revision);
    assert!(events(&p, "evt.tester.not_run").is_empty());
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    let errors = p.check_published(&manifest);
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn cli_retries_fresh_with_the_printed_request_id_and_thread() {
    for thread in [false, true] {
        retry_fresh(FreshArgs::Positional { thread }).await;
    }
}

#[tokio::test]
async fn cli_retries_fresh_with_the_entire_request_file_after_no_answer() {
    retry_fresh(FreshArgs::File).await;
}

enum FreshArgs {
    Positional { thread: bool },
    File,
}

async fn retry_fresh(source: FreshArgs) {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    let pass = events(&p, "evt.tester.verdict")[0].body.clone();
    let run = pass["id"].as_str().unwrap();
    let mut args = vec!["test".to_owned(), "override".to_owned()];
    let mut body = json!({"way": "fresh", "item": {"id":run}, "reason": "repeat"});
    match source {
        FreshArgs::File => {
            body["thread"] = "owner-118".into();
            body["item"]["repo"] = "demo".into();
            let path = dir.path().join("override.json");
            std::fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
            args.extend(["--request".into(), path.to_str().unwrap().into()]);
        }
        FreshArgs::Positional { thread } => {
            args.extend(["fresh", run, "--reason", "repeat"].map(String::from));
            if thread {
                body["thread"] = "owner-118".into();
                args.extend(["--thread".into(), "owner-118".into()]);
            }
        }
    }
    // Lose the first answer after the replacement has committed.
    let gate = p.hub.gate(&format!("wrote:doc.tester.run.{run}"));
    let operator = p.connect("operator");
    let err = {
        let call = run_override(operator.as_ref(), &args);
        tokio::pin!(call);
        tokio::select! {
            _ = gate.reached() => {}
            result = &mut call => panic!("request ended before commitment: {result:?}"),
        }
        p.clock.advance(chrono::Duration::minutes(5));
        call.await.unwrap_err().to_string()
    };
    // The error names the request that was sent, and then the way past it.
    let sent = events(&p, "req.tester.override")[0].env.id.clone();
    let id = sent.as_str();
    let past = err.strip_prefix(&format!("outcome unknown for {id}: "));
    let past = past.unwrap_or_else(|| panic!("{id} is not named: {err}"));
    assert!(
        past.starts_with(&format!("ask again with --id {id}. ")),
        "{past}"
    );
    assert!(
        past.contains("[tester.peers]") && past.contains("--host"),
        "{past}"
    );
    gate.open();
    service
        .wait(|s| s.answered.iter().any(|answer| answer == id))
        .await;
    args.extend(["--id".into(), id.into()]);
    let done = run_override(operator.as_ref(), &args).await.unwrap();
    assert_eq!(done.value["id"], id);
    assert_eq!(done.value["state"], "done");
    assert_eq!(done.value["repeated"], true);
    let requests = events(&p, "req.tester.override");
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| request.env.id == id));
    // The kit passes no override on, so the command names the run's tester.
    let to = |request: &Message| request.env.host.as_deref() == Some("test-a");
    assert!(requests.iter().all(to));
    assert_eq!(requests[0].body, requests[1].body);
    assert_eq!(requests[1].body, body);
    let changes = events(&p, "evt.tester.override");
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].body["request"], id);
    assert_eq!(changes[0].body["thread"], body["thread"]);
    w.drained().await;
    assert_eq!(events(&p, "evt.tester.verdict").len(), 2);
    assert_eq!(events(&p, "req.builder.artifact").len(), 4);
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}

async fn run_override(h: &dyn Hub, args: &[String]) -> anyhow::Result<hgl_ai_kit::command::Done> {
    let ctx = hgl_ai_kit::command::parse(args, &mut std::io::empty())?;
    crate::cli::client(h, &ctx.args[1], &ctx.args[2..], ctx.request).await
}
