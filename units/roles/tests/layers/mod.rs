//! hgl-ai#5108: every session that runs a model starts with the context layers, and one that
//! goes on is told what changed. The bridge is played, and the forge is a directory.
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

/// A new session of `role` has the three layers before all else.
fn starts(f: &Fixture, role: &str, mut req: Value) {
    let [wrapper, project] = f.layered();
    req.as_object_mut().unwrap().remove("layers");
    let context = places(role);
    let (r, prompt) = if role == "triage" {
        f.run_told(&req, &PLAIN, |bridge| rules(bridge, &context))
    } else {
        f.placed(&req, &context)
    };
    let parts = [
        HEAD,
        "Core, old.",
        "Project, old.",
        "Role, old.",
        "You are seat",
    ];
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

#[test]
fn a_closing_turn_has_the_layer_that_it_proposes_a_change_to() {
    let f = Fixture::distiller(r#"{"lines":[]}"#);
    let [wrapper, project] = f.layered();
    let mut req = distil::landed();
    req.as_object_mut().unwrap().remove("layers");
    let (r, prompt) = f.run_told(&req, &ARGS, |bridge| {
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
    });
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
    assert_eq!(
        r["layers"],
        json!({"core":wrapper,"project":project,"role":wrapper})
    );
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

#[test]
fn a_session_that_goes_on_is_told_what_changed_and_nothing_else() {
    let f = Fixture::implementor();
    let [wrapper, project] = f.layered();
    let context = places("implementor");
    let mut req = assign();
    req["binding"]["session"] = json!("continued");
    // The role's layer could not be read when the session began.
    req["layers"] = json!({"core":wrapper,"project":project});
    f.lands("wrapper", "core.md", &long("Core, new."));
    let project = f.lands("demo", "other", "Not a layer.");
    let wrapper = f.lands("wrapper", "other", "Not a layer.");
    let (r, prompt) = f.placed(&req, &context);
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
    req["layers"] = now;
    f.watch_git();
    let (r, prompt) = f.placed(&req, &context);
    assert!(prompt.starts_with("You are seat"), "{prompt}");
    assert_eq!(r["layers"], req["layers"]);
    for repo in ["wrapper", "demo"] {
        assert_eq!(
            (f.lookups("fetch", repo), f.lookups("ls-remote", repo)),
            (0, 1)
        );
    }

    // The new text is shorter than its change. The project's repository is away.
    let wrapper = f.lands("wrapper", "role.md", "Role, new.");
    fs::rename(f.root.join("layers/demo"), f.root.join("away")).unwrap();
    let (r, prompt) = f.placed(&req, &context);
    ordered(
        &prompt,
        &[
            "Whether the project layer changed is not known",
            "takes the place of the text",
            "Role, new.",
        ],
    );
    assert!(!prompt.contains("Role, old."), "{prompt}");
    assert_eq!(
        r["layers"],
        json!({"core":wrapper,"project":project,"role":wrapper})
    );
}

#[test]
fn a_version_that_the_forge_has_no_more_gives_the_whole_text() {
    let f = Fixture::implementor();
    let [_, project] = f.layered();
    let mut req = assign();
    req["binding"]["session"] = json!("continued");
    req["layers"] = json!({"project":"1".repeat(40)});
    let (r, prompt) = f.placed(&req, &json!({}));
    ordered(
        &prompt,
        &[
            "Context: the project layer",
            "Project, old.",
            "You are seat",
        ],
    );
    assert_eq!(r["layers"], json!({ "project": project }));
}

#[test]
fn a_session_whose_versions_the_request_does_not_give_is_told_nothing() {
    let f = Fixture::implementor();
    f.layered();
    let mut req = assign();
    req["binding"]["session"] = json!("continued");
    req.as_object_mut().unwrap().remove("layers");
    let (r, prompt) = f.run_told(&req, &ARGS, |bridge| {
        assert!(serve(bridge, accept).is_some());
    });
    assert!(prompt.starts_with("You are seat"), "{prompt}");
    assert!(r.get("layers").is_none(), "{r}");
}

#[test]
fn a_worker_whose_rules_cannot_be_read_still_runs() {
    let f = Fixture::implementor();
    let [_, project] = f.layered();
    let mut req = assign();
    req.as_object_mut().unwrap().remove("layers");
    let (r, prompt) = f.run_told(&req, &ARGS, |bridge| {
        Taken::next(bridge).answer(&json!({"error":"denied"}).to_string());
        assert!(serve(bridge, accept).is_some());
    });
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
}
