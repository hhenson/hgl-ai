//! Real JetStream, a played coordinator and the pending executable.
use super::*;
use futures::StreamExt;
use hgl_ai_kit::{
    Draft, ScriptedClock,
    clock::parse_stamp,
    testing::layout::{LaidOut, Layout},
};
use std::{fs, process::Command};

#[tokio::test]
async fn pending_reads_the_published_queue_across_lease_takeover() -> Result<()> {
    let layout = Layout::from_files(&[
        (
            "common".into(),
            include_str!("../../../../contracts/common/hub.toml").into(),
        ),
        (
            "lander".into(),
            include_str!("../../../../contracts/lander/hub.toml").into(),
        ),
        (
            "coordinator".into(),
            include_str!("../../../../contracts/coordinator/hub.toml").into(),
        ),
    ])
    .map_err(anyhow::Error::msg)?;
    let live = LaidOut::start(&layout, &["lander", "operator", "coordinator"]).await;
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
    let exe = std::env::current_exe()?;
    let tests = exe.parent().unwrap();
    let program = if tests.ends_with("tests") {
        tests.parent().unwrap().join("bin/hgl-ai-lander")
    } else {
        env!("CARGO_BIN_EXE_hgl-ai-lander").into()
    };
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
    let sender = live.connect("coordinator", clock.clone()).await?;
    let mut requests = h.requests("lander").await?;
    let delivery = tokio::select! {
        result = sender.request(ask, intake + TTL) => panic!("request ended before delivery {result:?}"),
        d = requests.next() => d.unwrap()?,
    };
    let m = delivery.message.as_ref().unwrap();
    // Inject the intake time until #2915 lands. The REQ place is JetStream's.
    first.enqueue(m, intake).await?;
    let visible = run(&["pending"], 0)?;
    assert_eq!(visible.as_array().unwrap().len(), 1);
    let mut row = visible[0].as_object().unwrap().clone();
    assert!(row.remove("age_seconds").unwrap().is_u64());
    assert!(row.remove("overdue").unwrap().is_boolean());
    assert_eq!(json!(row), first.queue().document()["asks"][0]);
    let printed = Command::new(&program)
        .env("HGL_AI_HOST_FILE", &settings)
        .args(["pending", "demo"])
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
    drop(requests);
    delivery.nak(std::time::Duration::ZERO).await?;
    let mut reopened = h2.requests("lander").await?;
    let again = reopened.next().await.unwrap()?;
    assert_eq!(again.delivered, 2);
    let replay = again.message.as_ref().unwrap();
    assert_eq!(replay, m);
    next.enqueue(replay, intake).await?;
    again.ack().await?;
    assert_eq!(run(&["pending", "demo"], 0)?[0]["revision"], 1);
    assert_eq!(next.withdraw(&item).await?, Withdrawal::Removed);
    assert_eq!(run(&["pending"], 0)?, json!([]));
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
