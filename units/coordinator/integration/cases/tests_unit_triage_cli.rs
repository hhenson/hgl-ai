use hgl_ai_kit::testing::relay::PlayedRelay;
#[tokio::test]
async fn works_through_a_turns_relay_without_a_host_file() {
    let (memory, _) = seeded_hub().await;
    let bridge: Arc<dyn Hub> = Arc::new(memory.connect("bridge.host-a"));
    let relay = PlayedRelay::serve(bridge, "deputy", "deputy", &[])
        .await
        .unwrap();
    let turn = command::Ctx {
        args: ["coordinator", "triage", "--repo", "beta"]
            .map(str::to_owned)
            .to_vec(),
        env: relay.env(),
        ..Default::default()
    };
    let filter = triage::asked(&turn).unwrap().unwrap();
    let hub = command::hub(&turn, || anyhow::bail!("a turn reads no host file"))
        .await
        .unwrap();
    let done = triage::show(hub.as_ref(), &filter).await.unwrap();
    let list = done.value["triage"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["repo"], "beta");
    assert_eq!(list[0]["state"], "ended");
    assert!(!relay.exchanges().is_empty());
}
