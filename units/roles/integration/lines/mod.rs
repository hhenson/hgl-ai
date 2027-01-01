//! hgl-ai#3433, hgl-ai#5110: the architect's turn for workers' lines for context layers,
//! with the bridge played.
use super::relay::{Held, Taken, answer, ended, error, read_doc, send};
use super::*;
use std::net::TcpListener;

/// The bridge gives a turn without a binding's number no `--prepared-v1`.
const ARGS: [&str; 3] = ["--request", "request", "--json"];
const TITLE: &str = "Add a line to the reviewer's layer";
const TEXT: &str = "Read the changed tests first. (REV-3)";
const PROPOSED: [&str; 5] = ["--title", TITLE, "--body", TEXT, "--json"];

impl Fixture {
    fn for_lines() -> Self {
        let f = Self::new();
        script(
            &f.root.join("bin/seat-claude"),
            r#"
if [ "$1" = where ]; then
    # As an adaptor does: a directory for the binding of the request.
    number=$(sed 's/.*"number":\([0-9]*\).*/\1/' "$3")
    session=sessions/control.architect.$number
    mkdir -p "$session"
    location/program "$@" | sed "s|sessions/impl-demo-12.2|$session|"
    exit
fi
[ "$HGL_AI_ROLE" = architect ] && [ "$HGL_AI_SEAT" = architect ]
[ -z "${HGL_AI_NOTE_ROUTES_READY:-}" ]
[ "$1" = run ] && [ "$6" = --binding ] && [ "$8" = --cwd ]
[ -z "$(ls -A "$9")" ]
cp "$7" actual-binding
cat >prompt
if [ -f before ]; then sh before; fi
exec run/program "$@"
"#,
        );
        // Never the settings of the user who runs these tests, which name a real forge.
        f.host_file("[roles]\n");
        f
    }

    /// The only directories that run `i` could write.
    fn grants(&self, i: usize) -> Vec<Value> {
        let cap = self.cap.runs();
        let args = cap[i]["args"].as_array().unwrap();
        let grants = args.windows(2).filter(|w| w[0] == "--writable");
        grants.map(|w| w[1].clone()).collect()
    }

    /// A repository of the forge that `clone_url` names, with `file` in two commits.
    pub fn layer(&self, repo: &str, file: &str, texts: [&str; 2]) -> [String; 2] {
        let work = self.root.join("layers").join(repo);
        fs::create_dir_all(work.join(file).parent().unwrap()).unwrap();
        self.git.run(&work, ["init", "-q", "-b", "main"]).unwrap();
        let commits = texts.map(|text| self.lands(repo, file, text));
        let url = format!("{}/layers/{{repo}}", self.root.display());
        self.host_file(&format!("[roles]\nclone_url = '{url}'\n"));
        commits
    }

    /// Land `file` with `text` on that repository's `main`.
    pub fn lands(&self, repo: &str, file: &str, text: &str) -> String {
        let work = self.root.join("layers").join(repo);
        fs::create_dir_all(work.join(file).parent().unwrap()).unwrap();
        fs::write(work.join(file), text).unwrap();
        self.git.run(&work, ["add", "."]).unwrap();
        self.git
            .run(&work, ["commit", "-q", "-m", "layer"])
            .unwrap();
        let head = self.git.run(&work, ["rev-parse", "HEAD"]).unwrap();
        head.trim().to_owned()
    }

