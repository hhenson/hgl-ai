use futures::StreamExt;
use hgl_ai_coordinator::one_more;
use hgl_ai_kit::command;

use hgl_ai_kit::testing::relay::PlayedRelay;
/// The command in the controller's turn. The relay reads no event, so the
/// task comes from the escalation's ID.
#[tokio::test]
async fn the_command_asks_by_the_relay_of_the_turn() {
    let (p, _, ctx) = coding().await;
    play(&ctx, &idle(&p, "stop-1", |_| ())).await;
    let id = last(&p);
    let id = id.as_str();
    let state = p.connect("state");
    let row = state.doc_get("doc.state.task.ready").await.unwrap();
    let key = "doc.state.task.demo.12";
    state.doc_create(key, row.unwrap().value).await.unwrap();

    let sends = [("req.coordinator.again", 1)];
    let bridge = p.connect("bridge.host-a");
    let relay = PlayedRelay::serve(bridge, "controller", "controller", &sends);
    let relay = relay.await.unwrap();
    let run = async |args: &[&str]| -> anyhow::Result<command::Done> {
        let turn = command::Ctx {
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            env: relay.env(),
            ..Default::default()
        };
        let asked = one_more::asked(&turn)?.expect("a turn to ask for");
        let hub = command::hub(&turn, || anyhow::bail!("a turn reads no host file")).await?;
        one_more::send(hub.as_ref(), asked, &hgl_ai_coordinator::Tuning::default()).await
    };
    let mut requests = ctx.hub.requests("coordinator").await.unwrap();
    let serve = async {
        for _ in 0..2 {
            let d = requests.next().await.unwrap().unwrap();
            let m = d.message.clone().unwrap();
            let reply = service().request(&ctx, &m).await;
            ctx.hub.answer(&m, reply.body(&m.env.id)).await.unwrap();
            d.ack().await.unwrap();
        }
    };
    let ask = ["coordinator", "again", id, "--reason", WHY];
    let asked = async { (run(&ask).await, run(&ask[1..]).await) };
    let ((first, second), ()) = tokio::join!(asked, serve);
    let decision = decisions(&p, "assign").pop().unwrap();
    let said = format!(
        "one more turn for the worker of demo#12: {}\n",
        decision.env.id
    );
    assert_eq!(first.unwrap().text, said);
    let why = second.unwrap_err().to_string();
    assert!(why.contains("answered before"), "{why}");
    assert_eq!(assigns(&p).len(), 1);

    let sent = relay.exchanges().len();
    for args in [
        &["again"][..],
        &["again", id],
        &["again", id, "--reason"],
        &["again", id, "--reason", " "],
        &["again", "no id", "--reason", WHY],
        &["again", id, "--reason", WHY, "--account"],
    ] {
        let why = run(args).await.unwrap_err();
        assert_eq!(
            command::exit_code_for(&why),
            command::EXIT_USAGE,
            "{args:?}"
        );
        assert!(why.to_string().contains("ESCALATION --reason TEXT"));
    }
    assert_eq!(relay.exchanges().len(), sent);
    let why = run(&["again", "halted-1-none", "--reason", WHY]).await;
    let why = why.unwrap_err().to_string();
    assert!(why.contains("no escalation of a worker"), "{why}");
}
