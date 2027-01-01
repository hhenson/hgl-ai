//! hgl-ai#4242: another git process holds the checkout at the round end.
use super::*;
use std::process::Child;

impl Fixture {
    /// A git in the checkout that runs until its input is closed.
    fn other_git(&self) -> Child {
        let mut cmd = Command::new("git");
        cmd.args(["cat-file", "--batch"]).current_dir(&self.src);
        cmd.stdin(Stdio::piped()).stdout(Stdio::null());
        cmd.spawn().unwrap()
    }
}

fn finish(mut git: Child) {
    drop(git.stdin.take());
    git.wait().unwrap();
}

/// What the role itself says. The model of the fixture says `check`.
fn told(r: &Value) -> Vec<&str> {
    let all = r["messages"].as_array().unwrap().iter();
    all.filter(|m| m["kind"] == "evt.roles.blocked")
        .filter_map(|m| m["body"]["text"].as_str())
        .filter(|text| *text != "check")
        .collect()
}

#[test]
fn a_commit_put_off_for_another_git_is_made_in_the_same_turn_once_it_ends() {
    let f = Fixture::new();
    f.settings("[roles]\ncheckout_git_retry = \"1s\"\n");
    let (ask, gone) = (f.root.join("ask"), f.root.join("gone"));
    f.fifo("ask");
    f.fifo("gone");
    // The other git ends within the second try. The first one met it.
    f.git_at(
        "commit-tree",
        2,
        &format!(
            "echo end >'{}'; cat '{}'; exec \"$real\" \"$@\"",
            ask.display(),
            gone.display()
        ),
    );
    let git = f.other_git();
    let ends = std::thread::spawn(move || {
        fs::read(ask).unwrap();
        finish(git);
        fs::write(gone, "").unwrap();
    });
    let r = f.set_turn(&assign());
    assert_eq!(r["outcome"], "clean", "{r}");
    ends.join().unwrap();
    f.pushed(&r);
    assert!(told(&r).is_empty(), "{r}");
    assert!(find(&r, "req.builder.run").is_some());
    assert_eq!(f.run.runs().len(), 1);
}

/// `order` as the coordinator sends it again after a failed turn: the same kind and body in
/// a note of its own.
pub(super) fn again(order: &Value, turn: u64) -> Value {
    let mut j = order.clone();
    j["turn_id"] = format!("20261219T110000Z-host-a-impl-demo-12-1-{turn}").into();
    j["notes"][0]["seq"] = json!(116300 + turn);
    j["notes"][0]["note"]["env"]["id"] = format!("assign-failed-{turn}").into();
    j
}

/// The round end that `of` owes, which the bridge runs alone.
fn alone(of: &Value, turn: u64) -> Value {
    let mut j = owing(again(&assign(), turn), of);
    j.as_object_mut().unwrap().remove("notes");
    j
}

fn owing(mut j: Value, of: &Value) -> Value {
    j["owed"] = json!({"turn":"evt-first","refusal":of["round_end"]["refusal"]});
    j
}

fn sendback() -> Value {
    let mut j = assign();
    j["notes"][0]["note"]["env"]["kind"] = "note.sendback".into();
    j["notes"][0]["note"]["body"] = json!({"text":"Rename it."});
    j
}

impl Fixture {
    /// A turn of the bridge that may prepare to write or not, as `writes` says.
    fn prepared(&self, req: &Value, writes: bool) -> Value {
        let (r, p) = self.bound(req, prepared::accept);
        assert_eq!(p.expect("a request")["writes"], writes, "{r}");
        r
    }
    /// A turn that ends before it prepares. The bridge drops each message of such a turn and
    /// calls it a crash, so it has none.
    fn unprepared(&self, req: &Value) -> Value {
        let (r, p) = self.bound(req, |p| panic!("a round end asked: {p}"));
        assert_eq!((p, &r["messages"]), (None, &json!([])), "{r}");
        r
    }
    /// The first turn, whose commit and Ready another git holds up, and that git.
    fn held_up(&self) -> (Value, Child) {
        self.settings("[roles]\ncheckout_git = \"0s\"\n");
        let git = self.other_git();
        let r = self.prepared(&assign(), true);
        assert!(find(&r, "req.builder.run").is_none(), "{r}");
        assert!(r["failure"].get("ready_refused").is_none(), "{r}");
        assert_eq!(r["round_end"]["pushed"], false);
        (r, git)
    }
    pub(super) fn journal_has(&self, key: &str) -> bool {
        let journal = read(self.src.parent().unwrap().join("work.json"));
        journal.get(key).is_some()
    }
}