    pub fn host_file(&self, text: &str) {
        let config = self.root.join("config/hgl-ai");
        fs::create_dir_all(&config).unwrap();
        fs::write(config.join("host.toml"), text).unwrap();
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

/// The request as the bridge writes it for the contract's example `name`: it stamps the
/// worker, and `about` names nothing.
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
    let env = req["notes"][0]["note"]["env"].as_object_mut().unwrap();
    env.remove("about");
    env.remove("seat");
    let role = if env["role"] == "reviewer" {
        "review"
    } else {
        "impl"
    };
    let worker = json!({"kind":"worker","role":role,"repo":"demo","issue":12});
    env.insert("seat_parts".into(), worker);
    req
}

/// One `note.distil` item with `seq`, `id`, and `body`.
fn note_of(seq: u64, id: &str, body: Value) -> Value {
    let mut item = distil("role")["notes"][0].clone();
    item["seq"] = json!(seq);
    item["note"]["env"]["id"] = json!(id);
    item["note"]["body"] = body;
    item
}

/// A turn request carrying `notes`.
fn batch(notes: Vec<Value>) -> Value {
    let mut req = distil("role");
    req["notes"] = json!(notes);
    req
}

/// Answer the turn's read of the rules.
pub fn rules(bridge: &TcpListener, context: &Value) {
    let taken = Taken::next(bridge);
    assert_eq!(taken.1["read"], json!({"doc":"doc.rules"}));
    let reply = json!({"ok":{"revision":7,"value":{"context":context}}});
    taken.answer(&reply.to_string());
}

/// Answer one `req.forge.find` page for open tasks of `marker` in `repo`.
fn find_page_reply(
    bridge: &TcpListener,
    repo: &str,
    marker: &str,
    after: Option<&str>,
    reply: &Value,
) {
    let taken = Taken::next(bridge);
    let send = &taken.1["send"];
    assert_eq!(send["kind"], "req.forge.find");
    let body = &send["body"];
    let mut contracts = Contracts::built().unwrap();
    let errors = contracts.check_value("req.forge.find.v1", body);
    assert!(errors.is_empty(), "{errors:?} {body}");
    let mut expected = json!({"words":format!("\"{marker}\""),"repos":[repo],"state":"open"});
    if let Some(cursor) = after {
        expected["after"] = json!(cursor);
    }
    assert_eq!(*body, expected);
    taken.answer(&reply.to_string());
}

fn find_reply(bridge: &TcpListener, repo: &str, marker: &str, reply: &Value) {
    find_page_reply(bridge, repo, marker, None, reply);
}

/// Answer one `doc.state.thread.<repo>.<number>` read with `body`.
fn thread_reply(bridge: &TcpListener, repo: &str, number: u64, title: &str, body: &str) {
    let taken = Taken::next(bridge);
    let doc = format!("doc.state.thread.{repo}.{number}");
    assert_eq!(taken.1["read"], json!({"doc": doc}));
    let reply = json!({"ok":{"revision":3,"value":{"repo":repo,"issue":number,
        "issue_text":{"title":title,"author":"bot","body":body}}}});
    taken.answer(&reply.to_string());
}

fn issues_page(issues: Value, next: Option<&str>) -> Value {
    let mut value = json!({"as_of":"20261219T100000Z","issues":issues});
    if let Some(next) = next {
        value["next"] = json!(next);
    }
    json!({"ok":{"id":"req-find","state":"done","value":value}})
}

fn issues_reply(issues: Value) -> Value {
    issues_page(issues, None)
}

fn find_none(bridge: &TcpListener, repo: &str, marker: &str) {
    find_reply(bridge, repo, marker, &issues_reply(json!([])));
}

/// The rules place no layer, and `project:demo` has no open task.
fn no_rules(bridge: &TcpListener) {
    rules(bridge, &json!({}));
    find_none(bridge, "demo", "Layer: project demo");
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
    let f = Fixture::for_lines();
    let place = json!({"layers":{"reviewer":{"repo":"wrapper","path":"roles/reviewer.md"}}});
    let r = f.distilled(
        &distil("role"),
        |bridge| {
            rules(bridge, &place);
            find_none(bridge, "wrapper", "Layer: role reviewer");
        },
        |held| {
            assert!(
                held.env
                    .contains("HGL_AI_TURN_LAYERS={\"role:reviewer\":\"wrapper\"}\n"),
                "{}",
                held.env
            );
            assert!(!held.env.contains("HGL_AI_TURN_REPO="), "{}", held.env);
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

            // The same command again — with or without --layer — is the exact same write.
            let explicit = [&PROPOSED[..4], &["--layer", "role:reviewer", "--json"]].concat();
            let mut first = Value::Null;
            for (created, args) in [(true, &PROPOSED[..]), (false, explicit.as_slice())] {
                let command = held.issue(args);
                let taken = held.taken();
                let sent = taken.1["send"].clone();
                let body = &sent["body"];
                let mut contracts = Contracts::built().unwrap();
                let errors = contracts.check_value("req.forge.write.v1", body);
                assert!(errors.is_empty(), "{errors:?} {body}");
                assert_eq!(sent["kind"], "req.forge.write");
                assert_eq!(
                    (&body["repo"], &body["title"]),
                    (
                        &json!("wrapper"),
                        &json!(format!("Layer of the role reviewer: {TITLE}"))
                    )
                );
                let text = body["body"].as_str().unwrap();
                let opening = "<!-- hgl-ai:layer-change -->\nProposed by the architect for the layer of the role";
                assert!(text.starts_with(opening), "{text}");
                assert!(
                    text.contains("\nLayer: role reviewer\n")
                        && text.contains("note-0311-7c1e")
                        && text.ends_with(TEXT),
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
                assert_eq!(ended(command, args), (0, made));
            }

            // A second, different proposal for the same layer is refused by the endpoint.
            let other = ["--title", "Another line", "--body", TEXT, "--json"];
            let (exit, result) = ended(held.issue(&other), &other);
            assert!(
                exit == 1 && result["error"].as_str().unwrap().contains("at most one"),
                "{result}"
            );
        },
    );
    assert_eq!(r["outcome"], "clean", "{r}");
    names_no_task(&f, &r, &["evt.roles.run"]);
    assert_eq!(r["run"]["session"], "claude-opus-5-5-[architect]");
    assert_eq!(
        read(f.root.join("actual-binding")),
        json!({"seat":{"kind":"control","name":"architect"},"number":115923})
    );
    let runs = f.run.runs();
    let args = runs[0]["args"].as_array().unwrap();
    assert!(args.windows(2).any(|w| w == ["--serves", "architect"]));
    assert!(!args.contains(&json!("--resume")));
    let cap = f.cap.runs();
    let args = cap[0]["args"].as_array().unwrap();
    assert!(args.windows(2).any(|w| w == ["--profile", "seat"]));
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
fn two_layers_in_one_repository_are_sorted_and_keyed_apart() {
    let f = Fixture::for_lines();
    f.layer("wrapper", "docs/core.md", ["Core, old.", "Core, new."]);
    f.lands("wrapper", "roles/architect.md", "Architect, new.");
    f.lands("wrapper", "roles/reviewer.md", "Reviewer, new.");
    f.layer("demo", "AGENTS.md", ["Project, old.", "Project, new."]);
    let context = json!({
        "core": {"repo":"wrapper","path":"docs/core.md"},
        "layers": {
            "architect": {"repo":"wrapper","path":"roles/architect.md"},
            "reviewer": {"repo":"wrapper","path":"roles/reviewer.md"}
        }
    });
    // Delivered out of layer order: reviewer, core, reviewer.
    let mut req = batch(vec![
        note_of(
            115900,
            "note-rev-1",
            json!({"layer":"role","role":"reviewer","lines":[{"line":"Rev line 1.","rests_on":"REV-1"}]}),
        ),
        note_of(
            115901,
            "note-core-1",
            json!({"layer":"core","lines":[{"line":"Core note.","rests_on":"CORE-1"}]}),
        ),
        note_of(
            115902,
            "note-rev-2",
            json!({"layer":"role","role":"reviewer","lines":[{"line":"Rev line 2.","rests_on":"REV-2"}]}),
        ),
    ]);
    // Do not pin the example's fake SHAs; read core and architect from wrapper's main.
    req.as_object_mut().unwrap().remove("layers");
    let r = f.distilled(
        &req,
        |bridge| {
            rules(bridge, &context);
            find_none(bridge, "wrapper", "Layer: core");
            find_none(bridge, "wrapper", "Layer: role reviewer");
        },
        |held| {
            // Missing --layer and unknown layer are refused.
            let (exit, res) = ended(held.issue(&PROPOSED), &PROPOSED);
            assert!(exit == 1 && res["error"].as_str().unwrap().contains("missing --layer"));
            let foreign = [
                "--layer",
                "project:demo",
                "--title",
                TITLE,
                "--body",
                TEXT,
                "--json",
            ];
            let (exit, res) = ended(held.issue(&foreign), &foreign);
            assert!(exit == 1 && res["error"].as_str().unwrap().contains("no note"));

            // Same title and body for core and role:reviewer produce two distinct writes in wrapper.
            let mut keys = Vec::new();
            for (layer, prefix, marker, notes) in [
                ("core", "Core layer: ", "Layer: core", &["note-core-1"][..]),
                (
                    "role:reviewer",
                    "Layer of the role reviewer: ",
                    "Layer: role reviewer",
                    &["note-rev-1", "note-rev-2"][..],
                ),
            ] {
                let args = ["--layer", layer, "--title", TITLE, "--body", TEXT, "--json"];
                let command = held.issue(&args);
                let taken = held.taken();
                let body = &taken.1["send"]["body"];
                assert_eq!(body["op"], "create_issue");
                assert_eq!(body["repo"], "wrapper");
                assert_eq!(body["title"], format!("{prefix}{TITLE}"));
                let text = body["body"].as_str().unwrap();
                assert!(text.contains(&format!("\n{marker}\n")), "{text}");
                for note in notes {
                    assert!(text.contains(note), "{note}: {text}");
                }
                if layer == "core" {
                    assert!(!text.contains("note-rev-1"), "{text}");
                } else {
                    assert!(!text.contains("note-core-1"), "{text}");
                }
                keys.push(body["key"].as_str().unwrap().to_owned());
                let made =
                    json!({"op":"create_issue","key":body["key"],"number":13,"created":true});
                taken.answer(&json!({"ok":{"id":"req-1","state":"done","value":made}}).to_string());
                assert_eq!(ended(command, &args), (0, made));
            }
            assert_ne!(keys[0], keys[1]);
        },
    );
    assert_eq!(r["outcome"], "clean", "{r}");
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    // Base order: core, architect, reviewer; notes sorted: core before reviewer.
    let order = [
        "Core, new.",
        "Architect, new.",
        "Reviewer, new.",
        "You are seat `architect`",
        "Layer `core`",
        "Core note.",
        "Layer `role:reviewer`",
        "Rev line 1.",
        "Rev line 2.",
    ];
    let at = order.map(|part| {
        prompt
            .find(part)
            .unwrap_or_else(|| panic!("{part}: {prompt}"))
    });
    assert!(at.is_sorted(), "{at:?} {prompt}");
    // Core was not loaded twice, and demo's project layer was not loaded.
    assert_eq!(prompt.matches("Core, new.").count(), 1, "{prompt}");
    assert!(!prompt.contains("Project, new."), "{prompt}");
}

#[test]
fn a_layer_without_a_place_beside_a_good_one_does_not_end_the_turn() {
    let f = Fixture::for_lines();
    let place = json!({"layers":{"reviewer":{"repo":"wrapper","path":"roles/reviewer.md"}}});
    let req = batch(vec![
        note_of(
            115900,
            "note-des-1",
            json!({"layer":"role","role":"designer","lines":[{"line":"Des line.","rests_on":"DES-1"}]}),
        ),
        note_of(
            115901,
            "note-rev-1",
            json!({"layer":"role","role":"reviewer","lines":[{"line":"Rev line.","rests_on":"REV-1"}]}),
        ),
    ]);
    let r = f.distilled(
        &req,
        |bridge| {
            rules(bridge, &place);
            find_none(bridge, "wrapper", "Layer: role reviewer");
        },
        |held| {
            let bad = [
                "--layer",
                "role:designer",
                "--title",
                TITLE,
                "--body",
                TEXT,
                "--json",
            ];
            let (exit, res) = ended(held.issue(&bad), &bad);
            assert!(exit == 1 && res["error"].as_str().unwrap().contains("no task"));
            // Missing --layer is still refused when 2 layers were named.
            let (exit, res) = ended(held.issue(&PROPOSED), &PROPOSED);
            assert!(exit == 1 && res["error"].as_str().unwrap().contains("missing --layer"));
            let good = [
                "--layer",
                "role:reviewer",
                "--title",
                TITLE,
                "--body",
                TEXT,
                "--json",
            ];
            let command = held.issue(&good);
            let taken = held.taken();
            let key = &taken.1["send"]["body"]["key"];
            let made = json!({"op":"create_issue","key":key,"number":17,"created":true});
            taken.answer(&json!({"ok":{"id":"req-1","state":"done","value":made}}).to_string());
            assert_eq!(ended(command, &good), (0, made));
        },
    );
    assert_eq!(r["outcome"], "clean", "{r}");
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("role:designer") && prompt.contains("context.layers.designer"));
    assert!(prompt.contains("Rev line."));

    // Unreadable rules beside a project note: the project layer still goes on.
    for name in ["held", "go"] {
        fs::remove_file(f.root.join(name)).unwrap();
    }
    let mixed = batch(vec![
        note_of(
            115910,
            "note-rev-2",
            json!({"layer":"role","role":"reviewer","lines":[{"line":"Rev line.","rests_on":"REV-2"}]}),
        ),
        note_of(
            115911,
            "note-proj-1",
            json!({"layer":"project","repo":"demo","lines":[{"line":"Proj line.","rests_on":"DEMO-1"}]}),
        ),
    ]);
    let r = f.distilled(
        &mixed,
        |bridge| {
            Taken::next(bridge).answer(&json!({"error":"hub away"}).to_string());
            find_none(bridge, "demo", "Layer: project demo");
        },
        |held| {
            let good = [
                "--layer",
                "project:demo",
                "--title",
                TITLE,
                "--body",
                TEXT,
                "--json",
            ];
            let command = held.issue(&good);
            let taken = held.taken();
            assert_eq!(taken.1["send"]["body"]["repo"], "demo");
            let key = &taken.1["send"]["body"]["key"];
            let made = json!({"op":"create_issue","key":key,"number":21,"created":true});
            taken.answer(&json!({"ok":{"id":"req-1","state":"done","value":made}}).to_string());
            assert_eq!(ended(command, &good), (0, made));
        },
    );
    assert_eq!(r["outcome"], "clean", "{r}");
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("role:reviewer") && prompt.contains("hub away"));
    assert!(prompt.contains("Proj line."));
}

#[test]
fn open_task_takes_a_comment_while_closed_and_quoted_issues_open_a_new_one() {
    let f = Fixture::for_lines();
    let place = json!({
        "core": {"repo":"wrapper","path":"docs/core.md"},
        "layers": {"reviewer":{"repo":"wrapper","path":"roles/reviewer.md"}}
    });
    // Two open tasks for reviewer across two search pages (not in topics: #80 on page 1,
    // #42 on page 2 -> lowest #42 takes the comment), and one open task for project:demo (#55,
    // already in topics).
    let mut req = batch(vec![
        note_of(
            115900,
            "note-proj-1",
            json!({"layer":"project","repo":"demo","lines":[{"line":"P1","rests_on":"D-1"}]}),
        ),
        note_of(
            115901,
            "note-rev-1",
            json!({"layer":"role","role":"reviewer","lines":[{"line":"R1","rests_on":"R-1"}]}),
        ),
    ]);
    req["topics"] = json!([{"kind":"topic","name":"architect","repo":"demo","issue":55}]);
    let open_demo = issues_reply(json!([{
        "repo": "demo",
        "issue": 55,
        "title": "Project layer of demo: Earlier",
        "state": "open",
        "updated_at": "20261219T100000Z",
        "hits": [{"hit": "Layer: project demo"}]
    }]));
    let rev_page_1 = issues_page(
        json!([{
            "repo": "wrapper",
            "issue": 80,
            "title": "Layer of the role reviewer: Newer",
            "state": "open",
            "updated_at": "20261219T100000Z",
            "hits": [{"hit": "Layer: role reviewer"}]
        }]),
        Some("cursor-page-2"),
    );
    let rev_page_2 = issues_reply(json!([{
        "repo": "wrapper",
        "issue": 42,
        "title": "Layer of the role reviewer: Older",
        "state": "open",
        "updated_at": "20261218T100000Z",
        "hits": [{"hit": "Layer: role reviewer"}]
    }]));
    let r = f.distilled(
        &req,
        |bridge| {
            rules(bridge, &place);
            find_reply(bridge, "demo", "Layer: project demo", &open_demo);
            thread_reply(
                bridge,
                "demo",
                55,
                "Project layer of demo: Earlier",
                "<!-- hgl-ai:layer-change -->\nIntro.\n\nLayer: project demo\n\nBody.",
            );
            find_reply(bridge, "wrapper", "Layer: role reviewer", &rev_page_1);
            find_page_reply(
                bridge,
                "wrapper",
                "Layer: role reviewer",
                Some("cursor-page-2"),
                &rev_page_2,
            );
            // Lowest candidate (#42) is checked first; #80 need not be read once #42 matches.
            thread_reply(
                bridge,
                "wrapper",
                42,
                "Layer of the role reviewer: Older",
                "<!-- hgl-ai:layer-change -->\nIntro.\n\nLayer: role reviewer\n\nBody.",
            );
        },
        |held| {
            // Comment on the lower-numbered open task (#42), twice with the same call.
            let rev_args = [
                "--layer",
                "role:reviewer",
                "--title",
                TITLE,
                "--body",
                TEXT,
                "--json",
            ];
            let mut first = Value::Null;
            for repeat in [false, true] {
                let command = held.issue(&rev_args);
                let taken = held.taken();
                let body = &taken.1["send"]["body"];
                let mut contracts = Contracts::built().unwrap();
                let errors = contracts.check_value("req.forge.write.v1", body);
                assert!(errors.is_empty(), "{errors:?} {body}");
                assert_eq!(body["op"], "post_comment");
                assert_eq!(
                    (&body["repo"], &body["number"]),
                    (&json!("wrapper"), &json!(42))
                );
                let text = body["body"].as_str().unwrap();
                assert!(text.contains("note-rev-1") && text.contains(TEXT), "{text}");
                if !repeat {
                    first = body.clone();
                }
                assert_eq!(*body, first);
                let expected = json!({"key":body["key"],"number":42,"commented":42});
                let reply = json!({"ok":{"id":"req-c","state":"done","value":{
                    "op":"post_comment","key":body["key"],"outcome":"posted",
                    "created_at":"2026-12-19T11:10:00Z"}}});
                taken.answer(&reply.to_string());
                assert_eq!(ended(command, &rev_args), (0, expected));
            }
            // Without --json prints the issue number and that it commented.
            let plain = &rev_args[..rev_args.len() - 1];
            let command = held.issue(plain);
            let taken = held.taken();
            let key = &taken.1["send"]["body"]["key"];
            let reply = json!({"ok":{"id":"req-c2","state":"done","value":{
                "op":"post_comment","key":key,"outcome":"posted",
                "created_at":"2026-12-19T11:10:00Z"}}});
            taken.answer(&reply.to_string());
            let out = command.wait_with_output().unwrap();
            assert!(out.status.success());
            let stdout = String::from_utf8(out.stdout).unwrap();
            assert!(stdout.starts_with("wrapper#42\n"), "{stdout}");

            // A second, different call for role:reviewer is refused.
            let diff = [
                "--layer",
                "role:reviewer",
                "--title",
                "Other",
                "--body",
                TEXT,
                "--json",
            ];
            let (exit, res) = ended(held.issue(&diff), &diff);
            assert!(exit == 1 && res["error"].as_str().unwrap().contains("at most one"));

            // A declined comment on demo#55 returns exit 1 with the reason.
            let demo_args = [
                "--layer",
                "project:demo",
                "--title",
                TITLE,
                "--body",
                TEXT,
                "--json",
            ];
            let command = held.issue(&demo_args);
            let taken = held.taken();
            let body = &taken.1["send"]["body"];
            assert_eq!(
                (&body["op"], &body["number"]),
                (&json!("post_comment"), &json!(55))
            );
            let declined = json!({"ok":{"id":"req-d","state":"done","value":{
                "op":"post_comment","key":body["key"],"outcome":"declined"}}});
            taken.answer(&declined.to_string());
            let (exit, res) = ended(command, &demo_args);
            assert!(
                exit == 1 && res["error"].as_str().unwrap().contains("demo#55"),
                "{res}"
            );
        },
    );
    assert_eq!(r["outcome"], "clean", "{r}");
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("Open task: wrapper#42"), "{prompt}");
    assert!(prompt.contains("Open task: demo#55"), "{prompt}");

