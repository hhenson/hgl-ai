#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use hgl_ai_kit::{Service, service::Unit, testing::layout::LaidOut};
    use std::{cell::RefCell, collections::BTreeSet};

    struct Played;
    impl Unit for Played {}

    #[tokio::test]
    async fn the_lander_starts_only_while_the_first_event_is_there() {
        let layout = hub::contracts().unwrap();
        let laid = LaidOut::start(&layout, &["lander", "rules", "operator"]).await;
        let clock = || Arc::new(UtcClock);
        let client = laid.connect("operator", clock()).await.unwrap();
        let js = laid.admin();
        first_event_is_there(js).await.unwrap();

        let on = RefCell::new(BTreeSet::new());
        let calls = RefCell::new(vec![]);
        let control = |args: &[&str]| -> Result<String> {
            calls.borrow_mut().push(args.join(" "));
            let known = on.borrow().contains(*args.last().unwrap());
            Ok(match args {
                ["is-enabled", _] if known => "enabled".into(),
                ["is-active", _] if known => "active".into(),
                ["enable", "--now", service] => {
                    on.borrow_mut().insert((*service).to_owned());
                    String::new()
                }
                _ => String::new(),
            })
        };
        let names = ["lander", "rules"];
        let mut running = vec![];
        for name in names {
            let hub = Arc::new(laid.connect(name, clock()).await.unwrap());
            running.push(Service::new(name, "1", hub).start(Played).await.unwrap());
        }
        let wait = Duration::from_secs(60);
        let go = |names: &'static [&'static str], wait| {
            let services: Vec<_> = names
                .iter()
                .map(|name| (*name, crate::pair::single(name)))
                .collect();
            let (client, layout) = (&client, &layout);
            async move { each(js, client, layout, "one", &services, wait, control).await }
        };
        let starts = || {
            let calls = calls.take();
            calls.into_iter().filter(|c| c.starts_with("enable"))
        };
        go(&["lander", "rules"], wait).await.unwrap();
        assert_eq!(
            starts().collect::<Vec<_>>(),
            [
                "enable --now hgl-v3-lander.service",
                "enable --now hgl-v3-rules.service"
            ]
        );

        // The hub drops its first event later: the lander that runs stays.
        let mut events = js.get_stream("EVT").await.unwrap();
        assert!(events.info().await.unwrap().state.last_sequence >= 2);
        events.purge().sequence(2).await.unwrap();
        go(&["lander", "rules"], wait).await.unwrap();
        assert_eq!(starts().count(), 0);
        on.borrow_mut().clear();
        let why = go(&["lander"], wait).await.unwrap_err().to_string();
        assert!(why.contains("no longer holds its first event"), "{why}");
        assert_eq!(starts().count(), 0);

        // One that says nothing is named, with its log.
        for service in running {
            service.stop().await.unwrap();
        }
        let why = go(&["rules"], Duration::ZERO).await.unwrap_err();
        assert!(why.to_string().contains("logs/rules.log"), "{why}");
    }
}
