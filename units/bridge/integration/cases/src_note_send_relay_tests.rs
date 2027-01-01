async fn exchange(endpoint: &Endpoint, request: Value) -> Value {
    let mut socket = TcpStream::connect(endpoint.address()).await.unwrap();
    socket
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    BufReader::new(socket).read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_relay_authenticates_stamps_and_records_a_test_before_sending() {
    let (mut p, handler) = relay("designer");
    let doc = handler.doc.clone();
    // Both are valid tester requests, but neither is a role's custom run.
    p.hub.answered_by(&[]);
    let (examples, _) = p.contracts.examples("req.tester.run.v1").unwrap();
    for kind in ["release", "rehearsal"] {
        let mut body = examples
            .iter()
            .find(|e| e.value["body"]["kind"] == kind)
            .unwrap()
            .value["body"]
            .clone();
        body["repo"] = json!("demo");
        handler.bus.check("req.tester.run.v1", &body).unwrap();
        let message =
            json!({"kind":"req.tester.run","about":{"repo":"demo","issue":7},"body":body});
        assert!(handler.send(&message).await.is_err());
        assert!(doc.lock().await.revision.is_none());
        assert!(p.hub.unrouted().is_empty());
    }
    p.hub.answered_by(&["tester".into()]);
    let endpoint = Endpoint::bind().await.unwrap();
    let token = endpoint.token();
    let (stop, rx) = watch::channel(false);
    let tester = p.connect(&p.identity("tester"));
    let mut requests = tester.requests("tester").await.unwrap();
    p.connect("rules")
        .doc_create(RULES, json!({}))
        .await
        .unwrap();
    let client = async {
        let send = json!({"kind":"evt.roles.blocked","body":{"text":"build unavailable"},"seat":"fake","role":"controller"});
        for request in [
            json!({"token":"wrong","send":send}),
            json!({"token":token,"send":{"kind":"req.rules.set","body":{}}}),
            json!({"token":token,"read":{"doc":"doc.bridge.seat.control.desk"}}),
            json!({"token":token,"read":{"doc":RULES},"send":send}),
            json!({"token":token,"send":{"kind":"evt.roles.done","body":{"for":"debug","ask":"someone"}}}),
        ] {
            assert!(exchange(&endpoint, request).await["error"].is_string());
        }
        let read = json!({"token":token,"read":{"doc":RULES}});
        assert_eq!(exchange(&endpoint, read).await["ok"]["value"], json!({}));
        let reply = exchange(&endpoint, json!({"token":token,"send":send})).await;
        let msg = handler
            .bus
            .hub
            .fetch(reply["ok"]["id"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(msg.env.sender, p.identity("bridge"));
        assert_eq!(msg.env.seat.as_deref(), Some("desk"));
        assert_eq!(msg.env.role.as_deref(), Some("designer"));
        let request = json!({"token":token,"send":{"kind":"req.tester.run","about":{"repo":"demo","issue":7},
            "body":{"repo":"demo","id":"20261218-181500-6e7f80","kind":"custom","build":"20261127-083000-3fa9c1","steps":["unit"]}}});
        let answer = async {
            let d = requests.next().await.unwrap().unwrap();
            let m = d.message.as_ref().unwrap();
            assert_eq!(m.body["notify"], "desk");
            let value = doc.lock().await.value.clone();
            assert_eq!(value["asks"][0]["id"], m.env.id);
            assert_eq!(value["asks"][0]["kind"], "test");
            tester
                .answer(m, Reply::refused("no test").body(&m.env.id))
                .await
                .unwrap();
            d.ack().await.unwrap();
        };
        let (reply, ()) = tokio::join!(exchange(&endpoint, request), answer);
        assert_eq!(reply["ok"]["state"], "refused");
        assert_eq!(doc.lock().await.value["asks"], json!([]));
        stop.send_replace(true);
    };
    tokio::join!(client, endpoint.serve(rx, &handler));
    let errors = p.check_published(&UnitToml::load(Path::new("unit.toml")).unwrap());
    assert!(errors.is_empty(), "{errors:?}");
}

/// A worker's search goes out as asked, and its new issue with the line
/// that names it. Each answer reaches the turn.
#[tokio::test(start_paused = true)]
async fn a_workers_issue_search_and_new_issue_are_answered_in_its_turn() {
    let (mut p, handler) = bound_relay().await;
    prepare(&handler).await;
    let mut issue = proposal(&p);
    // Its own such line does not stand in for the bridge's.
    let text = "Proposed by the operator.\n\nThe tester needs a limit.";
    issue["body"] = json!(text);
    let mut named = issue.clone();
    named["body"] = json!(format!(
        "Proposed by the debugger of #12 (seat `worker.debug.demo.12`).\n\n{text}"
    ));
    let find = json!({"words":"passkey","repos":["demo","other"]});
    let found = json!({"issues":[{"repo":"demo","issue":9,"title":"A passkey","state":"open",
        "labels":[],"created_at":"20261223T160500Z","updated_at":"20261223T160500Z"}],
        "as_of":"20261223T165900Z"});
    let created = json!({"op":"create_issue","key":issue["key"],"number":2400,"created":true});
    let forge = p.connect(&p.identity("forge"));
    let mut requests = forge.requests("forge").await.unwrap();
    for (kind, v, body, sent, value) in [
        ("req.forge.find", 2, &find, &find, found),
        ("req.forge.write", 1, &issue, &named, created),
    ] {
        let answer = async {
            let d = requests.next().await.unwrap().unwrap();
            let m = d.message.clone().unwrap();
            assert_eq!((m.env.kind.as_str(), m.env.v), (kind, v));
            assert_eq!(m.env.role.as_deref(), Some("debugger"));
            assert_eq!(m.body, *sent);
            let reply = Reply::value(value.clone()).body(&m.env.id);
            forge.answer(&m, reply).await.unwrap();
            d.ack().await.unwrap();
            m.env.id
        };
        let asked = [json!({"send":{"kind":kind,"body":body}})];
        let (reply, id) = tokio::join!(replies(&mut p, &handler, &asked), answer);
        assert_eq!(
            reply[0],
            json!({"ok":{"id":id,"state":"done","value":value}})
        );
    }
    let errors = p.check_published(&UnitToml::load(Path::new("unit.toml")).unwrap());
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test(start_paused = true)]
async fn a_worker_asks_the_forge_for_no_other_write() {
    let (mut p, handler) = bound_relay().await;
    prepare(&handler).await;
    let why = |op: &str| {
        format!("a worker may ask the forge for a new issue only (create_issue), not {op}")
    };
    let mut refused = Vec::new();
    let (examples, _) = p.contracts.examples("req.forge.write.v1").unwrap();
    // Every other op of the contract. It has no example of `remove_label`,
    // which has the fields of `add_label`.
    for (op, like) in [
        ("post_comment", "post_comment"),
        ("add_label", "add_label"),
        ("remove_label", "add_label"),
        ("rename_label", "rename_label"),
    ] {
        let example = examples.iter().find(|e| e.value["body"]["op"] == like);
        let mut body = example.unwrap().value["body"].clone();
        body["op"] = json!(op);
        body["repo"] = json!("demo");
        handler.bus.check("req.forge.write.v1", &body).unwrap();
        refused.push((body, why(op)));
    }
    // The contract's version 1 has no such ops.
    for op in ["close_issue", "set_dependency", "remove_dependency"] {
        refused.push((json!({"op":op}), why(op)));
    }
    let mut elsewhere = proposal(&p);
    elsewhere["repo"] = json!("other");
    refused.push((
        elsewhere,
        "a worker may propose an issue only in the repository of its task: demo".into(),
    ));
    let other = "a worker may give a new issue unit:* labels only";
    let name = "a unit: label takes a unit's name (^[a-z][a-z0-9-]{0,31}$)";
    for (label, why) in [
        ("ready", other),
        ("priority", other),
        ("risk:low", other),
        ("Unit:bridge", other),
        ("unit:", name),
        ("unit:a,ready", name),
        ("unit:Big_Name", name),
    ] {
        let mut body = proposal(&p);
        body["labels"] = json!(["unit:bridge", label]);
        refused.push((body, format!("{why}, not {label}")));
    }
    let mut body = proposal(&p);
    body["labels"] = json!(["unit:bridge", "unit:bad\\'\n\u{1b}[31m"]);
    refused.push((body, format!(r"{name}, not unit:bad\\'\n\u{{1b}}[31m")));
    let asked: Vec<_> = refused
        .iter()
        .map(|(body, _)| json!({"send":{"kind":"req.forge.write","body":body}}))
        .collect();
    let said = replies(&mut p, &handler, &asked).await;
    for (reply, (body, why)) in said.iter().zip(&refused) {
        assert_eq!(*reply, json!({"error":why}), "{body}");
    }
    // Nor in the name of another task.
    let foreign = json!({"send":{"kind":"req.forge.write","about":{"repo":"other","issue":12},
        "body":proposal(&p)}});
    let said = replies(&mut p, &handler, &[foreign]).await;
    assert_eq!(said[0], json!({"error":"another task"}));
    assert!(p.hub.stored().is_empty() && p.hub.sent_calls().is_empty());
}

/// A control seat's request goes out as it stands, whatever its op, in the
/// version of its role and with the role that the bridge stamps.
#[tokio::test(start_paused = true)]
async fn a_control_seats_requests_go_in_its_roles_version() {
    for (role, kind, v) in [
        (deputy::ROLE, "req.forge.find", 2),
        (deputy::ROLE, "req.owner.find", 1),
        ("architect", "req.forge.find", 2),
        ("architect", "req.forge.write", 1),
        ("triage", "req.forge.find", 2),
        ("triage", "req.forge.write", 3),
    ] {
        let (mut p, handler) = relay(role);
        let unit = kind.split('.').nth(1).unwrap();
        let service = p.connect(&p.identity(unit));
        let mut requests = service.requests(unit).await.unwrap();
        let (examples, _) = p.contracts.examples(&format!("{kind}.v{v}")).unwrap();
        let bodies: Vec<_> = examples.iter().map(|e| e.value["body"].clone()).collect();
        assert!(!bodies.is_empty());
        for body in bodies {
            let answer = async {
                let d = requests.next().await.unwrap().unwrap();
                let m = d.message.clone().unwrap();
                assert_eq!((m.env.kind.as_str(), m.env.v), (kind, v));
                assert_eq!(m.env.role.as_deref(), Some(role));
                assert_eq!(m.body, body);
                let reply = Reply::refused("not now").body(&m.env.id);
                service.answer(&m, reply).await.unwrap();
                d.ack().await.unwrap();
            };
            let asked = [json!({"send":{"kind":kind,"body":body}})];
            let (reply, ()) = tokio::join!(replies(&mut p, &handler, &asked), answer);
            assert_eq!(reply[0]["ok"]["state"], "refused");
        }
        let errors = p.check_published(&UnitToml::load(Path::new("unit.toml")).unwrap());
        assert!(errors.is_empty(), "{errors:?}");
    }
}

/// A worker, a control seat and the deputy search by words and read one issue whole. Each
/// answer reaches the turn as the adaptor gave it, also its refusal.
#[tokio::test(start_paused = true)]
async fn every_role_finds_by_words_and_reads_one_issue_whole() {
    for role in ["debugger", "architect", deputy::ROLE] {
        let (mut p, handler) = if role == "debugger" {
            let (p, handler) = bound_relay().await;
            prepare(&handler).await;
            (p, handler)
        } else {
            relay(role)
        };
        let (examples, _) = p.contracts.examples("forge-find-result.v2").unwrap();
        let result = |name: &str| {
            let example = examples.iter().find(|e| e.file.ends_with(name));
            example.unwrap().value.clone()
        };
        let issue = |repo: &str| json!({"issue":{"repo":repo,"number":12}});
        let private = "private, or not known to be public: hidden";
        let forge = p.connect(&p.identity("forge"));
        let mut requests = forge.requests("forge").await.unwrap();
        for (body, reply) in [
            (
                json!({"words":"passkey"}),
                Reply::value(result("found.json")),
            ),
            (issue("demo"), Reply::value(result("issue.json"))),
            (issue("hidden"), Reply::refused(private)),
        ] {
            let answer = async {
                let d = requests.next().await.unwrap().unwrap();
                let m = d.message.clone().unwrap();
                assert_eq!((m.env.kind.as_str(), m.env.v), ("req.forge.find", 2));
                assert_eq!(m.env.role.as_deref(), Some(role));
                assert_eq!(m.body, body);
                let reply = reply.body(&m.env.id);
                forge.answer(&m, reply.clone()).await.unwrap();
                d.ack().await.unwrap();
                reply
            };
            let asked = [json!({"send":{"kind":"req.forge.find","body":body}})];
            let (said, reply) = tokio::join!(replies(&mut p, &handler, &asked), answer);
            assert_eq!(said[0], json!({"ok":reply}), "{role}");
        }
        let errors = p.check_published(&UnitToml::load(Path::new("unit.toml")).unwrap());
        assert!(errors.is_empty(), "{errors:?}");
    }
}

/// The version of `req.forge.write` that every other role sends has no such op.
#[tokio::test(start_paused = true)]
async fn only_triage_closes_an_issue() {
    let close = json!({"op":"close_issue","key":"desk:close:demo-31","repo":"demo",
        "number":31,"comment":"A duplicate of demo#12."});
    for role in ["architect", "controller", "designer"] {
        let (mut p, handler) = relay(role);
        let asked = [json!({"send":{"kind":"req.forge.write","body":close}})];
        let said = replies(&mut p, &handler, &asked).await;
        let why = "the body breaks the contract req.forge.write.v1";
        assert_eq!(said[0], json!({"error":why}), "{role}");
        assert!(p.hub.stored().is_empty() && p.hub.sent_calls().is_empty());
    }
}

/// The reply lines to `asked`, each by the contract.
async fn replies(p: &mut Player, handler: &Handler, asked: &[Value]) -> Vec<Value> {
    let endpoint = Endpoint::bind().await.unwrap();
    let (stop, rx) = watch::channel(false);
    let client = async {
        let mut replies = Vec::new();
        for operation in asked {
            let mut request = operation.clone();
            request["token"] = json!(endpoint.token());
            let reply = exchange(&endpoint, request.clone()).await;
            let line = json!({"request":request,"reply":reply});
            let errors = p.contracts.check("cmd.bridge.relay.v2", &line);
            assert!(errors.is_empty(), "{line}: {errors:?}");
            replies.push(reply);
        }
        stop.send_replace(true);
        replies
    };
    tokio::join!(client, endpoint.serve(rx, handler)).0
}

#[tokio::test(start_paused = true)]
async fn a_listing_and_a_missing_document_are_served_within_what_may_be_read() {
    let (mut p, handler) = relay("controller");
    let rules = p.connect("rules");
    rules.doc_create(RULES, json!({"n":1})).await.unwrap();
    for n in [1, 2] {
        let name = format!("doc.rules.archive.r{n}");
        rules.doc_create(&name, json!({"n":n})).await.unwrap();
    }
    let state = p.connect("state");
    for name in ["doc.state.task.demo.12", "doc.state.task.demo.7"] {
        state.doc_create(name, json!({})).await.unwrap();
    }
    state
        .doc_create("doc.state.pr.demo.7", json!({}))
        .await
        .unwrap();
    let list = |prefix: &str| json!({"list":{"prefix":prefix}});
    let read = |doc: &str| json!({"read":{"doc":doc}});
    let served = [
        (
            list("doc.state.task."),
            json!({"names":["doc.state.task.demo.12","doc.state.task.demo.7"]}),
        ),
        (list("doc.tester.run."), json!({"names":[]})),
        (
            list("doc.rules.archive."),
            json!({"names":["doc.rules.archive.r1","doc.rules.archive.r2"]}),
        ),
        (read("doc.state.task.demo.8"), json!({"missing":true})),
        (
            json!({"read":{"doc":"doc.state.task.demo.7","revision":9999}}),
            json!({"missing":true}),
        ),
    ];
    let asked: Vec<_> = served.iter().map(|(asked, _)| asked.clone()).collect();
    let replies_to = replies(&mut p, &handler, &asked).await;
    for ((asked, ok), reply) in served.iter().zip(replies_to) {
        assert_eq!(reply, json!({"ok":ok}), "{asked}");
    }
    let kept = replies(&mut p, &handler, &[read("doc.rules.archive.r2")]).await;
    assert_eq!(kept[0]["ok"]["value"], json!({"n":2}));
    // Above what may be read, or beside it.
    for prefix in [
        "doc.bridge.",
        "doc.bridge.seat.",
        "doc.builder.",
        "doc.owner.",
        "doc.rules.",
        "doc.rules.request.",
        "doc.rules.rules.",
    ] {
        let reply = replies(&mut p, &handler, &[list(prefix)]).await;
        let why = format!("not every document under {prefix} may be read");
        assert_eq!(reply[0], json!({"error":why}));
    }
    let reply = replies(&mut p, &handler, &[read("doc.rules.journal")]).await;
    assert_eq!(reply[0], json!({"error":"doc.rules.journal is private"}));
    // The contract has no such prefix: the bridge refuses the line itself.
    for prefix in ["doc.", "doc.state", "doc.state.task.demo.1"] {
        let line = json!({"token":"0","list":{"prefix":prefix}});
        let refused = handler.handle(&line).await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            "the request breaks the contract cmd.bridge.relay.v2",
            "{prefix}"
        );
        assert!(handler.list(&json!({"prefix":prefix})).await.is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn the_deputy_is_served_what_another_seat_is_refused() {
    let queue = "doc.lander.queue.demo";
    let own = "doc.lander.dispatch.demo";
    let asked = [
        json!({"read":{"doc":queue}}),
        json!({"list":{"prefix":"doc.lander.queue."}}),
        json!({"read":{"doc":own}}),
        json!({"list":{"prefix":"doc.lander."}}),
    ];
    let private = |name: &str| json!({"error":format!("{name} is private")});
    let above = |prefix: &str| {
        let why = format!("not every document under {prefix} may be read");
        json!({"error":why})
    };
    for role in [deputy::ROLE, "designer"] {
        let (mut p, handler) = relay(role);
        let lander = p.connect(&p.identity("lander"));
        for name in [queue, own] {
            lander.doc_create(name, json!({"n":1})).await.unwrap();
        }
        let said = replies(&mut p, &handler, &asked).await;
        if role == deputy::ROLE {
            assert_eq!(said[0]["ok"]["value"], json!({"n":1}));
            assert_eq!(said[1], json!({"ok":{"names":[queue]}}));
        } else {
            assert_eq!(said[0], private(queue));
            assert_eq!(said[1], above("doc.lander.queue."));
        }
        assert_eq!(said[2], private(own));
        assert_eq!(said[3], above("doc.lander."));
    }
}

/// `hgl-ai coordinator blocked` lists `doc.coordinator.blocked.` and reads each key through
/// the turn relay: allowed for the deputy under `unit.toml`'s `consumes`, refused for other
/// roles and for sibling coordinator documents (hgl-ai#5569).
#[tokio::test(start_paused = true)]
async fn the_deputy_lists_and_reads_blocked_tasks_and_other_roles_are_refused() {
    let unit = UnitToml::load(Path::new("unit.toml")).unwrap();
    let prefix = "doc.coordinator.blocked.";
    let demo_prefix = "doc.coordinator.blocked.demo.";
    let first = "doc.coordinator.blocked.demo.12";
    let second = "doc.coordinator.blocked.other.7";
    let missing = "doc.coordinator.blocked.demo.99";
    let bare = "doc.coordinator.blocked";
    let task = "doc.coordinator.task.demo.12";
    let override_doc = "doc.coordinator.override.r1";
    let private = |name: &str| json!({"error":format!("{name} is private")});
    let above = |prefix: &str| {
        let why = format!("not every document under {prefix} may be read");
        json!({"error":why})
    };
    let roles = [
        deputy::ROLE,
        "controller",
        "designer",
        "architect",
        "triage",
        "implementor",
        "reviewer",
    ];
    for role in roles {
        let (mut p, handler) = relay(role);
        p.limit_reads(&unit);
        let id = "doc.coordinator.blocked.v1";
        let (examples, _) = p.contracts.examples(id).unwrap();
        assert!(examples.len() >= 2);
        let held = examples[0].value.clone();
        let waiting = examples[1].value.clone();
        let hub = p.connect(&p.identity("coordinator"));
        let rev = hub.doc_create(first, held.clone()).await.unwrap();
        hub.doc_create(second, waiting.clone()).await.unwrap();
        hub.doc_create(task, json!({})).await.unwrap();
        hub.doc_create(override_doc, json!({})).await.unwrap();
        let asked = [
            json!({"list":{"prefix":prefix}}),
            json!({"list":{"prefix":demo_prefix}}),
            json!({"read":{"doc":first}}),
            json!({"read":{"doc":first,"revision":rev.0}}),
            json!({"read":{"doc":second}}),
            json!({"read":{"doc":missing}}),
            json!({"read":{"doc":bare}}),
            json!({"read":{"doc":task}}),
            json!({"read":{"doc":override_doc}}),
            json!({"list":{"prefix":"doc.coordinator."}}),
        ];
        let said = replies(&mut p, &handler, &asked).await;
        if role == deputy::ROLE {
            let ok_first = json!({"ok":{"revision":rev.0,"value":held}});
            assert_eq!(said[0], json!({"ok":{"names":[first, second]}}));
            assert_eq!(said[1], json!({"ok":{"names":[first]}}));
            assert_eq!(said[2], ok_first);
            assert_eq!(said[3], ok_first);
            assert_eq!(said[4]["ok"]["value"], waiting);
            assert_eq!(said[5], json!({"ok":{"missing":true}}));
        } else {
            assert_eq!(said[0], above(prefix), "{role}");
            assert_eq!(said[1], above(demo_prefix), "{role}");
            assert_eq!(said[2], private(first), "{role}");
            assert_eq!(said[3], private(first), "{role}");
            assert_eq!(said[4], private(second), "{role}");
            assert_eq!(said[5], private(missing), "{role}");
        }
        assert_eq!(said[6], private(bare), "{role}");
        assert_eq!(said[7], private(task), "{role}");
        assert_eq!(said[8], private(override_doc), "{role}");
        assert_eq!(said[9], above("doc.coordinator."), "{role}");
        let refused = p.refused_reads(&unit);
        assert!(refused.is_empty(), "{role}: {refused:?}");
    }
}

/// `hgl-ai coordinator blocked` also lists `doc.coordinator.waiting.` and reads each key through
/// the turn relay: allowed for the deputy under `unit.toml`'s `consumes`, refused for other
/// roles and for sibling coordinator documents (hgl-ai#8062).
#[tokio::test(start_paused = true)]
async fn the_deputy_lists_and_reads_waits_and_other_roles_are_refused() {
    let unit = UnitToml::load(Path::new("unit.toml")).unwrap();
    let prefix = "doc.coordinator.waiting.";
    let demo_prefix = "doc.coordinator.waiting.demo.";
    let first = "doc.coordinator.waiting.demo.12";
    let second = "doc.coordinator.waiting.other.7";
    let missing = "doc.coordinator.waiting.demo.99";
    let bare = "doc.coordinator.waiting";
    let task = "doc.coordinator.task.demo.12";
    let override_doc = "doc.coordinator.override.r1";
    let private = |name: &str| json!({"error":format!("{name} is private")});
    let above = |prefix: &str| {
        let why = format!("not every document under {prefix} may be read");
        json!({"error":why})
    };
    let roles = [
        deputy::ROLE,
        "controller",
        "designer",
        "architect",
        "triage",
        "implementor",
        "reviewer",
    ];
    for role in roles {
        let (mut p, handler) = relay(role);
        p.limit_reads(&unit);
        let id = "doc.coordinator.waiting.v1";
        let (examples, _) = p.contracts.examples(id).unwrap();
        assert!(examples.len() >= 2);
        let demo = examples[0].value.clone();
        let mut other = examples[1].value.clone();
        other["task"] = json!({"repo":"other","issue":7});
        handler.bus.check(id, &demo).unwrap();
        handler.bus.check(id, &other).unwrap();
        let hub = p.connect(&p.identity("coordinator"));
        let rev = hub.doc_create(first, demo.clone()).await.unwrap();
        hub.doc_create(second, other.clone()).await.unwrap();
        hub.doc_create(task, json!({})).await.unwrap();
        hub.doc_create(override_doc, json!({})).await.unwrap();
        let asked = [
            json!({"list":{"prefix":prefix}}),
            json!({"list":{"prefix":demo_prefix}}),
            json!({"read":{"doc":first}}),
            json!({"read":{"doc":first,"revision":rev.0}}),
            json!({"read":{"doc":second}}),
            json!({"read":{"doc":missing}}),
            json!({"read":{"doc":bare}}),
            json!({"read":{"doc":task}}),
            json!({"read":{"doc":override_doc}}),
            json!({"list":{"prefix":"doc.coordinator."}}),
        ];
        let said = replies(&mut p, &handler, &asked).await;
        if role == deputy::ROLE {
            let ok_first = json!({"ok":{"revision":rev.0,"value":demo}});
            assert_eq!(said[0], json!({"ok":{"names":[first, second]}}));
            assert_eq!(said[1], json!({"ok":{"names":[first]}}));
            assert_eq!(said[2], ok_first);
            assert_eq!(said[3], ok_first);
            assert_eq!(said[4]["ok"]["value"], other);
            assert_eq!(said[5], json!({"ok":{"missing":true}}));
        } else {
            assert_eq!(said[0], above(prefix), "{role}");
            assert_eq!(said[1], above(demo_prefix), "{role}");
            assert_eq!(said[2], private(first), "{role}");
            assert_eq!(said[3], private(first), "{role}");
            assert_eq!(said[4], private(second), "{role}");
            assert_eq!(said[5], private(missing), "{role}");
        }
        assert_eq!(said[6], private(bare), "{role}");
        assert_eq!(said[7], private(task), "{role}");
        assert_eq!(said[8], private(override_doc), "{role}");
        assert_eq!(said[9], above("doc.coordinator."), "{role}");
        let refused = p.refused_reads(&unit);
        assert!(refused.is_empty(), "{role}: {refused:?}");
    }
}

/// `hgl-ai coordinator triage` lists `doc.coordinator.triage.` and reads each key through
/// the turn relay: allowed for the deputy under `unit.toml`'s `consumes`, refused for other
/// roles and for sibling coordinator documents (hgl-ai#5587).
#[tokio::test(start_paused = true)]
async fn the_deputy_lists_and_reads_triage_state_and_other_roles_are_refused() {
    let unit = UnitToml::load(Path::new("unit.toml")).unwrap();
    let prefix = "doc.coordinator.triage.";
    let first = "doc.coordinator.triage.demo";
    let second = "doc.coordinator.triage.other";
    let missing = "doc.coordinator.triage.absent";
    let bare = "doc.coordinator.triage";
    let task = "doc.coordinator.task.demo.12";
    let override_doc = "doc.coordinator.override.r1";
    let private = |name: &str| json!({"error":format!("{name} is private")});
    let above = |prefix: &str| {
        let why = format!("not every document under {prefix} may be read");
        json!({"error":why})
    };
    let roles = [
        deputy::ROLE,
        "controller",
        "designer",
        "architect",
        "triage",
        "implementor",
        "reviewer",
    ];
    for role in roles {
        let (mut p, handler) = relay(role);
        p.limit_reads(&unit);
        let id = "doc.coordinator.triage.v1";
        let (examples, _) = p.contracts.examples(id).unwrap();
        assert!(examples.len() >= 2);
        let demo = examples[0].value.clone();
        let mut other = examples[1].value.clone();
        other["repo"] = json!("other");
        handler.bus.check(id, &demo).unwrap();
        handler.bus.check(id, &other).unwrap();
        let hub = p.connect(&p.identity("coordinator"));
        let rev = hub.doc_create(first, demo.clone()).await.unwrap();
        hub.doc_create(second, other.clone()).await.unwrap();
        hub.doc_create(task, json!({})).await.unwrap();
        hub.doc_create(override_doc, json!({})).await.unwrap();
        let asked = [
            json!({"list":{"prefix":prefix}}),
            json!({"read":{"doc":first}}),
            json!({"read":{"doc":first,"revision":rev.0}}),
            json!({"read":{"doc":second}}),
            json!({"read":{"doc":missing}}),
            json!({"read":{"doc":bare}}),
            json!({"read":{"doc":task}}),
            json!({"read":{"doc":override_doc}}),
            json!({"list":{"prefix":"doc.coordinator."}}),
        ];
        let said = replies(&mut p, &handler, &asked).await;
        if role == deputy::ROLE {
            let ok_first = json!({"ok":{"revision":rev.0,"value":demo}});
            assert_eq!(said[0], json!({"ok":{"names":[first, second]}}));
            assert_eq!(said[1], ok_first);
            assert_eq!(said[2], ok_first);
            assert_eq!(said[3]["ok"]["value"], other);
            assert_eq!(said[4], json!({"ok":{"missing":true}}));
        } else {
            assert_eq!(said[0], above(prefix), "{role}");
            assert_eq!(said[1], private(first), "{role}");
            assert_eq!(said[2], private(first), "{role}");
            assert_eq!(said[3], private(second), "{role}");
            assert_eq!(said[4], private(missing), "{role}");
        }
        assert_eq!(said[5], private(bare), "{role}");
        assert_eq!(said[6], private(task), "{role}");
        assert_eq!(said[7], private(override_doc), "{role}");
        assert_eq!(said[8], above("doc.coordinator."), "{role}");
        let refused = p.refused_reads(&unit);
        assert!(refused.is_empty(), "{role}: {refused:?}");
    }
}

/// The turn goes on after a search that no unit takes: it reads, and it answers.
#[tokio::test(start_paused = true)]
async fn a_search_that_no_unit_answers_gives_a_plain_reason_and_ends_nothing() {
    let (mut p, handler) = relay(deputy::ROLE);
    p.hub.answered_by(&[]);
    let asked = [
        json!({"send":{"kind":"req.forge.find",
            "body":{"words":"passkey","repos":["demo"]}}}),
        json!({"read":{"doc":"doc.state.task.demo.8"}}),
        json!({"send":{"kind":"evt.roles.question","about":{"ask":"c-1234abcd"},
            "body":{"type":"message","text":"I cannot search now.","unknown":true}}}),
    ];
    let said = replies(&mut p, &handler, &asked).await;
    let why = "no unit answers req.forge.find at present";
    assert_eq!(said[0], json!({"error":why}));
    assert_eq!(said[1], json!({"ok":{"missing":true}}));
    assert!(said[2]["ok"]["id"].is_string(), "{}", said[2]);
    assert_eq!(p.hub.stored().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_refusal_says_why_and_an_error_of_the_hub_says_nothing_of_it() {
    let (mut p, handler) = relay("architect");
    let send = |kind: &str, body: Value| json!({"send":{"kind":kind,"body":body}});
    let asked = [
        send("req.rules.set", json!({})),
        send("req.coordinator.again", json!({})),
        send("evt.roles.blocked", json!({"text":7})),
        json!({"read":{"doc":"doc.bridge.seat.control.desk"}}),
    ];
    let said = replies(&mut p, &handler, &asked).await;
    for (reply, why) in said.iter().zip([
        "an architect may not send req.rules.set",
        "an architect may not send req.coordinator.again",
        "the body breaks the contract evt.roles.blocked.v1",
        "doc.bridge.seat.control.desk is private",
    ]) {
        assert_eq!(*reply, json!({"error":why}));
    }
    assert!(p.hub.stored().is_empty() && p.hub.sent_calls().is_empty());
    // A bridge's own words are masked and cut to one line.
    let long = format!("token=abcdef0123456789\n{}", "é".repeat(1200));
    let reply = relay_reply(&json!({}), Err(anyhow::Error::msg(long)));
    let line = reply["error"].as_str().unwrap();
    assert!(line.starts_with("[redacted]\\né"), "{line}");
    assert!(line.len() <= 1024 && !line.contains('\n'), "{line}");
    // The hub's words are not given, whatever the bridge says of them.
    let hub = || kit::HubError::Invalid("private detail".into());
    for error in [
        anyhow::Error::from(hub()),
        anyhow::Error::from(hub()).context("with context"),
    ] {
        let reply = relay_reply(&json!({}), Err(error));
        assert_eq!(reply["error"], "the hub did not carry out the command");
    }
    let library = serde_json::from_str::<Value>("{").unwrap_err();
    let reply = relay_reply(&json!({}), Err(library.into()));
    assert_eq!(reply["error"], "command refused for this turn");
    // An event that nobody confirmed was no request: it has no `unknown`.
    let event = json!({"send":{"kind":"evt.roles.question"}});
    let reply = relay_reply(&event, Err(requests::Unknown("one".into()).into()));
    assert!(reply["error"].as_str().unwrap().contains("ID one"));
    assert!(reply.get("unknown").is_none());
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_has_ended_is_told_so() {
    let (mut p, handler) = bound_relay().await;
    let key = seat::document("worker.debug.demo.12");
    let live = handler.bus.hub.doc_get(&key).await.unwrap().unwrap();
    let mut moved = live.value;
    moved["turn"]["id"] = json!("20261219T120000Z-one-debug-demo-12-1");
    let hub = &handler.bus.hub;
    hub.doc_update(&key, moved, live.revision).await.unwrap();
    let send = json!({"send":{"kind":"evt.roles.blocked","body":{"text":"why"}}});
    let reply = replies(&mut p, &handler, &[send]).await;
    assert_eq!(reply[0], json!({"error":"turn ended"}));
}

/// The controller's requests to the units, with its seat and role on them.
#[tokio::test(start_paused = true)]
async fn a_controllers_request_leaves_with_its_seat_and_an_unanswered_one_is_unknown() {
    let (mut p, handler) = relay("controller");
    for (unit, kind) in [
        ("rules", "req.rules.set"),
        ("coordinator", "req.coordinator.again"),
    ] {
        let (examples, _) = p.contracts.examples(&format!("{kind}.v1")).unwrap();
        let example = examples
            .iter()
            .find(|e| e.value["env"]["role"] == "controller")
            .unwrap()
            .value
            .clone();
        let mut send = json!({"send":{"kind":kind,"body":example["body"]}});
        if example["env"]["about"].is_object() {
            send["send"]["about"] = example["env"]["about"].clone();
        }
        let service = p.connect(&p.identity(unit));
        let mut requests = service.requests(unit).await.unwrap();
        let answer = async {
            let d = requests.next().await.unwrap().unwrap();
            let m = d.message.clone().unwrap();
            assert_eq!((m.env.kind.as_str(), m.env.v), (kind, 1));
            assert_eq!(m.env.seat.as_deref(), Some("desk"));
            assert_eq!(m.env.role.as_deref(), Some("controller"));
            assert_eq!(m.body, example["body"]);
            let reply = Reply::refused("not now").body(&m.env.id);
            service.answer(&m, reply).await.unwrap();
            d.ack().await.unwrap();
            m.env.id
        };
        let asked = [send.clone()];
        let (reply, id) = tokio::join!(replies(&mut p, &handler, &asked), answer);
        let ok = json!({"id":id,"state":"refused","reason":"not now"});
        assert_eq!(reply[0], json!({"ok":ok}));
        // The unit takes it, and never answers.
        let silent = async {
            let m = requests.next().await.unwrap().unwrap().message.unwrap();
            p.clock.advance(chrono::Duration::seconds(61));
            m
        };
        let mut line = send.clone();
        line["token"] = json!("0");
        let (result, m) = tokio::join!(handler.handle(&line), silent);
        let reply = relay_reply(&send, result);
        assert_eq!(reply["unknown"], json!(m.env.id));
        assert!(reply["error"].as_str().unwrap().contains(&m.env.id));
        assert!(reply.get("ok").is_none());
    }
    let errors = p.check_published(&UnitToml::load(Path::new("unit.toml")).unwrap());
    assert!(errors.is_empty(), "{errors:?}");
}
