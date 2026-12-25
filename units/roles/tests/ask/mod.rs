//! The words of an implementor (hgl-ai#3860) and of a control seat (hgl-ai#3867) to the
//! owner, from their turns.
use super::*;

const QUESTION: &str = "evt.roles.question";
/// A question of an earlier turn that waits for the owner.
const EARLIER: &str = "q-0123abcd";

fn questions(r: &Value) -> Vec<&Value> {
    let all = r["messages"].as_array().unwrap().iter();
    all.filter(|m| m["kind"] == QUESTION).collect()
}

/// Shell for the agent: `ask ARGS` that has to be refused, with the reason in `file`.
fn refused(args: &str, file: &str) -> String {
    format!("if hgl-ai ask {args} >{file} 2>&1; then exit 1; fi\n")
}

impl Fixture {
    /// The implementor's turn runs `text`, and its handoff waits for `asked`.
    fn asks(&self, text: &str, req: &Value) -> Value {
        self.adaptor(&format!("{text}\nexec run/program \"$@\""));
        let r = self.turn(req);
        assert_eq!(r["outcome"], "clean", "{r}");
        r
    }
    fn said(&self, file: &str) -> String {
        fs::read_to_string(self.root.join(file)).unwrap()
    }
}

#[test]
fn an_implementor_asks_replies_and_withdraws() {
    let f = Fixture::new();
    let text = [
        "hgl-ai ask --title 'Drain wording' --priority p2 --question 'Keep it?' \
         --option 'a:Keep it' --option 'b:Change it' --consequence 'b:One wording.' \
         --suggest b --reason 'It is shorter.' --example '`2 turns left`' --json >asked\n",
        "id=$(sed 's/.*\\(q-[0-9a-f]*\\).*/\\1/' asked)\n",
        "echo 'The card is on page 3.' | hgl-ai ask reply $id --body-file - >sent\n",
        "hgl-ai ask --title Second --priority p3 --question 'Which one?' \
         --option 'a:First' --option 'b:Second' --suggest a --issue demo#7 >second\n",
        "hgl-ai ask withdraw $(head -n 1 second) --reason 'settled' --json >withdrawn\n",
        &refused("withdraw $(head -n 1 second)", "again"),
        &refused("withdraw q-feedf00d", "foreign"),
        &refused("withdraw c-89ab4567", "conversation"),
        &refused(
            "--title T --priority p2 --question Q --option a:Keep --option b:Change --suggest z",
            "suggested",
        ),
    ]
    .concat();
    let r = f.asks(&text, &assign());

    let id = read(f.root.join("asked"))["id"].clone();
    let second = f.said("second").lines().next().unwrap().to_owned();
    assert_eq!(read(f.root.join("withdrawn")), json!({"id":second}));
    for (command, file) in [("ask", "asked"), ("ask-withdraw", "withdrawn")] {
        let record = json!({"args":["--json"],"exit":0,"result":read(f.root.join(file))});
        let errors = check(&format!("cmd.roles.{command}.v1"), &record);
        assert!(errors.is_empty(), "{errors:?}");
    }
    // The checks of a turn's result have read each body against its contract.
    let said = questions(&r);
    let task = json!({"repo":"demo","issue":12,"ask":id});
    assert_eq!(
        said.iter().map(|m| &m["body"]["type"]).collect::<Vec<_>>(),
        ["ask", "message", "ask", "withdraw"]
    );
    assert_eq!((&said[0]["about"], &said[1]["about"]), (&task, &task));
    assert_eq!(said[0]["body"]["issue"], "demo#12");
    assert_eq!(
        said[0]["body"]["options"][1],
        json!({"label":"b","line":"Change it","consequence":"One wording."})
    );
    assert_eq!(said[1]["body"]["text"], "The card is on page 3.\n");
    assert!(said[1]["body"].get("outcome").is_none());
    assert_eq!(said[2]["body"]["issue"], "demo#7");
    assert_eq!(said[3]["about"]["ask"], json!(second));
    for (file, why) in [
        ("again", "no open question of this seat"),
        ("foreign", "no open question of this seat"),
        ("conversation", "a question has an id like"),
        ("suggested", "no such option"),
    ] {
        assert!(f.said(file).contains(why), "{file}: {}", f.said(file));
    }
    let prompt = f.said("prompt");
    for part in ["hgl-ai ask --title", "ask reply ID --outcome", "`blocked`"] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
}

