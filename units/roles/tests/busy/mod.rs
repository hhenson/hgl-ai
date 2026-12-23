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

#[test]
fn a_commit_that_another_git_still_holds_up_is_busy_and_needs_no_model_later() {
    let f = Fixture::new();
    f.settings("[roles]\ncheckout_git = \"0s\"\n");
    let git = f.other_git();
    let mut j = assign();
    let first = f.set_turn(&j);
    assert_eq!(first["outcome"], "busy", "{first}");
    assert!(first.get("failure").is_none(), "{first}");
    assert_eq!(first["record"]["phase"], "ended");
    assert_eq!(first["round_end"]["pushed"], false);
    let why = first["why"].as_str().unwrap();
    assert!(why.contains("[roles] checkout_git is 0s"), "{why}");
    // The bridge runs the round end alone next, so nothing is said yet.
    assert!(told(&first).is_empty(), "{first}");

    j["owed"] = json!({"turn":"evt-first","refusal":first["round_end"]["refusal"]});
    j["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
    j.as_object_mut().unwrap().remove("notes");
    let again = f.set_turn(&j);
    assert_eq!(again["outcome"], "busy", "{again}");
    assert!(
        told(&again)[0].contains("running in the checkout"),
        "{again}"
    );

    finish(git);
    let paid = f.set_turn(&j);
    assert_eq!(paid["outcome"], "clean", "{paid}");
    assert_eq!(paid["owed_end"]["pushed"], true);
    assert_eq!(paid["owed_end"]["head"], f.head());
    assert_eq!(f.run.runs().len(), 1);
}
