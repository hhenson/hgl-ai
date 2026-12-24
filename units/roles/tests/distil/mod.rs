//! hgl-ai#3433: the architect's turn for a worker's lines for a layer, with the bridge played.
use super::relay::{Held, Taken, answer, ended, error, read_doc, send};
use super::*;
use std::net::TcpListener;

/// The bridge gives a turn without a binding's number no `--prepared-v1`.
const ARGS: [&str; 3] = ["--request", "request", "--json"];
const SESSION: &str = "sessions/control.architect.1";
const TITLE: &str = "Add a line to the reviewer's layer";
const TEXT: &str = "Read the changed tests first. (REV-3)";
const PROPOSED: [&str; 5] = ["--title", TITLE, "--body", TEXT, "--json"];

impl Fixture {
    fn distiller() -> Self {
        let f = Self::new();
        script(
            &f.root.join("bin/seat-claude"),
            &format!(
                r#"
if [ "$1" = where ]; then
    mkdir -p {SESSION}
    location/program "$@" | sed "s|sessions/impl-demo-12.2|{SESSION}|"
    exit
fi
[ "$HGL_AI_ROLE" = architect ] && [ "$HGL_AI_SEAT" = architect ]
[ -z "${{HGL_AI_NOTE_ROUTES_READY:-}}" ]
[ "$1" = run ] && [ "$6" = --binding ] && [ "$8" = --cwd ]
[ -z "$(ls -A "$9")" ]
cp "$7" actual-binding
cat >prompt
if [ -f before ]; then sh before; fi
exec run/program "$@"
"#
            ),
        );
        f
    }

    fn distilled(
        &self,
        req: &Value,
        first: impl FnOnce(&TcpListener),
        test: impl FnOnce(Held),
    ) -> Value {
        self.while_held_with(req, &ARGS, first, test)
    }
}

/// The request as the bridge writes it for the contract's example `name`.
fn distil(name: &str) -> Value {
    let mut req = assign();
    for key in ["create", "thread"] {
        req.as_object_mut().unwrap().remove(key);
    }
    req["binding"].as_object_mut().unwrap().remove("number");
    req["turn_id"] = json!("20261219T111000Z-host-a-architect-1-1");
    req["role"] = json!("architect");
    req["seat"] = json!({"kind":"control","name":"architect"});
    req["target"] = json!({"kind":"inbox"});
    req["topics"] = json!([]);
    req["notes"][0]["note"] = contract(&format!("roles/note.distil.v1.examples/ok/{name}.json"));
    req
}

/// Answer the turn's read of the rules.
fn rules(bridge: &TcpListener, context: &Value) {
    let taken = Taken::next(bridge);
    assert_eq!(taken.1["read"], json!({"doc":"doc.rules"}));
    let reply = json!({"ok":{"revision":7,"value":{"context":context}}});
    taken.answer(&reply.to_string());
}

/// No tree, no round end, no handoff, and nothing that names a task.
fn names_no_task(f: &Fixture, r: &Value, kinds: &[&str]) {
    assert!(f.tree.runs().is_empty() && f.free.runs().is_empty());
    for key in ["round_end", "owed_end", "handoff"] {
        assert!(r.get(key).is_none(), "{key}: {r}");
    }
    let messages = r["messages"].as_array().unwrap();
    let sent: Vec<_> = messages
        .iter()
        .map(|m| m["kind"].as_str().unwrap())
        .collect();
    assert_eq!(sent, kinds, "{r}");
    for part in messages
        .iter()
        .map(|m| &m["body"])
        .chain([&r["record"], &r["failure"]])
    {
        assert!(
            part.get("task").is_none() && part.get("binding").is_none(),
            "{r}"
        );
    }
    assert!(messages.iter().all(|m| m.get("about").is_none()), "{r}");
    assert_eq!(r["record"]["can_write"], false);
}