/// A question of an earlier turn: it can be withdrawn while it waits, and no more once its
/// answer is here, where the outcome is said.
#[test]
fn an_answered_question_takes_an_outcome_and_no_withdrawal() {
    let f = Fixture::new();
    let mut req = assign();
    let first = f.asks("", &req);
    req["handoff"] = json!({"revision":1,"record":first["handoff"]});
    req["handoff"]["record"]["role"]["asked"] = json!([EARLIER]);
    req["turn_id"] = json!("20261219T110000Z-host-a-impl-demo-12-1-2");
    let r = f.says(&format!("hgl-ai ask withdraw {EARLIER} >sent"), &req);
    assert_eq!(questions(&r)[0]["body"]["type"], "withdraw");

    let mut note = contract("roles/note.answer.v1.examples/ok/answer.json");
    let env = note["env"].as_object_mut().unwrap();
    env.remove("to");
    env.insert("to_parts".into(), req["seat"].clone());
    env["about"] = json!({"repo":"demo","issue":12,"ask":EARLIER});
    req["notes"][0]["note"] = note;
    req["handoff"]["record"]["role"]["head"] = json!(f.head());
    req["turn_id"] = json!("20261219T120000Z-host-a-impl-demo-12-1-3");
    let text = format!(
        "{}hgl-ai ask reply {EARLIER} --outcome --body 'The wording is changed.' >sent",
        refused(&format!("withdraw {EARLIER}"), "late")
    );
    let r = f.asks(&text, &req);
    assert!(f.said("late").contains("no open question of this seat"));
    let said = questions(&r);
    assert_eq!(said.len(), 1);
    assert_eq!(
        said[0]["body"],
        json!({"type":"message","text":"The wording is changed.","outcome":true})
    );
}

/// The mask makes the title longer than the bridge takes. The model hears it in its turn,
/// and the turn does not fail (hgl-ai#3574).
#[test]
fn a_question_that_its_mask_makes_too_long_is_refused_in_the_turn() {
    let f = Fixture::new();
    let title = |n: usize| {
        format!(
            "--title '{} token=a' --priority p2 --question Q \
             --option a:Keep --option b:Change --suggest a",
            "t".repeat(n)
        )
    };
    let text = [
        refused(&title(191), "long"),
        format!("hgl-ai ask {} >sent\n", title(189)),
    ]
    .concat();
    let r = f.asks(&text, &assign());
    assert!(f.said("long").contains("at most 200 characters"));
    let sent = questions(&r)[0]["body"]["title"].as_str().unwrap();
    assert_eq!(sent, format!("{} [redacted]", "t".repeat(189)));
}

#[test]
fn a_reviewer_does_not_ask() {
    let f = Fixture::reviewer();
    let req = f.review("review", "clean");
    let text = refused("--title T --priority p2 --question Q", "asked");
    fs::write(f.root.join("before"), text).unwrap();
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(questions(&r).is_empty());
    let why = f.said("asked");
    assert!(why.contains("a review cannot ask"), "{why}");
}

const BUILD: &str = "req.builder.run";
const READY: &str = "hgl-ai note send --kind ready --headline Sooner. --body done >sent\n";
/// The agent's Ready has to be refused, with the reason in `why`.
const NO_READY: &str =
    "if hgl-ai note send --kind ready --headline Sooner. --body done >why 2>&1; then exit 1; fi\n";

