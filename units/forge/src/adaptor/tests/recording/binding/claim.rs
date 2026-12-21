use super::*;

#[tokio::test(start_paused = true)]
async fn live_evidence_must_survive_claim_and_a_known_unsent_claim_can_be_reused() {
    for change in ["label", "head", "base"] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge::default()));
        let ingress = start(&bus, &state);
        let msg = ready_note(&ingress);
        let key = format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12)));
        let claim = bus.gate(&format!("wrote:{key}"));
        let intervene = async {
            claim.reached().await;
            let mut f = state.lock().unwrap();
            match change {
                "head" => {
                    f.head = NEXT;
                    f.path = "outside/paths";
                }
                "label" => f.issue["labels"] = json!([]),
                _ => f.main = NEXT,
            }
            claim.open();
        };
        let (result, ()) = tokio::join!(apply(&ingress, &msg), intervene);
        if change == "base" {
            assert!(matches!(result, Handled::Stuck(_)));
        } else {
            assert!(matches!(result, Handled::Refused(_)));
        }
        let saved = ingress.hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(saved.value["unsent"], true);
        assert!(bus.stored().is_empty());
        {
            let mut f = state.lock().unwrap();
            assert_eq!(f.posts, 0);
            *f = Forge::default();
        }
        let restarted = start(&bus, &state);
        assert_eq!(
            apply(&restarted, &ready_note(&restarted)).await,
            Handled::Done
        );
        assert_eq!(state.lock().unwrap().posts, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn fixed_commit_range_over_page_limit_is_refused_but_transport_failure_is_deferred() {
    for capped in [true, false] {
        let (bus, _) = MemoryHub::scripted();
        let state = Arc::new(StdMutex::new(Forge {
            capped,
            unavailable: !capped,
            ..Default::default()
        }));
        let service = start(&bus, &state);
        let result = ready::handle(&service, service.hub.as_ref(), &ready_note(&service)).await;
        let queue = service.hub.doc_keys("doc.forge.retry.").await.unwrap();
        if capped {
            assert!(matches!(result, Handled::Refused(why) if why.contains("page limit")));
            assert!(queue.is_empty());
        } else {
            assert_eq!(result, Handled::Done);
            assert_eq!(queue.len(), 1);
        }
        assert_eq!(state.lock().unwrap().posts, 0);
    }
}
