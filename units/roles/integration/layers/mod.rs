//! hgl-ai#5108: every session that runs a model starts with the context layers, and one that
//! goes on is told what changed. The bridge is played, and the forge is a directory.
use super::busy::again;
use super::lines::rules;
use super::prepared::{ARGS, accept, serve};
use super::relay::Taken;
use super::triage::PLAIN;
use super::*;
use std::net::TcpListener;

/// Longer than a change of one of its lines.
fn long(line: &str) -> String {
    let more: String = (0..40).map(|n| format!("Core line {n}.\n")).collect();
    format!("{line}\n{more}")
}

/// The places of the core and of the layer of `role`, both in one repository.
fn places(role: &str) -> Value {
    json!({"core":{"repo":"wrapper","path":"core.md"},
        "layers":{role:{"repo":"wrapper","path":"role.md"}}})
}

impl Fixture {
    /// The three layers on the forge, and the tips of the wrapper and the project.
    fn layered(&self) -> [String; 2] {
        self.layer("wrapper", "core.md", ["Core, older.", &long("Core, old.")]);
        let [_, wrapper] = self.layer("wrapper", "role.md", ["Role, older.", "Role, old."]);
        let [_, project] = self.layer("demo", "AGENTS.md", ["Project, older.", "Project, old."]);
        // For triage, which reads the host's clone too.
        let root = self.root.display();
        self.host_file(&format!(
            "[tree]\nwork_root = '{root}'\n[roles]\nclone_url = '{root}/layers/{{repo}}'\n"
        ));
        [wrapper, project]
    }

    /// Run `req`, where `first` answers what the turn asks before its run.
    fn run_told(
        &self,
        req: &Value,
        args: &[&str],
        first: impl FnOnce(&TcpListener),
    ) -> (Value, String) {
        let r = self.while_held_with(req, args, first, |_| ());
        assert_eq!(r["outcome"], "clean", "{r}");
        for name in ["held", "go"] {
            fs::remove_file(self.root.join(name)).unwrap();
        }
        (r, self.text("prompt"))
    }

    /// The same for a bound turn, with the rules' `context`.
    fn placed(&self, req: &Value, context: &Value) -> (Value, String) {
        self.run_told(req, &ARGS, |bridge| {
            rules(bridge, context);
            assert!(serve(bridge, accept).is_some());
        })
    }

    /// Note each git command from here on.
    fn watch_git(&self) {
        let log = self.root.join("gits");
        fs::write(&log, "").unwrap();
        script(
            &self.root.join("bin/git"),
            &format!(
                "echo \"$*\" >>'{}'\nPATH=${{PATH#*:}} exec git \"$@\"",
                log.display()
            ),
        );
    }

    /// How often `verb` asked the forge for `repo` since [`Fixture::watch_git`].
    fn lookups(&self, verb: &str, repo: &str) -> usize {
        let at = format!("/layers/{repo} ");
        let text = self.text("gits");
        let asked = |l: &&str| l.starts_with(verb) && l.contains(&at);
        text.lines().filter(asked).count()
    }
}

/// The parts of `prompt` in this order, the first at its start.
fn ordered(prompt: &str, parts: &[&str]) {
    let at = parts.iter().map(|part| {
        let at = prompt.find(part);
        at.unwrap_or_else(|| panic!("{part}: {prompt}"))
    });
    let at: Vec<_> = at.collect();
    assert!(at[0] == 0 && at.is_sorted(), "{at:?} {prompt}");
}

const HEAD: &str = "Context: the core layer, `core.md` in wrapper, blob ";

const WAYS: &str = "The owner's ways of working, at revision 42";

