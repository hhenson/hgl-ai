//! Recover the accepted mark through queue-renew, including a publication cut.
use super::super::super::queue_renew::{done, edit, renewal};
use super::*;

/// Replace the played repository gate with a decision that omitted all needs.
/// The merge objects and queue acceptances are those of the real preview.
async fn ungated(run: &Run, members: &[Staged]) -> Result<()> {
    let names = [
        "pull-request",
        "reviewed",
        "signed",
        "no-finding",
        "merges",
        "no-hold",
        "tested",
    ];
    let omitted: Vec<_> = names.iter().map(|name| json!({"name":name})).collect();
    let exceptions: Vec<_> = names
        .iter()
        .map(|name| json!({"kind":"omitted","proof":name}))
        .collect();
    let review = json!({"revision":31,"outcome":"skipped","judged":{
        "rule":{"id":"restore","rev":0,"needs":[]},"exceptions":exceptions}});
    let (_, raw) = edit(&run.fleet, |raw| {
        let fields = raw.as_object_mut().unwrap();
        for key in ["train_gate", "train_jobs", "train_sent", "train_answers"] {
            fields.remove(key);
        }
        let record = &mut raw["attempt"];
        record.as_object_mut().unwrap().remove("proofs");
        record["unit"]["platforms"] = json!([]);
        record["review"] = review.clone();
        for earlier in record["train"]["prefix"].as_array_mut().unwrap() {
            earlier["review"] = review.clone();
        }
        let mark = &mut record["train"]["attempt"];
        mark["v"] = json!(5);
        let land = &mut mark["land"];
        land["repo"] = json!("demo");
        land["rules_rev"] = json!(31);
        for member in land["members"].as_array_mut().unwrap() {
            member["issue"] = json!(member["pr"].as_u64().unwrap() - 22);
            member["judged"] = json!({"row":{"id":"restore","rev":0},"needs":[],"omitted":omitted});
        }
        let bounds = land["evidence"]["hub"].as_array_mut().unwrap();
        let created = bounds[0]["created"].clone();
        bounds.retain(|b| b["stream"] == "EVT" || b["stream"] == "KV_doc_rules");
        for m in members {
            bounds.push(json!({"stream":"KV_doc_forge","created":created,"after":95,
                "subject":format!("$KV.doc_forge.risk.demo.{}",m.pr)}));
        }
    })
    .await?;
    accept_train(run, members, &raw["attempt"]["train"]["attempt"]).await
}

