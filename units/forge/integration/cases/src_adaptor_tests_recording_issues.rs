use crate::command::{self, ask, parse};
use hgl_ai_kit::hub::relay::RelayHub;
use hgl_ai_kit::testing::relay::PlayedRelay;
/// The command in a control seat's turn: there it goes by the turn's relay.
#[tokio::test]
async fn the_command_searches_by_the_relay_of_a_turn() {
    let rig = Rig::filled().await;
    let (bus, clock) = MemoryHub::scripted();
    bus.only("req.forge.*", &["operator", "bridge"]);
    bus.rights(&json!({"unit":"bridge","identity":"bridge","per_host":true}));
    let live = provider(Arc::new(Scripted::new(API)));
    let mut ingress = fixture(Arc::new(bus.connect(ROLE)), live);
    Arc::get_mut(&mut ingress).unwrap().find = rig.texts.public();
    let hub = ingress.hub.clone();
    let running = Service::new(ROLE, "test", hub.clone())
        .boot(hub.clock().now(), None)
        .start(read::Reader(ingress))
        .await
        .unwrap();
    let bridge = Arc::new(bus.connect("bridge.host-a"));
    let sends = [(find::REQUEST, 1)];
    let relay = PlayedRelay::serve(bridge, "seat-ctl", "controller", &sends)
        .await
        .unwrap();
    let turn = RelayHub::of(&relay.env(), Arc::new(clock))
        .unwrap()
        .unwrap();
    let run = async |words: &str| {
        let mut place = command::Place {
            zone: &chrono::Utc,
            now: Time::UNIX_EPOCH,
            read: &mut |_| unreachable!("a search reads no file"),
        };
        let asked = parse(&["issues", "find", words, "--open"], &mut place).unwrap();
        ask(
            &turn,
            asked,
            &command::Caller::default(),
            &mut std::io::sink(),
        )
        .await
        .unwrap()
    };
    let done = run("passkey").await;
    assert_eq!(done.value["issues"].as_array().unwrap().len(), 1);
    assert!(
        done.text.contains("alpha#12  open  Passkeys"),
        "{}",
        done.text
    );
    assert!(run("nowhere").await.text.starts_with("nothing found\n"));
    let sent = relay.exchanges();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["request"]["send"]["kind"], find::REQUEST);
    running.stop().await.unwrap();
}