    // Closed task, quoted line, comment hit, punctuation-split single line ("An example follows.
    // Layer: core"), and incomplete paginated search all open a new task.
    for name in ["held", "go"] {
        fs::remove_file(f.root.join(name)).unwrap();
    }
    let req2 = batch(vec![
        note_of(
            115920,
            "note-core-2",
            json!({"layer":"core","lines":[{"line":"C1","rests_on":"C-1"}]}),
        ),
        note_of(
            115921,
            "note-proj-2",
            json!({"layer":"project","repo":"demo","lines":[{"line":"P2","rests_on":"D-2"}]}),
        ),
    ]);
    let non_matching = issues_reply(json!([
        {
            "repo": "wrapper",
            "issue": 10,
            "title": "Core layer: Closed one",
            "state": "closed",
            "updated_at": "20261219T100000Z",
            "hits": [{"hit": "Layer: core"}]
        },
        {
            "repo": "wrapper",
            "issue": 11,
            "title": "Core layer: Quoted",
            "state": "open",
            "updated_at": "20261219T100000Z",
            "hits": [{"before": "> ", "hit": "Layer: core"}]
        },
        {
            "repo": "wrapper",
            "issue": 12,
            "title": "Core layer: In comment",
            "state": "open",
            "updated_at": "20261219T100000Z",
            "hits": [{"comment": 7, "hit": "Layer: core"}]
        },
        {
            "repo": "wrapper",
            "issue": 13,
            "title": "Core layer: Inline after period",
            "state": "open",
            "updated_at": "20261219T100000Z",
            "hits": [{"hit": "Layer: core"}]
        }
    ]));
    // Page 1 has a candidate #90 and a next cursor, but page 2 fails -> incomplete search is
    // Unknown (must not silently comment on #90).
    let demo_page_1 = issues_page(
        json!([{
            "repo": "demo",
            "issue": 90,
            "title": "Project layer of demo: Page 1",
            "state": "open",
            "updated_at": "20261219T100000Z",
            "hits": [{"hit": "Layer: project demo"}]
        }]),
        Some("cursor-demo-2"),
    );
    let r = f.distilled(
        &req2,
        |bridge| {
            rules(bridge, &place);
            find_reply(bridge, "wrapper", "Layer: core", &non_matching);
            thread_reply(
                bridge,
                "wrapper",
                13,
                "Core layer: Inline after period",
                "<!-- hgl-ai:layer-change -->\nAn example follows. Layer: core",
            );
            find_reply(bridge, "demo", "Layer: project demo", &demo_page_1);
            find_page_reply(
                bridge,
                "demo",
                "Layer: project demo",
                Some("cursor-demo-2"),
                &json!({"error":"the forge is away"}),
            );
        },
        |held| {
            for (layer, repo) in [("core", "wrapper"), ("project:demo", "demo")] {
                let args = ["--layer", layer, "--title", TITLE, "--body", TEXT, "--json"];
                let command = held.issue(&args);
                let taken = held.taken();
                let body = &taken.1["send"]["body"];
                assert_eq!(
                    (&body["op"], &body["repo"]),
                    (&json!("create_issue"), &json!(repo))
                );
                let made =
                    json!({"op":"create_issue","key":body["key"],"number":99,"created":true});
                taken.answer(&json!({"ok":{"id":"req-n","state":"done","value":made}}).to_string());
                assert_eq!(ended(command, &args), (0, made));
            }
        },
    );
    assert_eq!(r["outcome"], "clean", "{r}");
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(
        prompt.contains("No open task was found for this layer"),
        "{prompt}"
    );
    assert!(
        prompt.contains("could not be checked") && prompt.contains("the forge is away"),
        "{prompt}"
    );
}