/// hgl-ai#4258: the round end that pays runs alone and can send nothing, so the turn fails,
/// its request comes again, and that turn asks for the build with no new run of the model.
#[test]
fn the_ready_build_follows_a_round_end_that_is_paid_late() {
    let f = Fixture::new();
    let (first, git) = f.held_up();
    // The coordinator sends the request of a failed turn again, and only of one.
    assert_eq!(first["outcome"], "failed", "{first}");
    assert_eq!(first["record"]["phase"], "failed");
    let why = first["failure"]["why"].as_str().unwrap();
    assert!(why.contains("[roles] checkout_git is 0s"), "{why}");

    // Told to the controller as a failed turn: it has no note that could come again.
    let still = f.unprepared(&alone(&first, 2));
    assert_eq!(still["outcome"], "failed", "{still}");
    let why = still["failure"]["why"].as_str().unwrap();
    assert!(why.contains("running in the checkout"), "{why}");

    finish(git);
    let paid = f.unprepared(&alone(&first, 3));
    assert_eq!(paid["outcome"], "clean", "{paid}");
    assert_eq!(paid["owed_end"]["pushed"], true);
    assert_eq!(paid["owed_end"]["head"], f.head());

    let r = f.prepared(&again(&assign(), 4), false);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    let build = find(&r, "req.builder.run").expect("a Ready build");
    assert_eq!(build["body"]["head"], f.head());
    assert_eq!(build["body"]["purpose"], "ready");
    assert_eq!(f.run.runs().len(), 1);

    // Its pass makes the Ready with the words of the first turn, and it is sent once.
    let pass = f.ready_pass(&r["handoff"], &build["body"]["id"]);
    let ready = f.turn(&pass);
    let body = &find(&ready, "evt.roles.ready").unwrap()["body"];
    assert_eq!(body["headline"], "Sooner.");
    assert!(body["text"].as_str().unwrap().contains(SAID));
    assert!(!f.journal_has("unsent"));
    f.prepared(&again(&assign(), 5), true);
    assert_eq!(f.run.runs().len(), 2);
}

impl Fixture {
    /// The work of the held-up turn is pushed, and the journal keeps its Ready.
    fn keeps_ready(&self) {
        let (first, git) = self.held_up();
        finish(git);
        assert_eq!(self.unprepared(&alone(&first, 2))["outcome"], "clean");
        assert!(self.journal_has("unsent"));
    }
    /// Where the journal's replacement `name` is written.
    fn replacement(&self, name: &str) -> PathBuf {
        let dir = self.src.parent().unwrap();
        let scratch = Some(dir.join("tmp")).filter(|tmp| tmp.is_dir());
        let scratch = scratch.unwrap_or(dir.to_path_buf());
        scratch.join(format!(".work.json.{name}.tmp"))
    }
    /// A directory in that place, which no user can write as a file. The journal itself stays
    /// readable.
    fn blocks_journal(&self, name: &str) -> PathBuf {
        let path = self.replacement(name);
        fs::create_dir(&path).unwrap();
        path
    }
    /// The order comes again as `turn`, and its kept Ready goes out with no run of the model.
    pub(super) fn sends_kept(&self, turn: u64) {
        let r = self.prepared(&again(&assign(), turn), false);
        assert_eq!(r["outcome"], "clean", "{r}");
        let build = find(&r, "req.builder.run").expect("a Ready build");
        assert_eq!(build["body"]["head"], self.head());
        assert!(!self.journal_has("unsent"));
        assert_eq!(self.run.runs().len(), 1);
    }
}

/// hgl-ai#6699: the build of a kept Ready cannot be asked for, as the journal cannot be
/// written. The Ready is refused, and the order that comes again goes to the model.
#[test]
fn a_refused_kept_ready_is_not_sent_later_where_the_journal_could_not_be_written() {
    let f = Fixture::new();
    f.keeps_ready();
    let mut blocked = None;
    let request = again(&assign(), 3);
    let (output, p) = f.asked(&request, |p, role| {
        blocked = Some(f.blocks_journal(&role.id().to_string()));
        prepared::accept(p)
    });
    let r = f.checked(&request, &prepared::ARGS, output);
    assert_eq!(p.expect("a request")["writes"], false, "{r}");
    refused_ready(&f, &r, "File exists");
    let refused = &r["failure"]["ready_refused"];
    assert_eq!(refused["reason"], r["failure"]["why"], "{r}");
    assert!(!f.journal_has("unsent"));
    assert_eq!(f.run.runs().len(), 1);

    fs::remove_dir(blocked.unwrap()).unwrap();
    f.prepared(&again(&assign(), 4), true);
    assert_eq!(f.run.runs().len(), 2);
}