impl Fixture {
    /// A turn whose agent does what `text` says and nothing else.
    fn says(&self, text: &str, req: &Value) -> Value {
        script(
            &self.root.join("bin/seat-claude"),
            &format!(
                "if [ \"$1\" = where ]; then exec location/program \"$@\"; fi\n\
                 cat >prompt\necho change >>\"$9/file\"\n{text}\nexec run/program \"$@\""
            ),
        );
        let r = self.turn(req);
        assert_eq!(r["outcome"], "clean", "{r}");
        r
    }
    /// The turn `n` after the one that ended with `r`, for a note of `kind`, as the bridge
    /// gives it while the owner has not answered `open`.
    fn later(&self, r: &Value, n: u64, kind: &str, open: &[&str]) -> Value {
        let mut req = assign();
        req["turn_id"] = json!(format!("20261219T110000Z-host-a-impl-demo-12-1-{n}"));
        req["notes"][0]["note"]["env"]["kind"] = json!(kind);
        req["handoff"] = json!({"revision":n,"record":r["handoff"]});
        req["handoff"]["record"]["role"]["asked"] = json!(open);
        req
    }
    /// The turn that brings the owner's answer to `id`.
    fn answered(&self, r: &Value, n: u64, id: &str) -> Value {
        let mut req = self.later(r, n, "note.answer", &[id]);
        let mut note = contract("roles/note.answer.v1.examples/ok/answer.json");
        let env = note["env"].as_object_mut().unwrap();
        env.remove("to");
        env.insert("to_parts".into(), req["seat"].clone());
        env["about"] = json!({"repo":"demo","issue":12,"ask":id});
        req["notes"][0]["note"] = note;
        req
    }
}

/// `hgl-ai ask` with `more`, whose answer goes to `asked`.
fn ask(more: &str) -> String {
    format!(
        "hgl-ai ask --title T --priority p1 --question 'Which one?' \
         --option a:First --option b:Second --suggest a {more} >asked\n"
    )
}

/// hgl-ai#4504.
#[test]
fn an_open_question_on_the_task_holds_its_ready_until_the_answer_or_a_withdrawal() {
    let f = Fixture::new();
    let first = f.says(&[READY, &ask(""), NO_READY].concat(), &assign());
    assert!(find(&first, BUILD).is_none(), "{first}");
    let asked = f.said("asked");
    let id = asked.lines().next().unwrap();
    assert!(asked.contains("does not go out"), "{asked}");
    assert!(f.said("why").contains(id), "{}", f.said("why"));

    fs::remove_file(f.root.join("why")).unwrap();
    let second = f.says(NO_READY, &f.later(&first, 2, "note.said", &[id]));
    assert!(find(&second, BUILD).is_none(), "{second}");
    assert!(f.said("why").contains(id), "{}", f.said("why"));

    let r = f.says(READY, &f.answered(&second, 3, id));
    assert!(find(&r, BUILD).is_some(), "{r}");
    let gone = format!("hgl-ai ask withdraw {id} >sent\n{READY}");
    let r = f.says(&gone, &f.later(&r, 4, "note.said", &[id]));
    assert!(find(&r, BUILD).is_some(), "{r}");
    // In one turn too.
    let gone = format!(
        "{}hgl-ai ask withdraw $(head -n 1 asked) >sent\n{READY}",
        ask("")
    );
    let r = f.says(&gone, &f.later(&r, 5, "note.said", &[]));
    assert!(find(&r, BUILD).is_some(), "{r}");
}

