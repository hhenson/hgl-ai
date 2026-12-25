//! The designer's read of a change (hgl-ai#2692), with the coordinator's note and
//! the bridge played.
use super::super::prepared::accept;
use super::*;

const STEP: &str = "read-41-7-demo-12";
const DONE: &str = "hgl-ai note send --kind done";

impl Fixture {
    /// A checkout whose change is one of `contracts/`, and a designer that sends `receipt`.
    pub fn designer() -> Self {
        let f = Self::architect();
        let adaptor = f.root.join("bin/seat-claude");
        let text = fs::read_to_string(&adaptor).unwrap();
        fs::write(
            &adaptor,
            text.replace("= architect ]", "= designer ]")
                .replace("--kind signoff", "--kind done"),
        )
        .unwrap();
        f.contract("first");
        f
    }

    fn contract(&self, text: &str) {
        fs::create_dir_all(self.src.join("contracts/demo")).unwrap();
        fs::write(self.src.join("contracts/demo/a.json"), text).unwrap();
        self.git.run(&self.src, ["add", "contracts"]).unwrap();
        self.change(text);
    }

    /// The request as the coordinator's note and the bridge make it.
    pub fn read(&self) -> Value {
        let mut req = self.signoff();
        req["turn_id"] = json!("20261219T100000Z-host-a-designer-demo-12-1-1");
        req["role"] = json!("designer");
        req["seat"]["name"] = json!("designer");
        req["topic"]["seat"]["name"] = json!("designer");
        let mut note = contract("roles/note.assign.v1.examples/ok/assign.json");
        note["env"].as_object_mut().unwrap().remove("to");
        note["env"]["to_parts"] = req["topic"]["seat"].clone();
        note["env"]["id"] = json!(format!("note-{STEP}"));
        note["env"]["about"] =
            json!({"repo":"demo","issue":12,"pr":40,"head":self.head(),"step":STEP});
        note["body"] = json!({"text":"[coord] Contract read demo#40."});
        req["notes"][0]["note"] = note;
        let mut answer = read(self.root.join("receipt"));
        answer["kind"] = json!("contract-read");
        answer["reviewer"] = req["seat"].clone();
        fs::write(self.root.join("receipt"), answer.to_string()).unwrap();
        let session = "sessions/topic.designer.demo.12.1";
        fs::write(self.root.join("session"), session).unwrap();
        req
    }
}

fn task_main(f: &Fixture) -> String {
    fs::read_to_string(f.root.join("task-main")).unwrap()
}

/// What the lander and the coordinator match the answer by.
fn about(f: &Fixture) -> Value {
    json!({"repo":"demo","issue":12,"pr":40,"head":f.head(),"step":STEP,"ask":format!("note-{STEP}")})
}

