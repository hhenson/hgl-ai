use super::*;
use hgl_ai_kit::hub::memory::MemoryHub;

#[tokio::test]
async fn evidence_is_ok_only_where_it_is_known_to_reach_the_newest_place() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let forge = hub.connect("forge");
    for _ in 0..3 {
        let event = Draft::new("evt.forge.comment", json!({}));
        forge.publish(event).await?;
    }
    let own = hub.connect("lander");
    let made = own.stream_state("evt.>").await?.created;
    let check = async |through, missing, tail| {
        let check = caught_up(&own, (made, through, missing), tail).await;
        serde_json::to_value(check).unwrap().to_string()
    };
    let ok = check(3, None, 3).await;
    assert!(ok.contains("read through EVT 3, the newest place"), "{ok}");
    for (through, missing, tail, why) in [
        (0, None, 0, "EVT 1 waits"),
        (2, None, 0, "EVT 3 waits"),
        (3, None, 0, "not known to be the newest"),
        (3, None, 5, "through EVT 3 of at least 5"),
        (3, Some((2, 2)), 3, "without 2 to 2: nothing lands"),
    ] {
        let said = check(through, missing, tail).await;
        assert!(said.contains(why), "{said}");
        assert!(!said.contains("\"ok\""), "{said}");
    }
    hub.cut("stream:EVT", 0);
    let unread = check(3, None, 3).await;
    assert!(unread.contains("not known whether"), "{unread}");
    hub.remake_stream("EVT");
    let remade = check(3, None, 3).await;
    assert!(remade.contains("\"fail\"") && remade.contains("made again"));
    Ok(())
}
