use hgl_ai_kit::hub::relay::RELAY_ENV;
use std::{ffi::OsStr, net::Ipv4Addr};
use tokio::{
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
};
const RELAYED: usize = 8;
/// The relay at `to` behind the bridge's bound: a connection past it is closed with no answer.
async fn bounded(to: String) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let task = tokio::spawn(async move {
        let mut open = JoinSet::new();
        while let Ok((mut from, _)) = listener.accept().await {
            while open.try_join_next().is_some() {}
            if open.len() < RELAYED {
                let to = to.clone();
                open.spawn(async move {
                    let mut to = TcpStream::connect(to).await.unwrap();
                    drop(tokio::io::copy_bidirectional(&mut from, &mut to).await);
                });
            }
        }
    });
    (address, task)
}

/// In a control seat's turn each read is a connection to the relay.
#[tokio::test]
async fn a_turns_relay_reads_more_threads_than_it_takes_at_once() {
    let fleet = Fleet::new().await;
    let _up = fleet.start().await;
    for n in 0..3 * RELAYED {
        fleet.said(&format!("r-{n}"), start("Cadence")).await;
    }
    let bridge = Arc::new(fleet.bus.connect("bridge.host-a"));
    let relay = PlayedRelay::serve(bridge, "seat-ctl", "controller", &[]).await;
    let relay = relay.unwrap();
    let mut env = relay.env();
    let address = env.get_mut(OsStr::new(RELAY_ENV)).unwrap();
    let (front, task) = bounded(address.to_str().unwrap().to_owned()).await;
    *address = front.into();
    let hub = RelayHub::of(&env, Arc::new(fleet.clock.clone()));
    let hub = hub.unwrap().unwrap();
    let list = command::parse(&["list"]).unwrap();
    let list = command::read(&hub, &list, None).await.unwrap();
    assert_eq!(list.value["threads"].as_array().unwrap().len(), 3 * RELAYED);
    let done = since(&hub, &Start::Back, 100, None).await.unwrap();
    assert_eq!(lines(&done).len(), 3 * RELAYED);
    task.abort();
}
