/// The commands, in a control seat's turn too: there they go by the turn's relay.
#[tokio::test]
async fn the_commands_search() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    let c = fleet
        .begins("r-0", "Cadence", "Weekly\x1b[2J is too much.")
        .await;
    fleet.says("r-1", &c, "Every two weeks.").await;
    let bridge = fleet.bus.connect("bridge.host-a");
    let relay = PlayedRelay::serve(
        Arc::new(bridge),
        "seat-ctl",
        "controller",
        &[("req.owner.find", 1)],
    )
    .await;
    let relay = relay.unwrap();
    let relay = RelayHub::of(&relay.env(), Arc::new(fleet.clock.clone()));
    let relay = relay.unwrap().unwrap();
    let operator = fleet.bus.connect("operator");
    let hubs: [&dyn Hub; 2] = [&operator, &relay];
    for hub in hubs {
        let run = async |args: &[&str]| {
            let command::Cmd::Find(order) = command::parse(args).unwrap() else {
                panic!("{args:?}")
            };
            order
                .find(hub, Duration::hours(1), |v| printed(v, None))
                .await
        };
        let done = run(&["thread", "find", "two weeks", "cadence"])
            .await
            .unwrap();
        assert_eq!(ids(&done.value), [c.as_str()]);
        assert!(
            done.text.contains("r-1: Every [two weeks]."),
            "{}",
            done.text
        );
        let none = run(&["find", "nowhere"]).await.unwrap();
        assert_eq!(none.text, "nothing found\n");
        let done = run(&["show", &c, "--at", "r-0", "--after", "0"])
            .await
            .unwrap();
        assert!(
            done.text.contains("Weekly [2J is too much."),
            "{}",
            done.text
        );
        assert_eq!(done.value["newer"], 1);
        let none = run(&["show", &c, "--at", "r-9"]).await.unwrap_err();
        assert!(none.to_string().contains("no message r-9"), "{none}");
    }
}