/// A new session of `role` has the three layers before all else, and then the owner's ways
/// where the role writes to the owner.
fn starts(f: &Fixture, role: &str, mut req: Value) {
    let [wrapper, project] = f.layered();
    req.as_object_mut().unwrap().remove("layers");
    let mut given = contract("roles/cmd.roles.turn.v3.examples/ok/ways-first-in-session.json");
    req["ways"] = given["request"]["ways"].take();
    let context = places(role);
    let (r, prompt) = if role == "triage" {
        f.run_told(&req, &PLAIN, |bridge| {
            rules(bridge, &context);
            super::triage::answer_prepass(bridge);
        })
    } else {
        f.placed(&req, &context)
    };
    let mut parts = vec![HEAD, "Core, old.", "Project, old.", "Role, old."];
    if matches!(role, "reviewer" | "triage") {
        assert!(!prompt.contains(WAYS), "{prompt}");
    } else {
        parts.push(WAYS);
    }
    parts.push("You are seat");
    ordered(&prompt, &parts);
    let all = json!({"core":wrapper,"project":project,"role":wrapper});
    assert_eq!(r["layers"], all, "{role}");
    // The commits stay in the result.
    assert!(
        !prompt.contains(&wrapper) && !prompt.contains(&project),
        "{prompt}"
    );
}

#[test]
fn a_worker_s_session_starts_with_the_three_layers() {
    starts(&Fixture::implementor(), "implementor", assign());
    let f = Fixture::reviewer();
    starts(&f, "reviewer", f.review("review", "clean"));
}

#[test]
fn reviewer_skills_follow_main_even_with_a_pinned_project_and_another_branch_checked_out() {
    let f = Fixture::reviewer();
    let [_, project] = f.layered();
    let skill = "---\ndescription: Review it\nmetadata:\n  roles: [reviewer]\n---\nPrivate body";
    f.lands("demo", ".agents/skills/landed/SKILL.md", skill);
    let work = f.root.join("layers/demo");
    f.git.run(&work, ["checkout", "-qb", "task"]).unwrap();
    f.lands("demo", ".agents/skills/branch-only/SKILL.md", skill);
    let mut req = f.review("review", "clean");
    req["layers"] = json!({"project":project});
    let mut context = places("reviewer");
    context["skills"] = json!({"workers":["{task}"]});
    let (_, prompt) = f.placed(&req, &context);
    ordered(
        &prompt,
        &[
            HEAD,
            "Role, old.",
            "hgl-ai record demo .agents/skills/landed/SKILL.md",
            "You are seat",
        ],
    );
    assert!(!prompt.contains("branch-only") && !prompt.contains("Private body"));
}

#[test]
fn a_control_seat_s_session_on_a_topic_starts_with_the_three_layers() {
    let f = Fixture::architect();
    starts(&f, "architect", f.signoff());
    let f = Fixture::designer();
    starts(&f, "designer", f.read());
    let f = Fixture::controller();
    starts(&f, "controller", f.escalation("review-route"));
}

#[test]
fn a_triage_pass_starts_with_the_layers_of_its_repository() {
    let f = Fixture::triage();
    starts(&f, "triage", f.pass("daily"));
}

/// Run the closing turn `req`, whose rules place the core's and the architect's layer.
fn closes(f: &Fixture, req: &Value) -> (Value, String) {
    f.run_told(req, &ARGS, |bridge| {
        let context = places("architect");
        for (doc, value) in [
            ("doc.rules.rules", json!({ "context": context })),
            (
                "doc.state.thread.demo.12",
                json!({"repo":"demo","issue":12,"issue_text":{"title":"Fix drain","body":"Fix it."}}),
            ),
        ] {
            let taken = Taken::next(bridge);
            assert_eq!(taken.1["read"]["doc"], doc);
            taken.answer(&json!({"ok":{"revision":7,"value":value}}).to_string());
        }
        assert!(serve(bridge, accept).is_some());
    })
}