#[test]
fn a_designer_agrees_once_to_the_whole_change_at_the_asked_head() {
    let f = Fixture::designer();
    let req = f.read();
    let r = f.signed(&req, "clean", &["evt.roles.done"]);
    let done = find(&r, "evt.roles.done").unwrap();
    assert_eq!(done["about"], about(&f));
    assert_eq!(done["body"].as_object().unwrap().len(), 1);
    let text = done["body"]["text"].as_str().unwrap();
    assert!(
        text.contains("The contract is right: demo#40") && text.contains("Checked drain."),
        "{text}"
    );
    let ack = read(f.root.join("ack"));
    assert_eq!(ack["note"]["body"], done["body"]);
    assert_eq!(ack["note"]["env"]["v"], 2);
    // The whole change and the task, and no other role's commands.
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    for part in [
        "+++ b/contracts/demo/a.json",
        "+++ b/file",
        "Task thread",
        "contract cards",
        "--kind done",
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
    for kind in ["ready", "receipt", "signoff"] {
        assert!(!prompt.contains(&format!("--kind {kind}")), "{kind}");
    }
    // Only the topic's session is writable, in the seat's sandbox.
    let cap = f.cap.runs();
    let args = cap[0]["args"].as_array().unwrap();
    assert!(args.windows(2).any(|w| w == ["--profile", "seat"]));
    let grants = args.windows(2).filter(|w| w[0] == "--writable");
    let grants: Vec<_> = grants.map(|w| w[1].clone()).collect();
    let session = f.root.join("sessions/topic.designer.demo.12.1");
    assert_eq!(grants, vec![json!(session)]);

    // The bridge is told before the run that this turn writes nothing.
    let (r, prepared) = f.bound(&req, accept);
    assert_eq!(find(&r, "evt.roles.done").unwrap()["about"], about(&f));
    let prepared = prepared.unwrap();
    assert_eq!(
        (&prepared["writes"], &prepared["start_head"]),
        (&json!(false), &json!(f.head()))
    );
}

#[test]
fn a_designer_objects_with_its_reasons_and_no_agreement_leaves() {
    let f = Fixture::designer();
    let req = f.read();
    // A plain success, one for another request, and what other roles send.
    let mut forged = read(f.root.join("receipt"));
    forged["ask"] = json!("note-read-1-1-demo-12");
    fs::write(f.root.join("forged"), forged.to_string()).unwrap();
    let mut script = String::new();
    for args in [
        "--kind done --body 'All good.'",
        "--kind done --body-file forged",
        "--kind signoff --body-file receipt",
        "--kind receipt --body-file receipt",
        "--kind ready --headline Sooner. --body x",
    ] {
        script += &format!("if hgl-ai note send {args} >bad 2>&1; then exit 1; fi\n");
    }
    let objects = "hgl-ai note send --kind blocked --body 'a.json:1 says bytes, the card says MB'";
    script += &format!("{objects} >withheld\n");
    fs::write(f.root.join("before"), &script).unwrap();
    fs::rename(f.root.join("receipt"), f.root.join("saved")).unwrap();
    fs::write(
        f.root.join("after"),
        format!("if {DONE} --body-file saved >bad 2>&1; then exit 1; fi"),
    )
    .unwrap();
    let r = f.signed(&req, "clean", &["evt.roles.blocked"]);
    let event = find(&r, "evt.roles.blocked").unwrap();
    assert_eq!(event["about"], about(&f));
    assert_eq!(
        event["body"],
        json!({"text":"a.json:1 says bytes, the card says MB"})
    );
    for file in ["before", "after"] {
        fs::remove_file(f.root.join(file)).unwrap();
    }
    let r = f.signed(&req, "failed", &[]);
    names(&r, "missing answer to the contract read", &[&merge(&req)]);
}

#[test]
fn no_agreement_leaves_a_run_that_failed_or_a_head_that_moved() {
    let f = Fixture::designer();
    let req = f.read();
    fs::write(f.root.join("after"), "exit 1").unwrap();
    f.signed(&req, "failed", &[]);
    fs::remove_file(f.root.join("after")).unwrap();
    let runs = f.cap.runs().len();
    f.contract("newer");
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    assert_eq!(r["messages"], json!([]));
    // The base is not on the forge: there is nothing to hold the change against.
    let req = f.read();
    f.git
        .run(&f.forge, ["branch", "-m", "main", "gone"])
        .unwrap();
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    assert!(r["why"].as_str().unwrap().contains("review base"), "{r}");
    assert_eq!(f.cap.runs().len(), runs);
}

/// The end comes after the command took the agreement.
#[test]
fn an_ended_turn_takes_its_agreement_back() {
    let f = Fixture::designer();
    let req = f.read();
    for name in ["hold", "started"] {
        f.fifo(name);
    }
    fs::write(
        f.root.join("after"),
        "exec 3>started\ncat hold &\necho held >&3\nwait",
    )
    .unwrap();
    let r = f.end_when_started(&req);
    assert_eq!(
        read(f.root.join("ack"))["note"]["env"]["kind"],
        "evt.roles.done"
    );
    assert_eq!(r["outcome"], "failed", "{r}");
    assert!(find(&r, "evt.roles.done").is_none(), "{r}");
}

/// The layer of a role, and no file besides.
#[test]
fn a_change_outside_contracts_is_read_with_the_items_for_a_layer() {
    let f = Fixture::designer();
    let git = |args: &[&str]| f.git.run(&f.src, args.iter().copied()).unwrap();
    let layer = "context/roles/architect.md";
    git(&["reset", "-q", "--hard", &task_main(&f)]);
    fs::create_dir_all(f.src.join("context/roles")).unwrap();
    fs::write(f.src.join(layer), "<!-- hgl-ai:layer role architect -->\n").unwrap();
    git(&["add", layer]);
    git(&["commit", "-qm", "layer"]);
    git(&["push", "-q", "--force", "origin", "HEAD"]);
    let r = f.signed(&f.read(), "clean", &["evt.roles.done"]);
    let done = find(&r, "evt.roles.done").unwrap();
    assert_eq!(done["about"], about(&f));
    let text = done["body"]["text"].as_str().unwrap();
    assert!(text.contains("The change is right: demo#40"), "{text}");
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    for part in [
        "asks you to read the change demo#40 for task demo#12",
        "starts with `<!-- hgl-ai:layer`",
        "Open the record that the line names.",
        "Send exactly one answer in this turn.",
        r#""kind":"contract-read""#,
        "+++ b/context/roles/architect.md",
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
    for part in ["contract cards", "contract change"] {
        assert!(!prompt.contains(part), "{part}: {prompt}");
    }
}

#[test]
fn a_contract_change_keeps_its_prompt() {
    let f = Fixture::designer();
    f.signed(&f.read(), "clean", &["evt.roles.done"]);
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    let whole = include_str!("contract-read.txt")
        .replace("HEAD", &f.head())
        .replace("MAIN", &task_main(&f));
    assert!(prompt.contains(&whole), "{prompt}");
}

/// It landed as another commit, so the head is not on main and its files are.
#[test]
fn a_change_that_is_on_main_already_gets_no_read() {
    let f = Fixture::designer();
    let git = |args: &[&str]| f.git.run(&f.src, args.iter().copied()).unwrap();
    let head = f.head();
    git(&["reset", "-q", "--soft", &task_main(&f)]);
    git(&["commit", "-qm", "landed"]);
    git(&["push", "-q", "origin", "HEAD:main"]);
    fs::write(f.root.join("task-main"), f.head()).unwrap();
    git(&["reset", "-q", "--hard", &head]);
    let r = f.turn(&f.read());
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    let why = r["why"].as_str().unwrap();
    assert!(why.contains("on main already"), "{why}");
    assert!(f.cap.runs().is_empty());
}
