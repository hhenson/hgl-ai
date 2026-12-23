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
    let seats = own.stream_state(loss::SEATS).await?.created;
    let two = |seats| Lost {
        ranges: std::iter::once(2..=2).collect(),
        remade: None,
        seats,
    };
    let check = async |through, lost, tail| {
        let check = caught_up(&own, (made, through, lost), tail).await;
        serde_json::to_value(check).unwrap().to_string()
    };
    let ok = check(3, None, 3).await;
    assert!(ok.contains("read through EVT 3, the newest place"), "{ok}");
    for (through, lost, tail, why) in [
        (0, None, 0, "EVT 1 waits"),
        (2, None, 0, "EVT 3 waits"),
        (3, None, 0, "not known to be the newest"),
        (3, None, 5, "through EVT 3 of at least 5"),
        (
            3,
            Some(two(Some(seats))),
            3,
            "EVT 2 to 2 is lost: a change lands only",
        ),
        (3, Some(two(None)), 3, "nothing lands"),
    ] {
        let said = check(through, lost, tail).await;
        assert!(said.contains(why), "{said}");
        assert!(!said.contains("\"ok\""), "{said}");
    }
    // What the rule gets past is a warning. Where it proves nothing, it fails.
    let said = check(3, Some(two(Some(seats))), 3).await;
    assert!(said.contains("\"warn\""), "{said}");
    let said = check(3, Some(two(None)), 3).await;
    assert!(said.contains("\"fail\""), "{said}");
    hub.cut("stream:EVT", 0);
    let unread = check(3, None, 3).await;
    assert!(unread.contains("not known whether"), "{unread}");
    hub.remake_stream("EVT");
    let remade = check(3, None, 3).await;
    assert!(remade.contains("\"fail\"") && remade.contains("made again"));
    Ok(())
}

/// The schema's own `bad` examples do not show it (hgl-ai#3543).
#[test]
fn an_empty_prefix_in_the_paths_of_the_repository_is_refused() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let landing = dir.path().join("landing.toml");
    let host = dir.path().join("host.toml");
    let text = format!(
        "[lander]\nlanding='{}'\nfull_name='acme/{{repo}}'\n\
         hub={{url='nats://hub',credential='seed'}}\n\
         forge={{url='https://forge/{{repo}}'}}\nmirror={{url='https://second/{{repo}}'}}\n",
        landing.display()
    );
    std::fs::write(&host, text)?;
    let s = Live::open(&host)?.current();
    let read = |paths: &str| {
        let row = "[landing]\noverriders=['operator']\n[github.gate.demo.units.repository]\n\
                   verdicts=['linux-x86_64']\n";
        std::fs::write(&landing, format!("{row}paths={paths}\n"))?;
        landing_file(&s)
    };
    assert!(read("['docs/', 'ci/v3-']").is_ok());
    for bad in ["['']", "['docs/', '']", "'docs/'"] {
        let e = read(bad).unwrap_err().to_string();
        assert_eq!(e, "invalid landing settings", "{bad}");
    }
    Ok(())
}

/// An ask waits in the one request loop only for a fault that can end.
#[test]
fn only_a_fault_that_can_end_is_waited_for() {
    let away = || HubError::Unreachable {
        url: "hub".into(),
        reason: "cut".into(),
    };
    let denied = || HubError::Denied {
        subject: "doc.lander.dispatch.demo".into(),
        who: "lander".into(),
    };
    let lost = LeaseError::LeaseLost {
        name: "doc.lander.dispatch.demo".into(),
    };
    let ending: [anyhow::Error; 3] = [away().into(), LeaseError::Hub(away()).into(), lost.into()];
    for e in ending {
        assert!(passes(&e), "{e}");
        assert!(passes(
            &e.context(NotNow("the lander cannot open its queue"))
        ));
    }
    let lasting: [anyhow::Error; 4] = [
        denied().into(),
        LeaseError::Hub(denied()).into(),
        HubError::Invalid("not JSON".into()).into(),
        anyhow::anyhow!("invalid queue entry"),
    ];
    for e in lasting {
        let e = e.context(NotNow("the lander cannot read its queue"));
        assert!(!passes(&e), "{e:#}");
        // It is answered, as a fault of the lander, with its cause.
        let reply = no(&e);
        assert_eq!(reply.value, Some(json!({"again": true})));
        assert!(
            reply
                .reason
                .unwrap()
                .starts_with("the lander cannot read its queue: ")
        );
    }
}