#[test]
fn a_proposal_opens_one_task_in_the_layer_s_repository() {
    let f = Fixture::distiller();
    let place = json!({"layers":{"reviewer":{"repo":"wrapper","path":"roles/reviewer.md"}}});
    let r = f.distilled(
        &distil("role"),
        |bridge| rules(bridge, &place),
        |held| {
            assert!(
                held.env.contains("HGL_AI_TURN_REPO=wrapper\n"),
                "{}",
                held.env
            );
            // Refused here, so the bridge next takes the read below.
            let why = error(held.ask(send("req.forge.write")));
            assert!(why.contains("create_issue"), "{why}");
            let why = error(held.ask(send("req.rules.set")));
            assert!(why.contains("may not send req.rules.set"), "{why}");
            let labelled = [&PROPOSED[..4], &["--unit", "roles", "--json"]].concat();
            let (exit, result) = ended(held.issue(&labelled), &labelled);
            let why = result["error"].as_str().unwrap();
            assert!(exit == 1 && why.contains("--unit"), "{why}");
            let stream = held.ask(read_doc());
            held.taken().answer(r#"{"ok":{"missing":true}}"#);
            assert!(answer(stream).contains("missing"));

            // The same command again is the same write.
            let mut first = Value::Null;
            for created in [true, false] {
                let command = held.issue(&PROPOSED);
                let taken = held.taken();
                let sent = taken.1["send"].clone();
                let body = &sent["body"];
                let (_dir, mut contracts) = schemas();
                let errors = contracts.check_value("req.forge.write.v1", body);
                assert!(errors.is_empty(), "{errors:?} {body}");
                assert_eq!(sent["kind"], "req.forge.write");
                assert_eq!(
                    (&body["repo"], &body["title"]),
                    (&json!("wrapper"), &json!(TITLE))
                );
                let text = body["body"].as_str().unwrap();
                assert!(text.starts_with("Proposed by the architect for the layer of the role"));
                assert!(
                    text.contains("note-0311-7c1e") && text.ends_with(TEXT),
                    "{text}"
                );
                if created {
                    first = sent.clone();
                }
                assert_eq!(sent, first);
                let made =
                    json!({"op":"create_issue","key":body["key"],"number":13,"created":created});
                let reply = json!({"ok":{"id":"req-1","state":"done","value":made}});
                taken.answer(&reply.to_string());
                assert_eq!(ended(command, &PROPOSED), (0, made));
            }
        },
    );
    assert_eq!(r["outcome"], "clean", "{r}");
    names_no_task(&f, &r, &["evt.roles.run"]);
    assert_eq!(r["run"]["session"], "claude-opus-5-5-[architect]");
    assert_eq!(
        read(f.root.join("actual-binding")),
        json!({"seat":{"kind":"control","name":"architect"},"number":1})
    );
    let runs = f.run.runs();
    let args = runs[0]["args"].as_array().unwrap();
    assert!(args.windows(2).any(|w| w == ["--serves", "architect"]));
    assert!(!args.contains(&json!("--resume")));
    let cap = f.cap.runs();
    let args = cap[0]["args"].as_array().unwrap();
    assert!(args.windows(2).any(|w| w == ["--profile", "seat"]));
    let grants = args.windows(2).filter(|w| w[0] == "--writable");
    let grants: Vec<_> = grants.map(|w| w[1].clone()).collect();
    assert_eq!(grants, vec![json!(f.root.join(SESSION))]);
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    for part in [
        "Read the changed tests first.",
        "REV-3",
        "`roles/reviewer.md` in wrapper",
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
}

#[test]
fn a_project_s_lines_need_no_rules_and_the_turn_can_propose_nothing() {
    let f = Fixture::distiller();
    let env = |held: Held| assert!(held.env.contains("HGL_AI_TURN_REPO=demo\n"), "{}", held.env);
    let r = f.distilled(&distil("project"), |_| (), env);
    assert_eq!(r["outcome"], "clean", "{r}");
    names_no_task(&f, &r, &["evt.roles.run"]);
}

#[test]
fn a_layer_without_a_place_or_a_turn_without_a_bridge_runs_no_model() {
    let f = Fixture::distiller();
    let r = f.distilled(
        &distil("role"),
        |bridge| rules(bridge, &json!({})),
        |_| panic!("a run"),
    );
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    assert!(
        r["why"]
            .as_str()
            .unwrap()
            .contains("context.layers.reviewer")
    );
    names_no_task(&f, &r, &[]);

    let r = f.turn(&distil("project"));
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    assert!(r["why"].as_str().unwrap().contains("no bridge"));
    names_no_task(&f, &r, &[]);
    assert!(f.cap.runs().is_empty() && f.run.runs().is_empty());
}

#[test]
fn a_run_that_cannot_start_fails_the_turn_without_a_task() {
    let f = Fixture::distiller();
    f.run.answer("cannot-start.json").unwrap();
    let r = f.distilled(&distil("project"), |_| (), |_| ());
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["failure"]["ending"]["kind"], "start-failed");
    names_no_task(&f, &r, &[]);
}

#[test]
fn the_turn_sends_no_note_and_no_question() {
    let f = Fixture::distiller();
    let r = f.distilled(
        &distil("project"),
        |_| (),
        |held| {
            let note = json!({"draft":{"kind":"blocked","body":"stuck"}});
            let why = error(held.ask(note));
            assert!(why.contains("sends no note"), "{why}");
        },
    );
    assert_eq!(r["outcome"], "clean", "{r}");
    names_no_task(&f, &r, &["evt.roles.run"]);
}