#[test]
fn paginated_search_follows_advancing_cursors_and_accepts_markerless_layer_issue() {
    let f = Fixture::for_lines();
    let place = json!({"layers":{"reviewer":{"repo":"wrapper","path":"roles/reviewer.md"}}});
    let req = batch(vec![
        note_of(
            115930,
            "note-proj-p",
            json!({"layer":"project","repo":"demo","lines":[{"line":"P1","rests_on":"D-1"}]}),
        ),
        note_of(
            115931,
            "note-rev-p",
            json!({"layer":"role","role":"reviewer","lines":[{"line":"R1","rests_on":"R-1"}]}),
        ),
    ]);
    let demo_p1 = issues_page(
        json!([{
            "repo": "demo",
            "issue": 90,
            "title": "Project layer of demo: First",
            "state": "open",
            "updated_at": "20261219T100000Z",
            "hits": [{"hit": "Layer: project demo"}]
        }]),
        Some("cursor-a"),
    );
    let demo_p2 = issues_page(json!([]), Some("cursor-b"));
    let demo_p3 = issues_page(json!([]), Some("cursor-a"));
    let rev_p1 = issues_page(
        json!([{
            "repo": "wrapper",
            "issue": 42,
            "title": "Layer of the role reviewer: Existing",
            "state": "open",
            "updated_at": "20261219T100000Z",
            "hits": [{"hit": "Layer: role reviewer"}]
        }]),
        Some("cursor-2"),
    );
    let r = f.distilled(
        &req,
        |bridge| {
            rules(bridge, &place);
            // Project layer search cycles cursor-a -> cursor-b -> cursor-a: treated as unknown.
            find_reply(bridge, "demo", "Layer: project demo", &demo_p1);
            find_page_reply(
                bridge,
                "demo",
                "Layer: project demo",
                Some("cursor-a"),
                &demo_p2,
            );
            find_page_reply(
                bridge,
                "demo",
                "Layer: project demo",
                Some("cursor-b"),
                &demo_p3,
            );
            // Role layer search spans 22 valid advancing pages (page 1 has #42, pages 2-22 have
            // comment hits only) and #42's body has no HTML comment mark, only "Layer: role reviewer".
            find_reply(bridge, "wrapper", "Layer: role reviewer", &rev_p1);
            for page in 2..=22 {
                let after = format!("cursor-{page}");
                let next = (page < 22).then(|| format!("cursor-{}", page + 1));
                let comment_hit = issues_page(
                    json!([{
                        "repo": "wrapper",
                        "issue": 100 + page,
                        "title": "Layer of the role reviewer: Discussion",
                        "state": "open",
                        "updated_at": "20261218T100000Z",
                        "hits": [{"comment": page, "hit": "Layer: role reviewer"}]
                    }]),
                    next.as_deref(),
                );
                find_page_reply(
                    bridge,
                    "wrapper",
                    "Layer: role reviewer",
                    Some(&after),
                    &comment_hit,
                );
            }
            thread_reply(
                bridge,
                "wrapper",
                42,
                "Layer of the role reviewer: Existing",
                "Layer: role reviewer",
            );
        },
        |held| {
            // project:demo had a cyclic cursor -> unknown -> opens a new issue (not a comment on #90).
            let demo_args = [
                "--layer",
                "project:demo",
                "--title",
                TITLE,
                "--body",
                TEXT,
                "--json",
            ];
            let command = held.issue(&demo_args);
            let taken = held.taken();
            let body = &taken.1["send"]["body"];
            assert_eq!(
                (&body["op"], &body["repo"]),
                (&json!("create_issue"), &json!("demo"))
            );
            let made = json!({"op":"create_issue","key":body["key"],"number":91,"created":true});
            taken.answer(&json!({"ok":{"id":"req-d","state":"done","value":made}}).to_string());
            assert_eq!(ended(command, &demo_args), (0, made));

            // role:reviewer followed all 22 pages and matched #42 without MARKER -> comments on #42.
            let rev_args = [
                "--layer",
                "role:reviewer",
                "--title",
                TITLE,
                "--body",
                TEXT,
                "--json",
            ];
            let command = held.issue(&rev_args);
            let taken = held.taken();
            let body = &taken.1["send"]["body"];
            assert_eq!(
                (&body["op"], &body["repo"], &body["number"]),
                (&json!("post_comment"), &json!("wrapper"), &json!(42))
            );
            let expected = json!({"key":body["key"],"number":42,"commented":42});
            let reply = json!({"ok":{"id":"req-r","state":"done","value":{
                "op":"post_comment","key":body["key"],"outcome":"posted",
                "created_at":"2026-12-19T11:10:00Z"}}});
            taken.answer(&reply.to_string());
            assert_eq!(ended(command, &rev_args), (0, expected));
        },
    );
    assert_eq!(r["outcome"], "clean", "{r}");
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(
        prompt.contains("could not be checked") && prompt.contains("repeated a page"),
        "{prompt}"
    );
    assert!(prompt.contains("Open task: wrapper#42"), "{prompt}");
}