#[test]
fn a_closing_turn_has_the_layer_that_it_proposes_a_change_to() {
    let f = Fixture::distiller(r#"{"lines":[]}"#);
    let [wrapper, project] = f.layered();
    let mut req = distil::landed();
    req.as_object_mut().unwrap().remove("layers");
    let (r, prompt) = closes(&f, &req);
    ordered(
        &prompt,
        &[
            HEAD,
            "Project, old.",
            "Role, old.",
            "You are seat",
            "was given the text of the layer",
        ],
    );
    let all = json!({"core":wrapper,"project":project,"role":wrapper});
    assert_eq!(r["layers"], all);

    // An earlier copy is not the text as it is now, where the forge is away.
    req["turn_id"] = json!("20261219T110000Z-host-a-architect-demo-12-1-3");
    req["notes"][0]["note"]["env"]["id"] = json!("note-landed-again");
    req["topic"]["session"] = r["run"]["session"].clone();
    req["layers"] = all;
    // A saved session has the thread already.
    req.as_object_mut().unwrap().remove("thread");
    fs::rename(f.root.join("layers/wrapper"), f.root.join("away")).unwrap();
    let (r, prompt) = closes(&f, &req);
    ordered(
        &prompt,
        &[
            "Whether the core layer changed is not known",
            "Whether the layer of the role architect changed is not known",
            "You are seat",
            "does not have the current text of the layer",
        ],
    );
    assert_eq!(r["layers"], json!({ "project": project }));
}

#[test]
fn a_landing_that_leaves_the_layers_alone_changes_no_byte_of_them() {
    let f = Fixture::implementor();
    f.layered();
    let mut req = assign();
    req.as_object_mut().unwrap().remove("layers");
    let context = places("implementor");
    let base = |prompt: &str| prompt.split_once("You are seat").unwrap().0.to_owned();
    f.watch_git();
    let (first, before) = f.placed(&req, &context);
    // One look at each repository, though the wrapper has two of the layers.
    for repo in ["wrapper", "demo"] {
        assert_eq!(
            (f.lookups("fetch", repo), f.lookups("ls-remote", repo)),
            (1, 0)
        );
    }
    for repo in ["wrapper", "demo"] {
        f.lands(repo, "other", "Not a layer.");
    }
    req["turn_id"] = json!("20261219T110000Z-host-a-impl-demo-12-1-2");
    let (second, after) = f.placed(&req, &context);
    assert_eq!(base(&before), base(&after));
    assert!(base(&before).contains("Role, old."));
    for key in ["core", "project", "role"] {
        assert_ne!(first["layers"][key], second["layers"][key], "{key}");
    }
}

/// An implementor's turn, the `turn`th, whose rules have `figures` as `roles`. Gives its prompt
/// and the environment of its run.
fn figured(f: &Fixture, turn: usize, figures: &Value) -> (String, String) {
    let mut req = assign();
    req["turn_id"] = json!(format!(
        "20261219T1{turn}0000Z-host-a-impl-demo-12-1-{turn}"
    ));
    let (_, prompt) = f.run_told(&req, &ARGS, |bridge| {
        let taken = Taken::next(bridge);
        assert_eq!(taken.1["read"], json!({"doc":"doc.rules"}));
        let value = json!({"context":{},"roles":figures});
        taken.answer(&json!({"ok":{"revision":turn,"value":value}}).to_string());
        assert!(serve(bridge, accept).is_some());
    });
    (prompt, f.text("run-env"))
}

#[test]
fn an_author_s_next_turn_takes_the_rules_figures_of_its_host() {
    let f = Fixture::implementor();
    let both = json!({"cargo_build_jobs":{"host-a":1,"host-b":8},"rust_test_threads":{"host-a":3}});
    let one = json!({"cargo_build_jobs":{"host-a":6}});
    for (turn, figures, jobs, threads) in [(2, both, 1, 3), (3, one, 6, 4)] {
        let (_, env) = figured(&f, turn, &figures);
        for (key, count) in [("CARGO_BUILD_JOBS", jobs), ("RUST_TEST_THREADS", threads)] {
            let line = format!("{key}={count}");
            assert!(env.lines().any(|l| l == line), "{line}: {env}");
        }
    }
}

#[test]
fn an_author_s_next_turn_goes_by_the_rule_on_its_compiler() {
    let f = Fixture::implementor();
    for (turn, on) in [(2, false), (3, true)] {
        let figures = json!({"author_cargo":{"host-a":{"demo":on},"host-b":{"demo":!on}}});
        let (prompt, env) = figured(&f, turn, &figures);
        assert_eq!(env.contains("CARGO_HOME="), on, "{env}");
        assert_eq!(prompt.contains("Run Cargo here"), on, "{prompt}");
    }
}

/// The next turn of the session whose last result is `r`.
fn goes_on(mut req: Value, r: &Value, turn: usize) -> Value {
    req["turn_id"] = json!(format!(
        "20261219T1{turn}0000Z-host-a-impl-demo-12-1-{turn}"
    ));
    req["binding"]["session"] = json!("continued");
    req["layers"] = r["layers"].clone();
    req
}

/// The first turn of a session, and its result.
fn begins(f: &Fixture, context: &Value) -> (Value, Value) {
    let mut req = assign();
    req.as_object_mut().unwrap().remove("layers");
    let (r, _) = f.placed(&req, context);
    (req, r)
}

#[test]
fn a_session_that_goes_on_is_told_what_changed_and_nothing_else() {
    let f = Fixture::implementor();
    let [wrapper, project] = f.layered();
    let context = places("implementor");
    // The role's layer had no place when the session began.
    let (req, r) = begins(&f, &json!({"core":context["core"]}));
    assert_eq!(r["layers"], json!({"core":wrapper,"project":project}));
    f.lands("wrapper", "core.md", &long("Core, new."));
    let project = f.lands("demo", "other", "Not a layer.");
    let wrapper = f.lands("wrapper", "other", "Not a layer.");
    let (r, prompt) = f.placed(&goes_on(req.clone(), &r, 2), &context);
    ordered(
        &prompt,
        &[
            "Context: the core layer",
            "-Core, old.\n+Core, new.\n",
            "Role, old.",
            "You are seat",
        ],
    );
    assert!(
        !prompt.contains("Core line 39.") && !prompt.contains("project layer"),
        "{prompt}"
    );
    let now = json!({"core":wrapper,"project":project,"role":wrapper});
    assert_eq!(r["layers"], now);

    // Nothing landed since, so nothing is fetched and nothing is said.
    f.watch_git();
    let (r, prompt) = f.placed(&goes_on(req.clone(), &r, 3), &context);
    assert!(prompt.starts_with("You are seat"), "{prompt}");
    assert_eq!(r["layers"], now);
    for repo in ["wrapper", "demo"] {
        assert_eq!(
            (f.lookups("fetch", repo), f.lookups("ls-remote", repo)),
            (0, 1)
        );
    }

    // The new text is shorter than its change.
    let wrapper = f.lands("wrapper", "role.md", "Role, new.");
    let (r, prompt) = f.placed(&goes_on(req, &r, 4), &context);
    ordered(&prompt, &["Context: ", "takes the place of", "Role, new."]);
    assert!(!prompt.contains("Role, old."), "{prompt}");
    let now = json!({"core":wrapper,"project":project,"role":wrapper});
    assert_eq!(r["layers"], now);
}

#[test]
fn a_layer_that_could_not_be_read_comes_whole_in_the_next_turn() {
    let f = Fixture::implementor();
    let [wrapper, project] = f.layered();
    let context = places("implementor");
    let (req, r) = begins(&f, &context);
    let (demo, away) = (f.root.join("layers/demo"), f.root.join("away"));
    fs::rename(&demo, &away).unwrap();
    let (r, prompt) = f.placed(&goes_on(req.clone(), &r, 2), &context);
    assert!(
        prompt.starts_with("Whether the project layer changed is not known"),
        "{prompt}"
    );
    assert_eq!(r["layers"], json!({"core":wrapper,"role":wrapper}));

    fs::rename(&away, &demo).unwrap();
    let (r, prompt) = f.placed(&goes_on(req, &r, 3), &context);
    ordered(
        &prompt,
        &[
            "Context: the project layer",
            "Project, old.",
            "You are seat",
        ],
    );
    assert!(!prompt.contains("Role, old."), "{prompt}");
    let all = json!({"core":wrapper,"project":project,"role":wrapper});
    assert_eq!(r["layers"], all);
}

#[test]
fn a_layer_that_the_rules_moved_comes_whole_though_nothing_landed() {
    let f = Fixture::implementor();
    f.layered();
    let wrapper = f.lands("wrapper", "moved.md", "Role, moved.");
    let mut context = places("implementor");
    let (req, r) = begins(&f, &context);
    context["layers"]["implementor"]["path"] = json!("moved.md");
    let (r, prompt) = f.placed(&goes_on(req.clone(), &r, 2), &context);
    ordered(
        &prompt,
        &[
            "Context: the layer of the role implementor, `moved.md`",
            "Role, moved.",
            "You are seat",
        ],
    );
    assert!(!prompt.contains("Core, old."), "{prompt}");
    assert_eq!(r["layers"]["role"], wrapper);
    let (r, prompt) = f.placed(&goes_on(req.clone(), &r, 3), &context);
    assert!(prompt.starts_with("You are seat"), "{prompt}");

    // Where the session had its layers from is lost, so each comes whole.
    let state = f.root.join("state/hgl-ai/roles/expiring");
    let mut lost = 0;
    for entry in fs::read_dir(state).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name().to_str().unwrap().starts_with("layers-") {
            fs::remove_file(entry.path()).unwrap();
            lost += 1;
        }
    }
    assert_eq!(lost, 1);
    let (_, prompt) = f.placed(&goes_on(req, &r, 4), &context);
    ordered(
        &prompt,
        &[
            HEAD,
            "Core, old.",
            "Project, old.",
            "Role, moved.",
            "You are seat",
        ],
    );
}