/// The turn that would send it may not act, so nothing was asked for and nothing refused. No
/// write is needed to keep it.
#[test]
fn a_kept_ready_outlives_a_turn_that_the_bridge_refuses() {
    let f = Fixture::new();
    f.keeps_ready();
    let mut blocked = None;
    let request = again(&assign(), 3);
    let (output, p) = f.asked(&request, |p, role| {
        blocked = Some(f.blocks_journal(&role.id().to_string()));
        prepared::refuse(p)
    });
    let r = f.checked(&request, &prepared::ARGS, output);
    assert_eq!(p.expect("a request")["writes"], false, "{r}");
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    assert!(find(&r, "req.builder.run").is_none(), "{r}");
    assert!(f.journal_has("unsent"));

    fs::remove_dir(blocked.unwrap()).unwrap();
    f.sends_kept(4);
}

#[test]
fn a_kept_ready_outlives_a_role_that_is_killed_while_it_waits_for_the_bridge() {
    let f = Fixture::new();
    f.keeps_ready();
    let (output, p) = f.asked(&again(&assign(), 3), |_, role| {
        role.kill();
        None
    });
    assert!(p.is_some() && !output.status.success(), "{output:?}");
    assert!(f.journal_has("unsent"));
    f.sends_kept(4);
}

/// hgl-ai#7933: the end comes while the turn reads the rules, after the bridge's yes.
#[test]
fn a_kept_ready_outlives_a_turn_that_is_ended_while_it_reads_the_rules() {
    let f = Fixture::new();
    f.keeps_ready();
    let request = again(&assign(), 3);
    let bridge = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut role = f
        .bound_command(&request, &bridge)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(prepared::serve(&bridge, prepared::accept).is_some());
    let read = relay::Taken::next(&bridge);
    let end = json!({"turn":request["turn_id"],"decision":{"action":"end"},"reason":"stuck"});
    // More than a pipe holds: the write ends once the role has read the end.
    let lines = format!("{end}\n{}", "\n".repeat(1 << 20));
    let mut stdin = role.stdin.take().unwrap();
    stdin.write_all(lines.as_bytes()).unwrap();
    read.answer(&json!({"ok":{"revision":7,"value":{"context":{}}}}).to_string());
    let r = f.checked(&request, &prepared::ARGS, role.wait_with_output().unwrap());
    assert_eq!(r["failure"]["ending"]["kind"], "controller-ended", "{r}");
    assert!(find(&r, "req.builder.run").is_none(), "{r}");
    assert!(f.journal_has("unsent"));
    f.sends_kept(4);
}

#[test]
fn a_kept_ready_that_cannot_be_dropped_is_not_asked_for_and_stays() {
    let f = Fixture::new();
    f.keeps_ready();
    // Before the bridge is asked.
    let blocked = f.blocks_journal("unsent");
    let r = f.unprepared(&again(&assign(), 3));
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    assert!(r["why"].as_str().unwrap().contains("File exists"), "{r}");
    assert!(f.journal_has("unsent"));
    fs::remove_dir(blocked).unwrap();

    // And after it accepted: the replacement is gone, so its rename fails.
    let (r, p) = f.bound(&again(&assign(), 4), |p| {
        fs::remove_file(f.replacement("unsent")).unwrap();
        prepared::accept(p)
    });
    assert_eq!(p.expect("a request")["writes"], false, "{r}");
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    assert!(r.get("failure").is_none(), "{r}");
    assert!(find(&r, "req.builder.run").is_none(), "{r}");
    assert!(f.journal_has("unsent"));
    f.sends_kept(5);
}

#[test]
fn replaying_a_kept_ready_rechecks_the_review_limits() {
    let f = Fixture::new();
    f.keeps_ready();
    f.host_file("[roles]\n[seat-codex]\nmax_prompt_chars = 10\n");
    let result = f.while_held_with(
        &again(&assign(), 3),
        &prepared::ARGS,
        |bridge| {
            assert!(prepared::serve(bridge, prepared::accept).is_some());
            review_rules(bridge, "host-a");
        },
        |_| panic!("a model ran"),
    );
    refused_ready(&f, &result, "10 characters");
    assert!(!f.journal_has("unsent"));
    assert_eq!(f.run.runs().len(), 1);
}

/// The repeated note can come before the round end was paid: its turn pays, and sends.
#[test]
fn the_turn_that_pays_and_has_the_same_request_sends_the_ready_build() {
    let f = Fixture::new();
    let (first, git) = f.held_up();
    finish(git);
    let r = f.prepared(&owing(again(&assign(), 2), &first), false);
    assert_eq!(r["owed_end"]["pushed"], true, "{r}");
    let build = find(&r, "req.builder.run").expect("a Ready build");
    assert_eq!(build["body"]["head"], f.head());
    assert_eq!(f.run.runs().len(), 1);
}

