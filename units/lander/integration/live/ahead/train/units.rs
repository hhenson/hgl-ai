//! A repository with units, on the same rig as the single gates of its units.
use super::*;

const FILES: [&str; 6] = [
    "units/demo/src/a",
    "units/next/src/a",
    "units/builder/src/a",
    "units/checks/src/a",
    "units/demo/src/b",
    "units/next/src/b",
];

async fn saved(run: &Run) -> Result<Value> {
    let doc = run.fleet.hub("lander").doc_get(KEY).await?;
    Ok(doc.unwrap().value)
}

fn prs(members: &Value) -> Vec<u64> {
    let members = members.as_array().unwrap().iter();
    members
        .map(|m| m["staged"]["pr"].as_u64().unwrap())
        .collect()
}

fn units(status: &Message) -> Vec<&str> {
    let units = status.body["units"].as_array().unwrap().iter();
    units.map(|u| u["unit"].as_str().unwrap()).collect()
}

/// The gate is what the journal pinned on the look before, not a copy of the test's.
#[tokio::test]
async fn asks_after_the_gate_is_pinned_wait_for_the_next_train() -> Result<()> {
    let rig = rig_with(&CHECKS, &[(FILES[0], "2\n")]).await?;
    let set = set_up(rig, Work::Silent, 6).await?;
    let (run, later) = split_asks(set, &FILES, "", 3, None).await?;
    caught_up(&run).await?;
    let main = run.fleet.on(MAIN).await?;
    let first = run.lander.preview_unit_plan("demo").await?;
    let ids = |plan: &[(u64, Draft)]| -> Vec<_> {
        plan.iter()
            .map(|(rev, job)| (*rev, job.id.clone().unwrap(), job.body.clone()))
            .collect()
    };
    let named: Vec<_> = first.iter().map(|(_, job)| &job.body["unit"]).collect();
    assert_eq!(named, ["demo", "next", "builder"]);
    let pinned = saved(&run).await?;
    assert_eq!(prs(&pinned["train_gate"]["members"]), [34, 35, 36]);

    for ask in later {
        let reply = run.fleet.ask("coordinator", ask).await?;
        assert_eq!(reply.state, Said::Accepted);
    }
    caught_up(&run).await?;
    let second = run.lander.preview_unit_plan("demo").await?;
    assert_eq!(ids(&second), ids(&first));
    let grown = saved(&run).await?;
    assert_eq!(grown["train_gate"], pinned["train_gate"]);
    assert_eq!(prs(&grown["train"]), [34, 35, 36, 37, 38, 39]);
    for (i, unit) in ["demo", "next", "builder"].into_iter().enumerate() {
        let status = told(&run.hub, 34 + i as u64).pop().unwrap();
        assert_eq!(units(&status), ["demo", "next", "builder"]);
        assert_eq!(row(&status, 5), ("missing", "waiting for the train gate"));
        assert_eq!(grown["train"][i]["targets"][0]["unit"], unit);
    }
    for (i, unit) in ["checks", "demo", "next"].into_iter().enumerate() {
        let status = told(&run.hub, 37 + i as u64).pop().unwrap();
        assert_eq!(units(&status), [unit]);
        let wait = "waiting for the preceding train to land";
        assert_eq!(row(&status, 5), ("missing", wait));
        let place = format!("next train member {} of 3 on ", i + 1);
        assert!(row(&status, 9).1.starts_with(&place), "{status:?}");
    }
    // What the preview does not do.
    assert!(gates(&run.hub).is_empty());
    assert!(landings(&run.hub).is_empty());
    assert!(attempts(&run.fleet.rig.primary).is_empty());
    assert_eq!(run.fleet.on(MAIN).await?, main);
    run.running.stop().await?;
    Ok(())
}