#[test]
fn a_version_that_the_forge_has_no_more_gives_the_whole_text() {
    let f = Fixture::implementor();
    f.layered();
    let (req, r) = begins(&f, &json!({}));
    fs::remove_dir_all(f.root.join("layers/demo")).unwrap();
    let texts = ["Project, other.", "Project, new."];
    let [_, project] = f.layer("demo", "AGENTS.md", texts);
    let (r, prompt) = f.placed(&goes_on(req, &r, 2), &json!({}));
    ordered(
        &prompt,
        &[
            "Context: the project layer",
            "Project, new.",
            "You are seat",
        ],
    );
    assert_eq!(r["layers"], json!({ "project": project }));
}

#[test]
fn a_resumed_session_without_versions_gets_skills_but_no_layers() {
    let f = Fixture::implementor();
    f.layered();
    f.lands(
        "demo",
        ".agents/skills/check/SKILL.md",
        "---\ndescription: Check changes\nmetadata:\n  roles: [implementor]\n---\nSkill body",
    );
    let mut req = assign();
    req["binding"]["session"] = json!("continued");
    req.as_object_mut().unwrap().remove("layers");
    let mut context = places("implementor");
    context["skills"] = json!({"workers":["{task}"]});
    let (r, prompt) = f.placed(&req, &context);
    ordered(
        &prompt,
        &[
            "Skills for your role",
            "hgl-ai record demo .agents/skills/check/SKILL.md",
            "You are seat",
        ],
    );
    assert!(
        !prompt.contains("Context:") && !prompt.contains("Skill body"),
        "{prompt}"
    );
    assert!(r.get("layers").is_none(), "{r}");
}

