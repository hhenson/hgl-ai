//! The commands in a control seat's turn, through the kit's played relay.
use super::*;
use hgl_ai_kit::{hub::relay::RelayHub, testing::relay::PlayedRelay};

async fn run(h: &dyn Hub, args: &[&str]) -> anyhow::Result<Value> {
    let args: Vec<_> = args.iter().map(|a| a.to_string()).collect();
    Ok(command::run(h, &args, None).await?.value)
}

async fn last(ctx: &Ctx) -> Value {
    store::log(ctx.hub.as_ref()).await.unwrap().pop().unwrap()
}

#[tokio::test]
async fn each_command_works_in_a_turn_under_the_seats_name() {
    let (bus, clock) = MemoryHub::scripted();
    let ctx = context(&bus);
    bus.unit("bridge", "bridge", true);
    bus.rights(&json!({"unit":"rules","identity":"rules","request":[{
        "name":"req.rules.set","senders":["operator","bridge"],"roles":["controller"]}]}));
    let service = start(Arc::new(bus.connect("rules"))).await.unwrap();
    let operator = bus.connect("operator");
    let bridge = Arc::new(bus.connect("bridge.host-a"));
    let sends = [("req.rules.set", 1)];
    let played = PlayedRelay::serve(bridge, "control", "controller", &sends)
        .await
        .unwrap();
    let turn = RelayHub::of(&played.env(), Arc::new(clock))
        .unwrap()
        .unwrap();

    // The operator's hold and its name stay through all that the turn does.
    let set = ["hold", "set", "--seat", "w1", "--reason", "disk"];
    let lead = run(&operator, &[&set[..], &["--by", "lead"]].concat()).await;
    let lead = lead.unwrap();
    assert_eq!(
        (&lead["by"], &last(&ctx).await["by"]),
        (&json!("lead"), &json!("lead"))
    );

    let first = run(&turn, &["rules", "show"]).await.unwrap();
    assert_eq!(first["document"], current(&ctx).await);
    let revision = first["revision"].to_string();

    let cap = ["rules", "set", "tasks_in_hand", "7", "--reason", "busy"];
    let cap = [&cap[..], &["--by", "owner"]].concat();
    run(&turn, &cap).await.unwrap();
    assert_eq!(current(&ctx).await["tasks_in_hand"], 7);
    assert_eq!(last(&ctx).await["by"], "control");

    // Another value: one that is already in force is unchanged, not stale.
    let mut stale = [&cap[..], &["--if-revision", &revision]].concat();
    stale[3] = "8";
    let stale = run(&turn, &stale).await.unwrap_err();
    assert!(stale.is::<hgl_ai_kit::command::NotReady>(), "{stale:#}");

    let set = ["hold", "set", "--all", "--reason", "disk", "--by", "deploy"];
    let mine = run(&turn, &set).await.unwrap();
    assert_eq!(mine["by"], "control");
    assert_eq!(last(&ctx).await["by"], "control");
    let listed = run(&turn, &["hold", "list"]).await.unwrap();
    assert_eq!(listed["holds"], json!([lead, mine]));

    let id = mine["id"].to_string();
    let gone = run(&turn, &["hold", "clear", &id]).await.unwrap();
    assert_eq!(gone, json!([mine]));
    assert_eq!(last(&ctx).await["by"], "control");
    let listed = run(&turn, &["hold", "list"]).await.unwrap();
    assert_eq!(listed["holds"], json!([lead]));

    let old = ["rules", "show", "--revision", &revision];
    assert_eq!(run(&turn, &old).await.unwrap(), first);
    let undo = ["rules", "revert", &revision, "--reason", "calm"];
    run(&turn, &undo).await.unwrap();
    // All but the number of the next hold, which never goes back.
    let mut back = current(&ctx).await;
    back["dispatch_hold"]["next"] = first["document"]["dispatch_hold"]["next"].clone();
    assert_eq!(back, first["document"]);
    assert_eq!(last(&ctx).await["by"], "control");
    let log = run(&turn, &["rules", "log"]).await.unwrap();
    assert_eq!(log, json!(store::log(ctx.hub.as_ref()).await.unwrap()));

    // What only the owner and the operator may set is refused with the reason.
    let before = ctx.hub.doc_get(RULES).await.unwrap();
    let review = ["rules", "set", "review", "null", "--reason", "less"];
    let refused = run(&turn, &review).await.unwrap_err().to_string();
    assert!(
        refused.contains("only the owner and the operator may set review"),
        "{refused}"
    );
    assert_eq!(ctx.hub.doc_get(RULES).await.unwrap(), before);
    service.stop().await.unwrap();
}