#[test]
fn a_question_for_another_issue_holds_nothing_and_one_for_the_pull_request_does() {
    let f = Fixture::new();
    let mut r = f.says(&[&ask("--issue demo#7"), READY].concat(), &assign());
    assert!(find(&r, BUILD).is_some(), "{r}");
    let other = f.said("asked").lines().next().unwrap().to_owned();
    r = f.says(READY, &f.later(&r, 2, "note.said", &[&other]));
    assert!(find(&r, BUILD).is_some(), "{r}");

    // Nobody told the worker yet that 40 is its own pull request. A later note does, and
    // the notes after it need not.
    r = f.says(
        &[&ask("--issue demo#40"), READY].concat(),
        &f.later(&r, 3, "note.said", &[]),
    );
    assert!(find(&r, BUILD).is_some(), "{r}");
    let own = f.said("asked").lines().next().unwrap().to_owned();
    let mut req = f.later(&r, 4, "note.said", &[&other, &own]);
    req["notes"][0]["note"]["env"]["about"]["pr"] = json!(40);
    for n in [4, 5] {
        r = f.says(NO_READY, &req);
        assert!(find(&r, BUILD).is_none(), "{r}");
        let why = f.said("why");
        assert!(why.contains(&own) && !why.contains(&other), "{why}");
        req = f.later(&r, n + 1, "note.said", &[&other, &own]);
    }
}

#[test]
fn a_release_pass_makes_no_ready_while_a_question_is_open() {
    let f = Fixture::new();
    let first = f.says(READY, &assign());
    let build = &find(&first, BUILD).unwrap()["body"]["id"];
    let mut pass = f.ready_pass(&first["handoff"], build);
    pass["handoff"]["record"]["role"]["asked"] = json!([EARLIER, "evt-ready"]);
    let r = f.turn(&pass);
    assert_eq!(
        (&r["outcome"], &r["messages"]),
        (&json!("clean"), &json!([]))
    );
    assert_eq!(r["handoff"]["role"]["asked"], json!([EARLIER]));
    pass["handoff"]["record"]["role"]["asked"] = json!(["evt-ready"]);
    assert!(find(&f.turn(&pass), "evt.roles.ready").is_some());
}

/// hgl-ai#5351: question shape, configurable `[roles] ask_words`, and bare `#N` refusal.
#[test]
fn ask_enforces_shape_word_limit_and_no_bare_refs() {
    let f = Fixture::new();
    f.host_file("[roles]\nask_words = 12\n");
    let text = [
        &refused("--title T --priority p2 --question Q", "no-opts"),
        &refused(
            "--title T --priority p2 --question Q --option a:One --suggest a",
            "one-opt",
        ),
        &refused(
            "--title T --priority p2 --question Q --option a:1 --option b:2 \
             --option c:3 --option d:4 --option e:5 --suggest a",
            "five-opts",
        ),
        &refused(
            "--title T --priority p2 --question Q --option a:One --option b:Two",
            "no-suggest",
        ),
        &refused(
            "--title T --priority p2 \
             --question 'one two three four five six seven eight nine ten' \
             --option a:Keep --option b:Drop --suggest a",
            "too-long",
        ),
        &refused(
            "--title T --priority p2 --question 'See #42?' \
             --option a:Keep --option b:Drop --suggest a",
            "bare-ask",
        ),
        "hgl-ai ask --title T --priority p2 --question 'Keep demo#42?' \
         --option a:Keep --option b:Drop --suggest a >asked\n",
        "id=$(head -n 1 asked)\n",
        &refused("reply $id --body 'See #99.'", "bare-reply"),
        "hgl-ai ask reply $id \
         --body 'See demo#99 and https://forge.invalid/demo/issues/99#42.' >replied\n",
    ]
    .concat();
    let r = f.asks(&text, &assign());
    assert_eq!(questions(&r).len(), 2);
    for (file, why) in [
        ("no-opts", "2 to 4 options"),
        ("one-opt", "2 to 4 options"),
        ("five-opts", "2 to 4 options"),
        ("no-suggest", "give --suggest"),
        ("too-long", "limit of 12"),
        ("bare-ask", "#42"),
        ("bare-reply", "#99"),
    ] {
        assert!(f.said(file).contains(why), "{file}: {}", f.said(file));
    }
}