fn denied(read: Taken) {
    assert_eq!(read.1["read"], json!({"doc":"doc.rules"}));
    read.answer(&json!({"error":"denied"}).to_string());
}

fn readable(read: Taken) {
    assert_eq!(read.1["read"], json!({"doc":"doc.rules"}));
    read.answer(&json!({"ok":{"revision":7,"value":{"context":{}}}}).to_string());
}

impl Fixture {
    /// Run `req`, whose rules cannot be read at its start. `last` answers the read at its end.
    fn gap(&self, req: &Value, last: fn(Taken)) -> (Value, String) {
        let r = self.while_held_with(
            req,
            &ARGS,
            |bridge| {
                denied(Taken::next(bridge));
                assert!(serve(bridge, accept).is_some());
            },
            |held| {
                std::thread::spawn(move || last(held.taken()));
            },
        );
        for name in ["held", "go"] {
            fs::remove_file(self.root.join(name)).unwrap();
        }
        (r, self.text("prompt"))
    }
}

/// hgl-ai#7933: the turn is clean, its work is pushed, and the journal keeps its Ready.
fn unsent(f: &Fixture, r: &Value) {
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(r.get("failure").is_none(), "{r}");
    let why = "Cannot check review size for Ready: the rules were not read: denied";
    assert_eq!(r["why"], why, "{r}");
    assert_eq!(r["record"]["error"], why, "{r}");
    assert_eq!(r["record"]["phase"], "ended", "{r}");
    assert_eq!(r["round_end"]["pushed"], true, "{r}");
    assert_eq!(r["round_end"]["head"], f.head(), "{r}");
    assert!(find(r, "req.builder.run").is_none(), "{r}");
    assert!(f.journal_has("unsent"));
    assert_eq!(f.run.runs().len(), 1);
}