#[test]
fn fifty_notes_run_and_fifty_one_are_refused() {
    let f = Fixture::for_lines();
    let notes: Vec<_> = (0..50)
        .map(|i| {
            note_of(
                116000 + i,
                &format!("note-b-{i}"),
                json!({"layer":"project","repo":"demo","lines":[{"line":format!("Line {i}."),"rests_on":format!("demo#{i}")}]}),
            )
        })
        .collect();
    let fifty = batch(notes.clone());
    let r = f.distilled(&fifty, no_rules, |_| ());
    assert_eq!(r["outcome"], "clean", "{r}");
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("Line 0.") && prompt.contains("Line 49."));

    let mut fifty_one = notes;
    fifty_one.push(note_of(
        116050,
        "note-b-50",
        json!({"layer":"project","repo":"demo","lines":[{"line":"Line 50.","rests_on":"demo#50"}]}),
    ));
    let output = f.command(&batch(fifty_one)).output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(f.run.runs().len(), 1);
}

#[test]
fn a_project_s_lines_need_no_place_in_the_rules_and_the_turn_can_propose_nothing() {
    let f = Fixture::for_lines();
    let env = |held: Held| {
        assert!(
            held.env
                .contains("HGL_AI_TURN_LAYERS={\"project:demo\":\"demo\"}\n"),
            "{}",
            held.env
        )
    };
    let r = f.distilled(&distil("project"), no_rules, env);
    assert_eq!(r["outcome"], "clean", "{r}");
    names_no_task(&f, &r, &["evt.roles.run"]);
    // Without the forge's address in the host file the run goes on, and is told so.
    assert_eq!(r["layers"], json!({}));
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("The text of the project layer of demo is not at hand"));
}

