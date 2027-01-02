//! The id of each opening of a task's place, and what a late removal by one finds
//! (hgl-ai#6657). No case here gets as far as Git: the scripted one refuses every call.
use super::*;
use crate::place::{Place, User, publish};
use crate::retire::RemoveAsk;
use crate::scripted::{Fixture, fixture};
use serde_json::{Value, json};

const KEY: &str = "test=demo=12";

fn stands(f: &Fixture) -> Place {
    crate::scripted::place(&f.trees, 12);
    Place::parse(&f.trees, KEY).unwrap()
}

fn turn() -> Value {
    json!({"kind":"turn","seat":{"kind":"worker","role":"impl","repo":"demo","issue":12},
        "turn":"20261219T090000Z-test-impl-demo-12-1-1"})
}

fn user() -> User {
    User::read(&turn()).unwrap()
}

fn any(_: &crate::reopen::Life) -> Result<()> {
    Ok(())
}

fn remove(f: &Fixture, flags: &[&str]) -> Result<Value> {
    let words: Vec<_> = std::iter::once(KEY).chain(flags.iter().copied()).collect();
    f.trees.remove_asked(&RemoveAsk::read(&words).unwrap())
}

fn refused(f: &Fixture, flags: &[&str], code: &str) {
    match remove(f, flags) {
        Err(TreeError::Refused(found, _)) => assert_eq!(found, code, "{flags:?}"),
        other => panic!("{flags:?}: {other:?}"),
    }
}

/// The mark of a removal that took the opening `id` in life 20.
fn marked(p: &Place, id: &str) -> Vec<u8> {
    std::fs::remove_dir_all(&p.root).unwrap();
    let mark = json!({"result":{"key":KEY,"salvage":null,"opening":id,"id":"end-1"},"old":null,
        "life":20,"unknown":false,"opened":[],"saved":[],"files":[]});
    publish(&p.mark(), &mark).unwrap();
    p.keep_number(20).unwrap();
    std::fs::read(p.mark()).unwrap()
}

#[test]
fn a_first_opening_is_no_reopening() {
    let f = fixture();
    let p = stands(&f);
    assert_eq!(p.opening().unwrap(), None);
    let id = p.keep_opening().unwrap();
    assert_eq!(p.keep_opening().unwrap(), id);
    assert_eq!(p.opening().unwrap(), Some(id.clone()));
    assert!(!p.opened().unwrap() && !p.removed().unwrap());
    assert_eq!(p.life().unwrap().life, 0);
    // A copy is of the same place.
    let copy = Place::parse(&f.trees, &format!("{KEY}=test")).unwrap();
    assert_eq!(copy.opening().unwrap(), Some(id));
}

#[test]
fn a_later_life_that_takes_over_a_standing_place_is_another_opening() {
    let f = fixture();
    let p = stands(&f);
    let first = p.keep_opening().unwrap();
    f.trees.admit(&p, Some(60), &user(), &any).unwrap();
    let second = p.keep_opening().unwrap();
    assert_ne!(second, first);
    // The same life again, and a build that names none.
    f.trees.admit(&p, Some(60), &user(), &any).unwrap();
    let build = json!({"kind":"build","build":"20261219-090500-ab12cd"});
    let build = User::read(&build).unwrap();
    f.trees.admit(&p, None, &build, &any).unwrap();
    // A lower number stays refused.
    let late = f.trees.admit(&p, Some(20), &user(), &any);
    assert!(matches!(late, Err(TreeError::Refused("removed", _))));
    assert_eq!(p.opening().unwrap(), Some(second));
    refused(&f, &["--opening", &first], "other-opening");
    refused(&f, &["--opening", &first, "--salvage"], "other-opening");
    assert!(p.dir.join(TASK_FILE).is_file() && !p.mark().exists());
}

#[test]
fn a_takeover_that_stopped_does_not_answer_to_the_old_opening() {
    let f = fixture();
    let p = stands(&f);
    let first = p.keep_opening().unwrap();
    f.trees.admit(&p, Some(22), &user(), &any).unwrap();
    // The stop came between the record of the life and the number beside the place.
    std::fs::remove_file(p.numbered()).unwrap();
    assert_eq!(p.life().unwrap().life, 22);
    let second = p.opening().unwrap().unwrap();
    assert_ne!(second, first);
    refused(&f, &["--opening", &first], "other-opening");
    assert!(p.dir.join(TASK_FILE).is_file());

    f.trees.admit(&p, Some(22), &user(), &any).unwrap();
    assert!(p.numbered().is_file());
    assert_eq!(p.keep_opening().unwrap(), second);
}