#[test]
fn a_worker_whose_rules_cannot_be_read_still_runs() {
    let f = Fixture::implementor();
    let [_, project] = f.layered();
    let mut req = assign();
    req.as_object_mut().unwrap().remove("layers");
    let (r, prompt) = f.gap(&req, denied);
    ordered(
        &prompt,
        &[
            "The layers of the core and of your role are not at hand",
            "denied",
            "Project, old.",
            "You are seat",
        ],
    );
    assert_eq!(r["layers"], json!({ "project": project }));
    unsent(&f, &r);

    // The same order again, still without the rules: no model runs, and the Ready stays.
    let r = f.while_held_with(
        &again(&req, 2),
        &ARGS,
        |bridge| {
            assert!(serve(bridge, accept).is_some());
            denied(Taken::next(bridge));
        },
        |_| panic!("a model ran"),
    );
    unsent(&f, &r);

    // Once the rules can be read, the same Ready goes out.
    f.sends_kept(3);
}

#[test]
fn a_gap_of_the_rules_that_is_over_by_the_end_of_the_turn_holds_up_no_ready() {
    let f = Fixture::implementor();
    f.layered();
    let (r, _) = f.gap(&assign(), readable);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(r.get("why").is_none(), "{r}");
    let build = find(&r, "req.builder.run").expect("a Ready build");
    assert_eq!(build["body"]["head"], f.head());
    assert!(!f.journal_has("unsent"));
}

/// What `hgl-ai coordinator again` sends is an assignment with a text of its own.
#[test]
fn a_new_assignment_tells_the_model_that_the_kept_ready_did_not_go_out() {
    let f = Fixture::implementor();
    f.layered();
    let (r, prompt) = f.gap(&assign(), denied);
    unsent(&f, &r);
    let told = "The Ready that an earlier turn asked for did not go out";
    assert!(!prompt.contains(told), "{prompt}");

    let mut next = again(&assign(), 2);
    next["notes"][0]["note"]["body"]["text"] =
        "[coord] Assign demo#12, by the controller's word: the rules are back".into();

    // Its run does not start, so no model was told and the turn after it is.
    let not_started = f.root.join("not-started");
    fs::write(&not_started, "").unwrap();
    let (r, _) = f.bound(&next, accept);
    assert_eq!(r["failure"]["ending"]["kind"], "start-failed", "{r}");
    assert!(!f.journal_has("unsent") && f.journal_has("untold"));
    fs::remove_file(not_started).unwrap();
    next = again(&next, 3);

    let (r, prompt) = f.placed(&next, &json!({}));
    assert!(prompt.contains(told), "{prompt}");
    assert!(prompt.contains("Its headline was: Sooner."), "{prompt}");
    let build = find(&r, "req.builder.run").expect("a Ready build");
    assert_eq!(build["body"]["head"], f.head());
    assert!(!f.journal_has("unsent") && !f.journal_has("untold"));
}

/// The assignment before it is in the journal, and its replay must not send this Ready.
#[test]
fn a_ready_of_a_turn_without_an_order_is_refused_where_the_rules_cannot_be_read() {
    let f = Fixture::implementor();
    f.layered();
    let (r, _) = f.placed(&assign(), &json!({}));
    assert!(find(&r, "req.builder.run").is_some(), "{r}");
    let mut next = again(&assign(), 2);
    next["notes"][0]["note"]["env"]["kind"] = "note.said".into();
    let (r, _) = f.gap(&next, denied);
    refused_ready(&f, &r, "the rules were not read: denied");
    refused_ready(&f, &r, "the request of this turn cannot send it later");
    assert!(!f.journal_has("unsent"));
}
