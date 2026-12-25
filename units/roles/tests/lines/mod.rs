//! hgl-ai#3433: the architect's turn for a worker's lines for a layer, with the bridge played.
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

/// Answer the turn's read of the rules.
pub fn rules(bridge: &TcpListener, context: &Value) {
    let taken = Taken::next(bridge);
    assert_eq!(taken.1["read"], json!({"doc":"doc.rules"}));
    let reply = json!({"ok":{"revision":7,"value":{"context":context}}});
    taken.answer(&reply.to_string());
}

/// The rules place no layer.
fn no_rules(bridge: &TcpListener) {
    rules(bridge, &json!({}));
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
                let opening = "<!-- hgl-ai:layer-change -->\nProposed by the architect for the layer of the role";
                assert!(text.starts_with(opening), "{text}");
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
fn a_project_s_lines_need_no_place_in_the_rules_and_the_turn_can_propose_nothing() {
    let f = Fixture::for_lines();
    let env = |held: Held| assert!(held.env.contains("HGL_AI_TURN_REPO=demo\n"), "{}", held.env);
    let r = f.distilled(&distil("project"), no_rules, env);
    assert_eq!(r["outcome"], "clean", "{r}");
    names_no_task(&f, &r, &["evt.roles.run"]);
    // Without the forge's address in the host file the run goes on, and is told so.
    assert_eq!(r["layers"], json!({}));
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("The text of the project layer is not at hand"));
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
    // The request pins two. The third is read at the tip of main, as is the note's own.
    req["layers"] = json!({"core":core[0],"project":project[0]});
    req["topics"] = json!([{"kind":"topic","name":"architect","repo":"demo","issue":2445}]);
    let r = f.distilled(&req, |bridge| rules(bridge, &context), |_| ());
    assert_eq!(r["outcome"], "clean", "{r}");
    names_no_task(&f, &r, &["evt.roles.run"]);
    assert_eq!(
        r["layers"],
        json!({"core":core[0],"project":project[0],"role":architect[1]})
    );
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    let order = [
        "Core, old.",
        "Project, old.",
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
    assert!(!prompt.contains("Core, new.") && !prompt.contains("The text of the"));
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
