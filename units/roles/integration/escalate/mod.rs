//! hgl-ai#3642: the controller's turn for one `note.escalate`, with the bridge played.
use super::prepared::{accept, refuse};
use super::relay::{answer, error, send};
use super::*;

const WITH_PR: &str = "review-route";
const WITHOUT_PR: &str = "unavailable-fact-no-pr";
const FINDING: &str = "The builder is asked again. A login is missing: the operator has to add it.";

impl Fixture {
    pub fn controller() -> Self {
        Self::control("controller")
    }

    /// The run of a control seat without a checkout.
    pub fn control(role: &str) -> Self {
        let f = Self::new();
        let text = r#"
if [ "$1" = where ]; then
    session=$(cat session)
    mkdir -p "$session"
    location/program "$@" | sed "s|sessions/impl-demo-12.2|$session|"
    exit
fi
[ "$HGL_AI_ROLE" = controller ]
[ -z "${HGL_AI_NOTE_ROUTES_READY:-}" ]
[ "$1" = run ] && [ "$8" = --cwd ]
[ -z "$(ls -A "$9")" ]
ls -ld "$9" | cut -c1-10 >mode
printf '%s' "$9" >cwd
cat >prompt
if [ -f before ]; then sh before; fi
if [ -f capture ]; then
    run/program "$@" | sed "/\"line\":\"result\"/s|^{|{\"capture\":$(cat capture),|"
    exit
fi
exec run/program "$@"
"#;
        script(
            &f.root.join("bin/seat-claude"),
            &text.replace("= controller ]", &format!("= {role} ]")),
        );
        f
    }

    /// The request as the bridge writes it for the contract's example `name`.
    pub fn escalation(&self, name: &str) -> Value {
        let note = contract(&format!("roles/note.escalate.v1.examples/ok/{name}.json"));
        let issue = note["env"]["about"]["issue"].clone();
        let topic = json!({"kind":"topic","name":"controller","repo":"demo","issue":issue});
        let mut req = assign();
        req.as_object_mut().unwrap().remove("create");
        req["turn_id"] = json!(format!(
            "20261219T100000Z-host-a-controller-demo-{issue}-1-1"
        ));
        req["role"] = json!("controller");
        req["seat"] = json!({"kind":"control","name":"controller"});
        req["target"] = json!({"kind":"inbox"});
        req["topic"] = json!({"seat":topic});
        req["topics"] = json!([topic]);
        req["rules"] = json!({"revision":7,"text":"Prefer the smaller step."});
        req["notes"][0]["note"] = note;
        fs::write(self.root.join("session"), session(&req)).unwrap();
        req
    }

    fn finds(&self, req: &Value) {
        self.last_words(&session(req), FINDING);
    }

    /// The adaptor's capture has the model's last words.
    pub fn last_words(&self, session: &str, words: &str) {
        let captures = self.root.join(session).join("captures");
        fs::create_dir_all(&captures).unwrap();
        let file = captures.join("turn.json");
        fs::write(&file, json!({"summary":words}).to_string()).unwrap();
        fs::write(self.root.join("capture"), json!(file).to_string()).unwrap();
    }

    pub fn text(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap()
    }

    /// No tree, no round end, no handoff, and no message but the run's usage.
    fn left_nothing(&self, r: &Value, kinds: &[&str]) {
        assert!(self.tree.runs().is_empty() && self.free.runs().is_empty());
        for key in ["round_end", "owed_end", "handoff"] {
            assert!(r.get(key).is_none(), "{key}: {r}");
        }
        let sent = r["messages"].as_array().unwrap().iter();
        let sent: Vec<_> = sent.map(|m| m["kind"].as_str().unwrap()).collect();
        assert_eq!(sent, kinds, "{r}");
        assert_eq!(r["record"]["can_write"], false);
        assert_eq!(r["record"]["role"], "controller");
        assert!(r["record"].get("start_head").is_none(), "{r}");
    }
}

fn session(req: &Value) -> String {
    format!(
        "sessions/topic.controller.demo.{}.1",
        req["topic"]["seat"]["issue"]
    )
}