#[test]
fn a_layer_record_uses_the_tree_address() {
    let f = Fixture::for_lines();
    let rev = f.layer(
        "wrapper",
        "roles/reviewer.md",
        ["Old rules.", "Current rules."],
    );
    let url = format!("{}/layers/{{repo}}", f.root.display());
    f.host_file(&format!("[tree]\nclone_url = '{url}'\n"));
    let context = json!({"layers":{"reviewer":{"repo":"wrapper","path":"roles/reviewer.md"}}});
    let mut opened = None;
    let r = f.distilled(
        &distil("role"),
        |bridge| {
            rules(bridge, &context);
            find_none(bridge, "wrapper", "Layer: role reviewer");
        },
        |held| {
            opened = Some(
                held.command(&["record"], &["wrapper", "roles/reviewer.md"])
                    .wait_with_output()
                    .unwrap(),
            );
        },
    );
    assert_eq!(r["outcome"], "clean", "{r}");
    let output = opened.expect("the architect ran");
    assert!(output.status.success(), "{output:?}");
    let record = String::from_utf8(output.stdout).unwrap();
    assert!(
        record.contains(&rev[1]) && record.contains("Current rules."),
        "{record}"
    );
}

#[test]
fn the_prompt_starts_with_the_layers_at_their_versions_and_the_open_topics() {
    let f = Fixture::for_lines();
    let core = f.layer("wrapper", "docs/core.md", ["Core, old.", "Core, new."]);
    let project = f.layer("demo", "AGENTS.md", ["Project, old.", "Project, new."]);
    let architect = f.layer(
        "arch",
        "architect.md",
        ["Architect, old.", "Architect, new."],
    );
    f.layer("rev", "reviewer.md", ["Reviewer, old.", "Reviewer, new."]);
    let context = json!({"core":{"repo":"wrapper","path":"docs/core.md"},"layers":{
        "architect":{"repo":"arch","path":"architect.md"},
        "reviewer":{"repo":"rev","path":"reviewer.md"}}});
    let mut req = distil("role");
    // The request pins core and project; project is not named by any note, so it is not loaded.
    req["layers"] = json!({"core":core[0],"project":project[0]});
    req["topics"] = json!([{"kind":"topic","name":"architect","repo":"demo","issue":2445}]);
    let r = f.distilled(
        &req,
        |bridge| {
            rules(bridge, &context);
            find_none(bridge, "rev", "Layer: role reviewer");
        },
        |_| (),
    );
    assert_eq!(r["outcome"], "clean", "{r}");
    names_no_task(&f, &r, &["evt.roles.run"]);
    assert_eq!(r["layers"], json!({"core":core[0],"role":architect[1]}));
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    let order = [
        "Core, old.",
        "Architect, new.",
        "Reviewer, new.",
        "\"issue\":2445",
        "You are seat `architect`",
        "Read the changed tests first.",
    ];
    let at = order.map(|part| {
        prompt
            .find(part)
            .unwrap_or_else(|| panic!("{part}: {prompt}"))
    });
    assert!(at.is_sorted(), "{at:?} {prompt}");
    assert!(
        !prompt.contains("Core, new.")
            && !prompt.contains("Project, old.")
            && !prompt.contains("Project, new.")
            && !prompt.contains("The text of the")
    );
}