#[test]
fn a_place_from_before_openings_gets_one_at_its_next_make() {
    let f = fixture();
    let p = stands(&f);
    refused(&f, &["--opening", "x"], "other-opening");
    std::fs::write(p.root.join("life.json"), r#"{"life":70,"branch":"topic"}"#).unwrap();
    // An earlier version took over the place of a first life: that id is of the past.
    std::fs::write(
        p.root.join("opening.json"),
        p.opening_record("x").to_string(),
    )
    .unwrap();
    assert_eq!(p.opening().unwrap(), None);
    refused(&f, &["--opening", "x"], "other-opening");
    let id = p.keep_opening().unwrap();
    assert_ne!(id, "x");
    assert_eq!(p.opening().unwrap(), Some(id));
    let life = p.life().unwrap();
    assert_eq!((life.life, life.branch.as_deref()), (70, Some("topic")));
}

/// A task can have left a file of that name in a place from before openings.
#[test]
fn a_file_that_is_no_record_of_an_opening_stays_as_it_was() {
    let f = fixture();
    let p = stands(&f);
    let path = p.root.join("opening.json");
    let theirs = [
        &b"my notes"[..],
        b"{}",
        br#"{"id":"x"}"#,
        br#"{"key":"test=demo=13","opening":"x","record":"tree.opening.v1"}"#,
        // An answer of `make` that was saved, and a record with more in it.
        br#"{"key":"test=demo=12","dir":"d","reused":false,"opening":"x"}"#,
        br#"{"key":"test=demo=12","opening":"x"}"#,
        br#"{"key":"test=demo=12","opening":"y","opening":"x","record":"tree.opening.v1"}"#,
        br#"{"record":"tree.opening.v1","key":"test=demo=12","opening":"x","notes":"only copy"}"#,
        b"\xff",
    ];
    for (n, text) in theirs.into_iter().enumerate() {
        std::fs::write(&path, text).unwrap();
        assert!(!p.owns_opening());
        refused(&f, &["--opening", "x"], "other-opening");
        assert_eq!(std::fs::read(&path).unwrap(), text);
        let id = p.keep_opening().unwrap();
        assert!(p.owns_opening());
        assert_eq!(p.opening().unwrap(), Some(id));
        let aside = p.root.join(format!("opening.json.{}", n + 1));
        assert_eq!(std::fs::read(aside).unwrap(), text);
    }
    // Neither is a link or a directory.
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("elsewhere", &path).unwrap();
    p.keep_opening().unwrap();
    assert!(p.root.join("opening.json.10").is_symlink());
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    p.keep_opening().unwrap();
    assert!(p.root.join("opening.json.11").is_dir() && p.owns_opening());
}

#[test]
fn a_place_that_lost_its_life_has_no_opening() {
    for how in ["lost", "damaged", "link", "directory"] {
        let f = fixture();
        let p = stands(&f);
        let first = p.keep_opening().unwrap();
        f.trees.admit(&p, Some(71), &user(), &any).unwrap();
        let second = p.opening().unwrap().unwrap();
        let life = p.root.join("life.json");
        let aside = p.root.join("aside.json");
        std::fs::rename(&life, &aside).unwrap();
        match how {
            "damaged" => std::fs::write(&life, "{").unwrap(),
            // Also one that leads to a whole record.
            "link" => std::os::unix::fs::symlink(&aside, &life).unwrap(),
            "directory" => std::fs::create_dir(&life).unwrap(),
            _ => {}
        }
        // The record of the first opening is still there, and is not taken for the present one.
        assert!(p.owns_opening());
        for id in [&first, &second] {
            refused(&f, &["--opening", id], "other-opening");
        }
        assert!(p.keep_opening().is_err());
        // Without an opening the damage is told.
        assert!(matches!(
            remove(&f, &["--life", "71"]),
            Err(TreeError::Stalled(..))
        ));
        assert!(p.dir.join(TASK_FILE).is_file() && !p.mark().exists());
    }
}

#[test]
fn a_removal_by_opening_looks_at_no_user_of_another_one() {
    let f = fixture();
    let p = stands(&f);
    let id = p.keep_opening().unwrap();
    std::fs::write(p.dir.join("user.json"), turn().to_string()).unwrap();
    refused(&f, &["--opening", "x"], "other-opening");
    let held = remove(&f, &["--opening", &id]);
    assert!(matches!(held, Err(TreeError::InUse(..))), "{held:?}");
    assert_eq!(p.opening().unwrap(), Some(id));
}

#[test]
fn a_removal_by_opening_marks_no_absent_place() {
    let f = fixture();
    let p = Place::parse(&f.trees, KEY).unwrap();
    refused(&f, &["--opening", "x"], "gone");
    refused(&f, &["--opening", "x", "--salvage"], "gone");
    assert!(!p.mark().exists() && !p.numbered().exists());
    let main = RemoveAsk::read(&["test=demo", "--opening", "x"]).unwrap();
    assert!(f.trees.remove_asked(&main).is_err());
}

#[test]
fn an_opening_by_hand_in_the_same_life_is_another_one() {
    let f = fixture();
    let p = stands(&f);
    let first = p.keep_opening().unwrap();
    let mark = marked(&p, &first);
    refused(&f, &["--opening", &first], "gone");
    // The operator hears of the removal of that opening, and of no other.
    let told = remove(&f, &["--opening", &first, "--salvage"]);
    assert!(matches!(told, Err(TreeError::Gone(..))), "{told:?}");
    refused(&f, &["--opening", "x", "--salvage"], "gone");
    assert_eq!(std::fs::read(p.mark()).unwrap(), mark);

    assert_eq!(f.trees.reopen(KEY, "again").unwrap()["life"], 20);
    let second = p.keep_opening().unwrap();
    assert_ne!(second, first);
    refused(&f, &["--opening", &first], "other-opening");
    refused(&f, &["--opening", &first, "--id", "end-2"], "other-opening");
    // The record of an id comes first.
    let again = remove(&f, &["--opening", &first, "--id", "end-1"]).unwrap();
    assert_eq!(
        (&again["repeated"], &again["opening"]),
        (&json!(true), &json!(first))
    );
    assert_eq!(p.opening().unwrap(), Some(second));
    assert_eq!(std::fs::read(p.mark()).unwrap(), mark);
}

fn listed(f: &Fixture, key: &str) -> Option<String> {
    let clock = || chrono::DateTime::UNIX_EPOCH;
    let filter = crate::command::ListFilter::default();
    let rows = f
        .trees
        .rows_with_clock(clock, None, filter, None, true, |_| unreachable!())
        .unwrap();
    let mut rows = rows.as_array().unwrap().iter();
    let row = rows.find(|row| row["key"] == key).unwrap();
    row.get("opening").map(|id| id.as_str().unwrap().to_owned())
}

#[test]
fn a_listing_states_the_opening_on_each_row_of_a_place() {
    let f = fixture();
    let p = stands(&f);
    let copy = format!("{KEY}=gate");
    std::fs::create_dir_all(Place::parse(&f.trees, &copy).unwrap().dir).unwrap();
    let main = f.trees.layout.root().join(".main/demo/src");
    std::fs::create_dir_all(&main).unwrap();
    std::fs::write(main.join(".git"), "gitdir: /nowhere\n").unwrap();
    // From before openings: a listing draws none.
    assert_eq!(listed(&f, KEY), None);
    assert!(!p.root.join("opening.json").exists());

    let first = p.keep_opening().unwrap();
    assert_eq!(listed(&f, KEY), Some(first.clone()));
    assert_eq!(listed(&f, &copy), Some(first.clone()));
    assert_eq!(listed(&f, "test=demo"), None);
    assert_eq!(listed(&f, "test.worker.demo-7"), None);

    f.trees.admit(&p, Some(60), &user(), &any).unwrap();
    let second = listed(&f, KEY);
    assert!(second.is_some() && second != Some(first));
    // A damaged record hides no row.
    std::fs::write(p.root.join("life.json"), "{").unwrap();
    assert_eq!(listed(&f, KEY), None);
}

/// hgl-ai#7767: an operator's removal takes only the opening that the listing showed.
#[test]
fn a_removal_by_a_listed_opening_leaves_a_place_that_was_opened_since() {
    let f = fixture();
    let p = Place::parse(&f.trees, KEY).unwrap();
    // A gate tree alone: its removal asks Git nothing.
    let gate = format!("{KEY}=gate");
    let dir = Place::parse(&f.trees, &gate).unwrap().dir;
    std::fs::create_dir_all(&dir).unwrap();
    p.keep_opening().unwrap();
    let old = listed(&f, &gate).unwrap();

    // Another caller removes the place, and it is opened again by hand.
    assert_eq!(remove(&f, &[]).unwrap()["opening"], old);
    f.trees.reopen(KEY, "again").unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    p.keep_opening().unwrap();
    refused(&f, &["--opening", &old], "other-opening");
    refused(&f, &["--opening", &old, "--salvage"], "other-opening");
    assert!(dir.is_dir());

    let present = listed(&f, &gate).unwrap();
    assert_ne!(present, old);
    let gone = remove(&f, &["--opening", &present]).unwrap();
    assert_eq!(gone["opening"], present);
    assert!(!p.root.exists() && p.removed().unwrap());
}

#[test]
fn a_cut_short_removal_keeps_its_opening() {
    let f = fixture();
    let p = stands(&f);
    let first = p.keep_opening().unwrap();
    std::fs::rename(&p.root, p.retired()).unwrap();
    assert_eq!(p.retired_opening(), Some(first));
    // The journal has the last word, also where it names none.
    let mut journal = json!({"result":{"key":KEY,"opening":"y"}});
    publish(&p.journal_path(&p.retired()), &journal).unwrap();
    assert_eq!(p.retired_opening().as_deref(), Some("y"));
    refused(&f, &["--opening", "x"], "gone");
    assert!(p.retired().is_dir() && !p.mark().exists());
    journal["result"].as_object_mut().unwrap().remove("opening");
    publish(&p.journal_path(&p.retired()), &journal).unwrap();
    assert_eq!(p.retired_opening(), None);
}

#[test]
fn reopen_with_branch_records_claimed_branch_instead_of_stale_mark() {
    let f = fixture();
    let p = stands(&f);
    std::fs::remove_dir_all(&p.root).unwrap();
    let mark = json!({
        "result": {"key": KEY, "branch": "q12-assign", "salvage": null, "opening": "op-1"},
        "old": null,
        "life": 120345,
        "unknown": false,
        "opened": [],
        "saved": [],
        "files": []
    });
    publish(&p.mark(), &mark).unwrap();
    p.keep_number(120345).unwrap();

    let opened = f
        .trees
        .reopen_with_branch(KEY, "claimed branch", Some("v3/q12-task"))
        .unwrap();
    assert_eq!(opened["branch"], "v3/q12-task");
    assert_eq!(opened["life"], 120345);
    let life = p.life().unwrap();
    assert_eq!(life.branch.as_deref(), Some("v3/q12-task"));
    assert_eq!(life.life, 120345);
    assert_eq!(life.opened.len(), 1);
    assert_eq!(life.opened[0]["branch"], "v3/q12-task");
    assert_eq!(life.opened[0]["after"]["result"]["branch"], "q12-assign");

    // Without --branch, reopen keeps the branch from the mark (including null when absent).
    let f2 = fixture();
    let p2 = stands(&f2);
    std::fs::remove_dir_all(&p2.root).unwrap();
    let mark2 = json!({
        "result": {"key": KEY, "branch": null, "salvage": null},
        "old": null,
        "life": 7,
        "unknown": false,
        "opened": [],
        "saved": [],
        "files": []
    });
    publish(&p2.mark(), &mark2).unwrap();
    p2.keep_number(7).unwrap();

    let opened2 = f2.trees.reopen_with_branch(KEY, "plain", None).unwrap();
    assert_eq!(opened2["branch"], Value::Null);
    let life2 = p2.life().unwrap();
    assert_eq!(life2.branch, None);
    assert_eq!(life2.opened[0]["branch"], Value::Null);
}