#[test]
fn another_request_or_a_changed_tree_goes_to_the_model_and_not_the_kept_ready() {
    for dirty in [false, true] {
        let f = Fixture::new();
        let (first, git) = f.held_up();
        finish(git);
        assert_eq!(f.unprepared(&alone(&first, 2))["outcome"], "clean");
        assert!(f.journal_has("unsent"));
        let next = if dirty {
            fs::write(f.src.join("later"), "not committed").unwrap();
            again(&assign(), 3)
        } else {
            again(&sendback(), 3)
        };
        let r = f.prepared(&next, true);
        assert_eq!(r["outcome"], "clean", "{r}");
        assert_eq!(f.run.runs().len(), 2);
        assert!(!f.journal_has("unsent"));
    }
}

/// A note whose turn never came to the model is not used up: it comes again.
#[test]
fn a_note_that_met_an_owed_round_end_still_held_up_is_acted_on_later() {
    let f = Fixture::new();
    let (first, git) = f.held_up();
    let met = f.unprepared(&owing(again(&sendback(), 2), &first));
    assert_eq!(met["outcome"], "failed", "{met}");
    let why = met["failure"]["why"].as_str().unwrap();
    assert!(
        why.starts_with("nothing was done with the note of this turn"),
        "{why}"
    );
    assert_eq!(f.run.runs().len(), 1);

    finish(git);
    // Not the Ready of the turn before it, though that work is on the forge now.
    let r = f.prepared(&owing(again(&sendback(), 3), &first), true);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(f.run.runs().len(), 2);
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(prompt.contains("Rename it."), "{prompt}");
}

/// Its own words are out, so nothing has to be done again.
#[test]
fn a_held_up_turn_that_spoke_and_asked_for_no_ready_ends_busy() {
    let f = Fixture::new();
    let path = f.root.join("bin/seat-claude");
    let text = fs::read_to_string(&path).unwrap();
    let kept: Vec<_> = text
        .lines()
        .filter(|l| !l.contains("--kind ready"))
        .collect();
    script(&path, &kept.join("\n"));
    let (r, git) = f.held_up();
    finish(git);
    assert_eq!(r["outcome"], "busy", "{r}");
    assert!(find(&r, "evt.roles.blocked").is_some());
    assert!(!f.journal_has("unsent"));
}

/// hgl-ai#4504: the withdrawal of the turn that kept the Ready can be lost with that turn.
#[test]
fn a_kept_ready_is_not_sent_while_a_question_is_open() {
    let f = Fixture::new();
    let (first, git) = f.held_up();
    finish(git);
    assert_eq!(f.unprepared(&alone(&first, 2))["outcome"], "clean");
    assert!(f.journal_has("unsent"));
    let mut next = again(&assign(), 3);
    next["handoff"] = json!({"revision":1,"record":first["handoff"]});
    next["handoff"]["record"]["role"]["asked"] = json!(["q-0123abcd"]);
    // Its writer: the Ready that the fixture's agent sends is refused, and ends its run.
    let r = f.prepared(&next, true);
    assert!(find(&r, "req.builder.run").is_none(), "{r}");
    assert!(!f.journal_has("unsent"));
}

/// hgl-ai#4661: the round end that pays has no note, and so no pins.
#[test]
fn a_held_up_pin_turn_fails_and_its_note_sets_the_pin_when_it_comes_again() {
    let f = Fixture::pinned();
    f.settings("[roles]\ncheckout_git = \"0s\"\n");
    let request = |turn: u64| {
        let mut j = pin::pin();
        j["turn_id"] = format!("20261219T110000Z-host-a-pin-demo-12-1-{turn}").into();
        j
    };
    let git = f.other_git();
    let first = f.prepared(&request(1), true);
    finish(git);
    assert_eq!(first["outcome"], "failed", "{first}");
    let why = first["failure"]["why"].as_str().unwrap();
    assert!(why.contains("the pins are not committed"), "{why}");
    assert_eq!(first["round_end"]["pushed"], false);

    let mut alone = owing(request(2), &first);
    alone.as_object_mut().unwrap().remove("notes");
    let paid = f.unprepared(&alone);
    assert_eq!(paid["owed_end"]["pushed"], true, "{paid}");
    assert_eq!(f.gitlink("vendor/demo"), pin::AT);

    let r = f.prepared(&request(3), true);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    assert_eq!(f.gitlink("vendor/demo"), pin::WANT);
}