#[test]
fn a_layer_that_is_too_large_is_named_and_left_out() {
    let f = Fixture::for_lines();
    let large = "Too long. ".repeat(110_000);
    let project = f.layer("demo", "AGENTS.md", ["Project.", &large]);
    let mut req = distil("project");
    // The example pins a commit that this repository does not have.
    req["layers"] = json!({"project":project[1]});
    let r = f.distilled(&req, no_rules, |_| ());
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(r["layers"], json!({}));
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    let why = "AGENTS.md has 1100000 bytes, over 1048576";
    assert!(prompt.contains(why), "{prompt}");
    assert!(!prompt.contains("Too long."));
}

#[test]
fn two_notes_after_each_other_have_separate_writable_directories() {
    let f = Fixture::for_lines();
    let mut req = distil("project");
    for (i, seq) in [115923, 115924].into_iter().enumerate() {
        req["notes"][0]["seq"] = json!(seq);
        let r = f.distilled(&req, no_rules, |_| ());
        assert_eq!(r["outcome"], "clean", "{r}");
        let session = format!("sessions/control.architect.{seq}");
        assert_eq!(f.grants(i), [json!(f.root.join(session))]);
        for name in ["held", "go"] {
            fs::remove_file(f.root.join(name)).unwrap();
        }
    }
}