#[test]
fn each_example_starts_a_turn_without_a_tree_and_its_finding_is_the_summary() {
    for name in [WITH_PR, WITHOUT_PR] {
        let f = Fixture::controller();
        let mut req = f.escalation(name);
        f.finds(&req);
        let serves = format!("controller-demo#{}", req["topic"]["seat"]["issue"]);
        for (i, started) in ["new", "resume"].into_iter().enumerate() {
            let (r, prepared) = f.bound(&req, |p| {
                assert_eq!(f.cap.runs().len(), i);
                accept(p)
            });
            assert_eq!(r["outcome"], "clean", "{r}");
            f.left_nothing(&r, &["evt.roles.run"]);
            assert_eq!(
                prepared.unwrap(),
                json!({"turn_id":req["turn_id"],"binding":1,"writes":false,
                    "start_head":null,"session":started})
            );
            assert_eq!(r["record"]["summary"], FINDING);
            assert_eq!(r["record"]["seat"], req["topic"]["seat"]);

            // The seat's sandbox, with the session alone to write.
            let cap = f.cap.runs();
            let args = cap[i]["args"].as_array().unwrap();
            assert!(args.windows(2).any(|w| w == ["--profile", "seat"]));
            let grants = args.windows(2).filter(|w| w[0] == "--writable");
            let grants: Vec<_> = grants.map(|w| w[1].clone()).collect();
            assert_eq!(grants, vec![json!(f.root.join(session(&req)))]);
            assert_eq!(f.text("mode").trim(), "drwx------");
            assert!(!Path::new(&f.text("cwd")).exists());

            let runs = f.run.runs();
            let args = runs[i]["args"].as_array().unwrap();
            assert!(args.windows(2).any(|w| w == ["--serves", serves.as_str()]));
            let saved = args.windows(2).find(|w| w[0] == "--resume").map(|w| &w[1]);
            assert_eq!(saved, req["topic"].get("session"));
            let prompt = f.text("prompt");
            let id = req["notes"][0]["note"]["env"]["id"].as_str().unwrap();
            for part in [id, "Prefer the smaller step.", "hgl-ai rules set"] {
                assert!(prompt.contains(part), "{part}: {prompt}");
            }
            assert_eq!(prompt.contains("Task thread"), started == "new");

            // The bridge gives the session, and then not the thread.
            let kept = &r["run"]["session"];
            assert_eq!(kept, &json!(format!("claude-opus-5-5-[{serves}]")));
            req["topic"]["session"] = kept.clone();
            req.as_object_mut().unwrap().remove("thread");
        }
    }
}

#[test]
fn a_command_of_the_controller_passes_to_the_bridge() {
    let f = Fixture::controller();
    let req = f.escalation(WITH_PR);
    let r = f.while_held(&req, |held| {
        assert!(held.env.contains("HGL_AI_RELAY="), "{}", held.env);
        // Refused here: the bridge next takes the request below.
        let event = error(held.ask(send("evt.roles.blocked")));
        assert!(event.contains("sends no event"), "{event}");
        for kind in ["req.coordinator.again", "req.builder.again"] {
            let asked = held.ask(send(kind));
            let taken = held.taken();
            assert_eq!(taken.1["send"], send(kind)["send"]);
            let reply = r#"{"ok":{"id":"req-0101-7c1e","state":"accepted"}}"#;
            taken.answer(reply);
            assert_eq!(answer(asked), format!("{reply}\n"));
        }
    });
    assert_eq!(r["outcome"], "clean", "{r}");
    f.left_nothing(&r, &["evt.roles.run"]);
}

#[test]
fn the_turn_sends_no_note_and_has_no_merge() {
    let f = Fixture::controller();
    let req = f.escalation(WITH_PR);
    let mut before = String::from("set -e\n");
    for (command, why) in [
        ("note send --kind blocked --body stuck", "sends no note"),
        ("note send --kind done --body settled", "sends no note"),
        ("roles merge-again", "only an implementor"),
    ] {
        before += &format!("if hgl-ai {command} >bad 2>&1; then exit 1; fi\n");
        before += &format!("grep -q '{why}' bad\n");
    }
    fs::write(f.root.join("before"), before).unwrap();
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.left_nothing(&r, &["evt.roles.run"]);
}

#[test]
fn a_turn_that_the_bridge_refuses_or_whose_run_fails_says_so() {
    let f = Fixture::controller();
    let req = f.escalation(WITHOUT_PR);
    let (r, _) = f.bound(&req, refuse);
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    f.left_nothing(&r, &[]);
    assert!(f.cap.runs().is_empty() && f.run.runs().is_empty());

    f.run.answer("cannot-start.json").unwrap();
    let (r, _) = f.bound(&req, accept);
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["failure"]["ending"]["kind"], "start-failed");
    f.left_nothing(&r, &[]);
}

/// The bridge holds no tree for this turn, so the task's worker can be at work.
#[test]
fn a_turn_of_the_task_s_worker_does_not_hold_it_up() {
    let f = Fixture::controller();
    let req = f.escalation(WITH_PR);
    let state = f.root.join("state/hgl-ai/roles");
    fs::create_dir_all(&state).unwrap();
    let claim = fs::File::create(state.join("host-a=demo=12.lock")).unwrap();
    claim.try_lock().unwrap();
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.left_nothing(&r, &["evt.roles.run"]);
}