#[tokio::test]
async fn gate_free_restart_checks_the_prefix_and_tip_before_any_event() -> Result<()> {
    for missing in [0, 2] {
        let run = asked(Work::Silent, super::super::THREE, 6).await?;
        caught_up(&run).await?;
        let (run, members) = dispatch_three(run, false).await?;
        ungated(&run, &members).await?;
        edit(&run.fleet, |raw| {
            let record = &mut raw["attempt"];
            for (i, name) in ["demo", "next", "builder"].into_iter().enumerate() {
                if i == missing {
                    continue;
                }
                let unit = json!({"unit":name,"platforms":["linux-x86_64"]});
                if i == 2 {
                    record["unit"] = unit;
                } else {
                    record["train"]["prefix"][i]["unit"] = unit;
                }
            }
        })
        .await?;
        let mut journal = Journal::acquire(run.fleet.hub("lander"), "demo", "restart", TTL).await?;
        let err = journal
            .finish(&run.fleet.rig.restart().await?)
            .await
            .unwrap_err();
        let why = format!("wrong saved deployment for #{}", members[missing].pr);
        assert!(err.to_string().contains(&why), "{err:#}");
        assert!(landings(&run.hub).is_empty());
        run.running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_directory_without_a_manifest_has_no_deployment_on_restart_or_renewal() -> Result<()> {
    let paths = ["units/examples/README.md", "src/b", "units/docs/guide.md"];
    for renew in [false, true] {
        let (run, _) = repository(&paths, 3).await?;
        let (run, members) = dispatch_three(run, false).await?;
        ungated(&run, &members).await?;
        let run = if renew {
            // Leave only the accepted mark to reconstruct the events.
            let (at, _) = edit(&run.fleet, |raw| raw["attempt"] = Value::Null).await?;
            let run = run.restarted().await?;
            done(renewal(&run.fleet, at).await?);
            run
        } else {
            let mut journal =
                Journal::acquire(run.fleet.hub("lander"), "demo", "restart", TTL).await?;
            journal.finish(&run.fleet.rig.restart().await?).await?;
            run
        };
        assert_eq!(landings(&run.hub), [34, 35, 36]);
        suffixes(&run, !renew);
        for event in stated(&run.hub, LANDED) {
            assert_eq!(event.body["units"], json!([]));
        }
        run.running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_lost_acceptance_does_not_block_gate_free_renewal() -> Result<()> {
    for cut in [0, 1] {
        let (run, members) = dispatched(false).await?;
        ungated(&run, &members).await?;
        let mut journal = Journal::acquire(run.fleet.hub("lander"), "demo", "restart", TTL).await?;
        let remote = run.fleet.rig.restart().await?;
        assert!(journal.recover(&remote).await?.is_some());
        run.hub.cut(LANDED, cut);
        assert!(journal.finish(&remote).await.is_err());
        assert_eq!(landings(&run.hub).len(), cut);
        run.fleet.clock.advance(TTL);
        let (at, _) = edit(&run.fleet, |raw| {
            let accepted = raw["accepted"].as_object_mut().unwrap();
            accepted.remove("land-34").unwrap();
            accepted.remove("land-35").unwrap();
        })
        .await?;
        let run = run.restarted().await?;
        done(renewal(&run.fleet, at).await?);
        assert_eq!(landings(&run.hub), [34, 35, 36]);
        let events = stated(&run.hub, LANDED);
        let later = &events[0].body["train_remaining"]["members"];
        if cut == 0 {
            assert!(later[0].get("request").is_none());
        } else {
            assert_eq!(later[0]["request"], "land-35");
        }
        assert_eq!(later[1]["request"], "land-36");
        for (event, member) in events.iter().zip(&members) {
            assert_eq!(
                event.env.about.as_ref().unwrap().issue,
                Some(member.pr - 22)
            );
            assert_eq!(event.body["judged"]["rule"]["id"], "restore");
            assert_eq!(event.body["units"], json!([]));
        }
        run.running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_flow_push_saves_each_exception_and_never_requests_omitted_tests() -> Result<()> {
    for count in [1, 2] {
        let (run, _) = repository(&["src/a", "src/b"][..count], count).await?;
        if count == 2 {
            live::enable(&run, 16, 4)?;
        }
        let file = run.fleet.dir.path().join("host.toml");
        let text = std::fs::read_to_string(&file)?;
        std::fs::write(
            file,
            text.replace("[lander]", "[lander]\nwrite_v5=true\nhold_labels=[]"),
        )?;
        let rules = run.fleet.hub("rules");
        let key = "doc.rules.rules";
        let mut doc = rules.doc_get(key).await?.unwrap();
        let until = utc_stamp(run.fleet.clock.now() + seconds(3600));
        let set = json!({"by":"operator","at":utc_stamp(run.fleet.clock.now()),"rev":1,"reason":"incident"});
        doc.value["flow"] = json!([{"id":"fast","set":set,"steps":{"join":{"needs":[]},"land":{"needs":["reviewed"]}}}]);
        doc.value["waivers"] = json!({"first":{"repo":"demo","issue":12,"head":run.fleet.rig.staged.head,
            "proof":"reviewed","until":until,"set":set}});
        let revision = rules.doc_update(key, doc.value, doc.revision).await?;
        run.until(|h| landings(h).len() == count).await?;
        assert!(stated(&run.hub, GATE).is_empty());
        let sent = attempts(&run.fleet.rig.primary);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["v"], 5);
        let land = &sent[0]["land"];
        assert_eq!(land["rules_rev"], revision.0);
        assert!(land.get("gate").is_none() && land.get("hold_labels").is_none());
        let events = stated(&run.hub, LANDED);
        for (i, event) in events.iter().enumerate() {
            let member = &land["members"][i];
            assert_eq!(member["issue"], 12 + i as u64);
            let review = &member["judged"]["needs"][0];
            assert_eq!(review.get("waiver").is_some(), i == 0);
            assert_eq!(review.get("proof").is_some(), i != 0);
            let audit = &event.body["judged"];
            assert_eq!(audit["rule"]["needs"], json!(["reviewed"]));
            let exceptions = audit["exceptions"].as_array().unwrap();
            assert!(
                exceptions
                    .iter()
                    .any(|e| e["proof"] == "tested" && e["kind"] == "omitted")
            );
            assert_eq!(
                exceptions
                    .iter()
                    .any(|e| e["kind"] == "waived" && e["until"] == until),
                i == 0
            );
        }
        run.running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn changing_rules_or_expiring_the_waiver_after_saving_prevents_the_push() -> Result<()> {
    use super::super::super::queue_renew::held_at;
    for expire in [false, true] {
        let (run, _) = repository(&["src/a"], 1).await?;
        let file = run.fleet.dir.path().join("host.toml");
        let text = std::fs::read_to_string(&file)?;
        std::fs::write(file, text.replace("[lander]", "[lander]\nwrite_v5=true"))?;
        let rules = run.fleet.hub("rules");
        let key = "doc.rules.rules";
        let mut doc = rules.doc_get(key).await?.unwrap();
        let now = run.fleet.clock.now();
        doc.value["flow"] =
            json!([{"id":"quick","steps":{"join":{"needs":[]},"land":{"needs":["tested"]}}}]);
        doc.value["waivers"] = json!({"first":{"repo":"demo","issue":12,"head":run.fleet.rig.staged.head,
            "proof":"tested","until":utc_stamp(now+seconds(1)),
            "set":{"by":"operator","at":utc_stamp(now),"rev":1,"reason":"incident"}}});
        let rev = rules
            .doc_update(key, doc.value.clone(), doc.revision)
            .await?;
        {
            let look = run.lander.exercise_train("demo");
            tokio::pin!(look);
            let gate = held_at(
                &run.hub,
                look.as_mut(),
                &format!("wrote:{KEY}"),
                super::super::super::saved,
            )
            .await;
            if expire {
                run.fleet.clock.advance(seconds(1));
            } else {
                doc.value["waivers"] = json!({});
                rules.doc_update(key, doc.value, rev).await?;
            }
            gate.open();
            assert!(look.await.is_err());
        }
        assert!(attempts(&run.fleet.rig.primary).is_empty());
        assert!(landings(&run.hub).is_empty());
        assert!(stated(&run.hub, REFUSED).is_empty());
        assert!(!run.lander.exercise_train("demo").await?);
        assert!(!stated(&run.hub, GATE).is_empty());
        run.running.stop().await?;
    }
    Ok(())
}