#[test]
fn a_layer_without_a_place_or_a_turn_without_a_bridge_runs_no_model() {
    let f = Fixture::for_lines();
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

    // Two layers where neither has a place: still prep-failed with no model run.
    for name in ["held", "go"] {
        fs::remove_file(f.root.join(name)).unwrap();
    }
    let none_usable = batch(vec![
        note_of(
            115900,
            "note-a",
            json!({"layer":"core","lines":[{"line":"C","rests_on":"C-1"}]}),
        ),
        note_of(
            115901,
            "note-b",
            json!({"layer":"role","role":"reviewer","lines":[{"line":"R","rests_on":"R-1"}]}),
        ),
    ]);
    let r = f.distilled(
        &none_usable,
        |bridge| rules(bridge, &json!({})),
        |_| panic!("a run"),
    );
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    let why = r["why"].as_str().unwrap();
    assert!(
        why.contains("context.core") && why.contains("context.layers.reviewer"),
        "{why}"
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
    let f = Fixture::for_lines();
    f.run.answer("cannot-start.json").unwrap();
    let r = f.distilled(&distil("project"), no_rules, |_| ());
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["failure"]["ending"]["kind"], "start-failed");
    names_no_task(&f, &r, &[]);
}

#[test]
fn the_turn_sends_no_note_and_no_question() {
    let f = Fixture::for_lines();
    let r = f.distilled(&distil("project"), no_rules, |held| {
        let note = json!({"draft":{"kind":"blocked","body":"stuck"}});
        let why = error(held.ask(note));
        assert!(why.contains("sends no note"), "{why}");
    });
    assert_eq!(r["outcome"], "clean", "{r}");
    names_no_task(&f, &r, &["evt.roles.run"]);
}