/// The request as the hub would carry it. Live sends of a unit train are off.
fn sent(draft: &Draft) -> Result<Message> {
    let mut request: Value = serde_json::from_str(include_str!(
        "../../../../../../contracts/builder/req.builder.run.v2.examples/ok/gate.json"
    ))?;
    request["env"]["id"] = json!(draft.id);
    request["env"]["about"] = json!(draft.about);
    request["body"] = draft.body.clone();
    let place = hgl_ai_kit::Place::new("REQ", 1);
    Message::decode(&serde_json::to_vec(&request)?, place).map_err(anyhow::Error::msg)
}

#[tokio::test]
async fn a_unit_gate_is_proved_once_each_pair_passed() -> Result<()> {
    use super::super::super::queue_renew::edit;
    let rig = rig_with(&CHECKS, &[(FILES[0], "2\n")]).await?;
    let set = set_up(rig, Work::Silent, 6).await?;
    let (run, _) = split_asks(set, &FILES[..3], "", 3, None).await?;
    caught_up(&run).await?;
    let main = run.fleet.on(MAIN).await?;
    let planned = run.lander.preview_unit_plan("demo").await?;
    let requests: Vec<_> = planned
        .iter()
        .map(|(_, draft)| sent(draft))
        .collect::<Result<_>>()?;
    // What the dispatch writer is to save before it sends.
    let jobs: Value = requests
        .iter()
        .map(|m| {
            let platform = format!("{}-{}", str_of(m, "platform"), str_of(m, "arch"));
            let job = json!({
                "unit":m.body["unit"],
                "build":m.body["id"],
                "platform":platform.replace("aarch64", "arm64"),
                "until":"1970-01-01T01:00:00Z"
            });
            (m.env.id.clone(), job)
        })
        .collect::<serde_json::Map<_, _>>()
        .into();
    let (_, pinned) = edit(&run.fleet, |raw| {
        raw["train_jobs"] = jobs.clone();
        raw["train_sent"] = json!({"train_gate":raw["train_gate"], "train_jobs":jobs});
    })
    .await?;
    let run = run.restarted().await?;
    let tree = pinned["train_gate"]["members"][2]["staged"]["tree"]
        .as_str()
        .unwrap();
    let on_line_5 = |pr| {
        let status = told(&run.hub, pr).pop().unwrap();
        row(&status, 5).1.to_owned()
    };

    let (last, first) = requests.split_last().unwrap();
    answer_jobs(&run, first, tree, Work::Pass).await?;
    assert_eq!(run.lander.preview_unit_proof("demo").await?, None);
    assert_eq!(on_line_5(34), "waiting for the train gate");

    // A pass of the ordinary gate, whose record does not say that its tests were whole.
    answer_jobs(&run, std::slice::from_ref(last), tree, Work::Pass).await?;
    let builder = run.fleet.hub("builder");
    let key = format!("doc.builder.build.{}", str_of(last, "id"));
    let whole = builder.doc_get(&key).await?.unwrap();
    let mut partial = whole.value.clone();
    partial.as_object_mut().unwrap().remove("test");
    let revision = builder.doc_update(&key, partial, whole.revision).await?;
    assert_eq!(run.lander.preview_unit_proof("demo").await?, None);
    let why = on_line_5(34);
    assert!(why.contains("does not cover the whole gate"), "{why}");

    builder.doc_update(&key, whole.value, revision).await?;
    let places = run.lander.preview_unit_proof("demo").await?.unwrap();
    let of = |kind| stated(&run.hub, kind).into_iter().map(|m| m.place.seq);
    let expected: Vec<_> = of("evt.builder.built")
        .zip(of("evt.tester.verdict"))
        .collect();
    assert_eq!(places, expected);
    assert_eq!(places.len(), planned.len());

    assert!(gates(&run.hub).is_empty());
    assert!(landings(&run.hub).is_empty());
    assert!(attempts(&run.fleet.rig.primary).is_empty());
    assert_eq!(run.fleet.on(MAIN).await?, main);
    run.running.stop().await?;
    Ok(())
}

fn str_of<'a>(m: &'a Message, key: &str) -> &'a str {
    m.body[key].as_str().unwrap()
}
