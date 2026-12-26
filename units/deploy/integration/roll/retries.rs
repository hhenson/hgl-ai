//! Deploy asks for a retry until it has an answer, always as one request.
use super::*;

#[tokio::test(start_paused = true)]
async fn a_lost_answer_and_a_restart_do_not_make_a_second_retry() {
    for unit in ["builder", "tester"] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = signed_memory(&key).await;
        f.seed().await;
        f.pin(&["deploy"]).await;
        let (kind, first) = if unit == "builder" {
            ("build", BUILD)
        } else {
            ("run", RUN)
        };
        replace(f.hub(unit), &format!("doc.{unit}.{kind}.{first}")).await;
        assert!(f.tick().await.retries.contains_key(first));

        // The producer takes the ask, but no answer comes in time.
        let producer = f.hub(unit);
        let (p, taken) = tokio::join!(f.tick(), async {
            let mut asks = producer.requests(unit).await.unwrap();
            let taken = asks.next().await.unwrap().unwrap();
            let clock = &f.memory.as_ref().unwrap().1;
            clock.advance(chrono::Duration::seconds(31));
            taken.ack().await.unwrap();
            taken.message.unwrap()
        });
        assert!(p.retries.contains_key(first) && p.retried.is_empty());
        assert!(p.blocked.unwrap().contains("no answer"));
        running.stop().await.unwrap();
        let running = limits::start(&f, &key).await;
        let next = "20261218-191500-101010";
        let again = format!("req.{unit}.again");
        let reply = Reply::value(json!({"id":next}));
        let (p, m) = tokio::join!(f.tick(), f.reply(unit, &again, reply));
        assert_eq!(m.env.id, taken.env.id, "one retry of {first}");
        assert_eq!(p.retried[first], next);

        // That attempt was not run either. Its retry is another request, and
        // so is the next one after a refusal.
        let (p, rev) = Plan::load(f.hub("deploy")).await.unwrap();
        let mut p = json!(p);
        p["retries"][next] = json!(unit);
        f.hub("deploy").doc_update(SET, p, rev).await.unwrap();
        if unit == "builder" {
            let mut doc = store_missing_build(&f).await;
            doc["id"] = json!(next);
            f.publish("builder", "not_run", doc).await;
        } else {
            queue_not_run(&f, next).await;
        }
        let mut ids = std::collections::BTreeSet::from([m.env.id]);
        for reply in [
            Reply::refused("unavailable"),
            Reply::refused("unavailable"),
            Reply::value(json!({"id":"20261218-192000-101010"})),
        ] {
            let (_, m) = tokio::join!(f.tick(), f.reply(unit, &again, reply));
            assert_eq!(m.body["id"], next);
            assert!(ids.insert(m.env.id), "each refusal is of its own request");
        }
        running.stop().await.unwrap();
    }
}
