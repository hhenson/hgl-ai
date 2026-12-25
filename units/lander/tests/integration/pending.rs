//! Real JetStream, a played coordinator and the pending executable.
use super::*;
use futures::StreamExt;
use hgl_ai_kit::{Draft, Reply, ScriptedClock, clock::parse_stamp};
use std::{fs, process::Command};

fn program() -> Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    let tests = exe.parent().unwrap();
    Ok(if tests.ends_with("tests") {
        tests.parent().unwrap().join("bin/hgl-ai-lander")
    } else {
        env!("CARGO_BIN_EXE_hgl-ai-lander").into()
    })
}

#[tokio::test]
async fn pending_reads_the_published_queue_across_lease_takeover() -> Result<()> {
    let live = jetstream::start().await?;
    let dir = tempfile::tempdir()?;
    let credential = dir.path().join("key");
    fs::write(&credential, live.credential("operator").render())?;
    let settings = dir.path().join("host.toml");
    fs::write(
        &settings,
        format!(
            "[lander.hub]\nurl = {:?}\ncredential = {:?}\n",
            live.url(),
            credential
        ),
    )?;
    let program = program()?;
    for head in ["token=example", r#"token="example""#, "token='example'"] {
        let invalid = Command::new(&program)
            .args([
                "--json", "override", "merge", "demo#34", head, "--reason", "test",
            ])
            .output()?;
        assert!(!invalid.status.success());
        let diagnostic: Value = serde_json::from_slice(&invalid.stdout)?;
        let error = diagnostic["error"].as_str().unwrap();
        assert_eq!(diagnostic, json!({"error":"invalid override request"}));
        assert_eq!(
            String::from_utf8(invalid.stderr)?.trim(),
            format!("lander: {error}")
        );
    }
    let name = dir.path().join("token=example\nmissing.json");
    let missing = Command::new(&program)
        .args(["--json", "override", "--request"])
        .arg(&name)
        .output()?;
    assert_eq!(missing.status.code(), Some(1));
    let why = "cannot read the request file (entity not found)";
    assert_eq!(
        serde_json::from_slice::<Value>(&missing.stdout)?,
        json!({"error": why})
    );
    assert_eq!(
        String::from_utf8(missing.stderr)?,
        format!("lander: {why}\n")
    );
    assert_eq!(
        run_ways(&program)?,
        json!([
            "merge",
            "drop",
            "set-aside",
            "skip-merge",
            "queue-renew",
            "skip",
            "unskip"
        ])
    );
    let run = |args: &[&str], code: i32| -> Result<Value> {
        let out = Command::new(&program)
            .arg("--host-file")
            .arg(&settings)
            .arg("--json")
            .args(args)
            .output()?;
        assert_eq!(out.status.code(), Some(code), "{args:?} {out:?}");
        Ok(serde_json::from_slice(&out.stdout)?)
    };
    assert_eq!(run(&["pending", "demo"], 0)?, json!([]));
    let intake = parse_stamp("20261219T101300Z").unwrap();
    let clock = Arc::new(ScriptedClock::new(intake));
    let h = Arc::new(live.connect("lander", clock.clone()).await?);
    let mut first = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    let example: Value = serde_json::from_str(include_str!(
        "../../../../contracts/lander/req.lander.land.v1.examples/ok/coordinator-task.json"
    ))?;
    let ask = Draft::new("req.lander.land", example["body"].clone())
        .id(example["env"]["id"].as_str().unwrap())
        .about(serde_json::from_value(example["env"]["about"].clone())?);
    let delivery = jetstream::deliver(&live, h.as_ref(), ask).await?;
    let m = delivery.message.as_ref().unwrap();
    // Inject the intake time until #2915 lands. The REQ place is JetStream's.
    first.enqueue(m, intake).await?;
    let visible = run(&["pending"], 0)?;
    assert_eq!(visible.as_array().unwrap().len(), 1);
    let mut row = visible[0].as_object().unwrap().clone();
    assert!(row.remove("age_seconds").unwrap().is_u64());
    assert!(row.remove("overdue").unwrap().is_boolean());
    assert_eq!(json!(row), first.queue().document()["asks"][0]);
    // As the installed front passes it: with the group word.
    let front = run(&["land", "pending"], 0)?;
    assert_eq!(front.as_array().unwrap().len(), 1);
    for field in ["repo", "pr", "head", "request", "revision"] {
        assert_eq!(front[0][field], visible[0][field], "{field}");
    }
    let printed = Command::new(&program)
        .env("HGL_AI_HOST_FILE", &settings)
        .args(["land", "pending", "demo"])
        .output()?;
    assert!(printed.status.success());
    let line = String::from_utf8(printed.stdout)?;
    for field in [
        "demo#34",
        row["head"].as_str().unwrap(),
        &m.env.id,
        "revision 1",
    ] {
        assert!(line.contains(field), "{line}");
    }
    let item = json!({"repo":"demo","pr":34,"head":row["head"],"id":m.env.id,"at":1});
    clock.advance(TTL);
    let h2 = Arc::new(live.connect("lander", clock).await?);
    let mut next = Journal::acquire(h2.clone(), "demo", "next", TTL).await?;
    assert!(first.withdraw(&item).await.is_err());
    delivery.nak(std::time::Duration::ZERO).await?;
    let mut reopened = h2.requests("lander").await?;
    let again = reopened.next().await.unwrap()?;
    assert_eq!(again.delivered, 2);
    let replay = again.message.as_ref().unwrap();
    assert_eq!(replay, m);
    next.enqueue(replay, intake).await?;
    again.ack().await?;
    assert_eq!(run(&["pending", "demo"], 0)?[0]["revision"], 1);
    // Play the service end of the operator command. Never infer the ask
    // from the current PR or from the override request ID.
    let mut command = tokio::process::Command::new(&program);
    command
        .kill_on_drop(true)
        .arg("--host-file")
        .arg(&settings)
        .arg("--json")
        .args([
            "land",
            "override",
            "drop",
            "demo#34",
            row["head"].as_str().unwrap(),
            "--ask-id",
            &m.env.id,
            "--at",
            "1",
            "--id",
            "drop-1",
            "--reason",
            "head moved",
        ]);
    let output = command.output();
    tokio::pin!(output);
    let drop_request = tokio::select! {
        result = &mut output => panic!("override ended before delivery {result:?}"),
        next = reopened.next() => next.unwrap()?,
    };
    let drop_msg = drop_request.message.as_ref().unwrap();
    assert_eq!(drop_msg.env.sender, "operator");
    assert_eq!(drop_msg.env.kind, "req.lander.override");
    assert_eq!(drop_msg.env.id, "drop-1");
    assert_eq!(
        drop_msg.body,
        json!({"way":"drop","item":item,"reason":"head moved"})
    );
    assert_eq!(
        next.withdraw(&drop_msg.body["item"]).await?,
        Withdrawal::Removed
    );
    h2.answer(drop_msg, Reply::done().body("drop-1")).await?;
    drop_request.ack().await?;
    let out = output.await?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout)?,
        Reply::done().body("drop-1")
    );
    assert_eq!(run(&["pending"], 0)?, json!([]));
    let mut refused = tokio::process::Command::new(&program);
    refused
        .kill_on_drop(true)
        .arg("--host-file")
        .arg(&settings)
        .args([
            "--json", "override", "skip", "event-1", "--id", "skip-1", "--reason", "test",
        ]);
    let result = refused.output();
    tokio::pin!(result);
    let request = tokio::select! {
        result = &mut result => panic!("override ended before delivery {result:?}"),
        next = reopened.next() => next.unwrap()?,
    };
    let reply = Reply::refused(format!(
        "token=\\\"example\\\" token=example\n{}",
        "a".repeat(1024)
    ))
    .repeated();
    h2.answer(request.message.as_ref().unwrap(), reply.body("skip-1"))
        .await?;
    request.ack().await?;
    let output = result.await?;
    assert!(!output.status.success());
    let body: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(body["id"], "skip-1");
    assert_eq!(body["repeated"], true);
    let why = "reason withheld";
    assert_eq!(body["reason"], why);
    assert_eq!(body["error"], format!("override skip-1 refused: {why}"));
    let stderr = String::from_utf8(output.stderr)?;
    assert_eq!(
        stderr.trim(),
        format!("lander: override skip-1 refused: {why}")
    );
    for shown in [body.to_string(), stderr] {
        assert!(!shown.contains("example"), "{shown}");
    }
    assert!(next.release().await?);
    drop(first);
    drop(h);
    drop(live);
    for invalid in ["hgl ai", "--all"] {
        assert!(run(&["pending", invalid], 1)?["error"].is_string());
    }
    assert!(run(&["pending"], 10)?["error"].is_string());
    Ok(())
}

fn run_ways(program: &std::path::Path) -> Result<Value> {
    let out = Command::new(program)
        .args(["override", "--json"])
        .output()?;
    assert!(out.status.success(), "{out:?}");
    Ok(serde_json::from_slice(&out.stdout)?)
}
