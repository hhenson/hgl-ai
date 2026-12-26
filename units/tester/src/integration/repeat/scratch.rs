//! A whole run with its scratch outside the tester's root (hgl-ai#5453).
use super::*;

/// Run the pack, whose one test is `program`, with `scratch` set. What an earlier tester
/// left there is gone after it, and so is what this run had.
async fn run(scratch: &Path, free_gib: u32, program: String) -> Player {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let own = BTreeMap::from([("artifacts/pack/tests/check".into(), program.into_bytes())]);
    let (built, server) = pack_with(&p, own).await;
    let cfg = json!({"host":"test-a","root":dir.path(),
        "scratch":scratch,"scratch_free_gib":free_gib});
    let lane = Lane::new(serde_json::from_value(cfg).unwrap()).unwrap();
    // Without room or without the directory there is nothing to leave.
    let _ = lane.place("20261218-172233-9c04ee");
    let w = Worker::new(lane);
    let h = p.connect("tester");
    w.start(h.clone()).await.unwrap();
    let mut service = serve(h, &e, &w).await;
    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    for own in std::fs::read_dir(scratch).into_iter().flatten() {
        let left = std::fs::read_dir(own.unwrap().path()).unwrap();
        assert_eq!(left.count(), 0, "scratch is left");
    }
    p
}

/// A test that passes only with its `TMPDIR` below `scratch`, or only elsewhere.
fn placed(scratch: &Path, inside: bool) -> String {
    let (there, elsewhere) = if inside { (0, 1) } else { (1, 0) };
    format!(
        "#!/bin/sh\necho 'test unit ... ok'\ntouch \"$TMPDIR/file\"\n\
         case \"$TMPDIR\" in '{}'/*) exit {there} ;; esac\nexit {elsewhere}\n",
        scratch.display()
    )
}

fn passed(p: &Player) {
    let verdicts = events(p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 1, "{:?}", events(p, "evt.tester.not_run"));
    assert_eq!(verdicts[0].body["status"], "pass", "{}", verdicts[0].body);
}

fn not_run(p: &Player, why: &str) {
    assert!(events(p, "evt.tester.verdict").is_empty());
    let ended = events(p, "evt.tester.not_run");
    assert_eq!(ended.len(), 1);
    let body = ended[0].body.to_string();
    assert!(body.contains(why), "{body}");
}

#[tokio::test]
async fn a_run_has_its_scratch_in_the_directory_that_is_set() {
    let at = tempfile::tempdir().unwrap();
    let scratch = at.path().canonicalize().unwrap();
    passed(&run(&scratch, 0, placed(&scratch, true)).await);
}

#[tokio::test]
async fn a_run_has_the_default_where_the_directory_is_missing() {
    let at = tempfile::tempdir().unwrap();
    let scratch = at.path().canonicalize().unwrap().join("memory");
    passed(&run(&scratch, 0, placed(&scratch, false)).await);
    assert!(!scratch.exists());
}

#[tokio::test]
async fn a_run_without_room_is_not_run_and_says_so() {
    let at = tempfile::tempdir().unwrap();
    let scratch = at.path().canonicalize().unwrap();
    let program = placed(&scratch, true);
    not_run(&run(&scratch, u32::MAX, program).await, "has no room");
}

#[tokio::test]
async fn a_test_that_fails_for_want_of_room_is_no_failure_of_the_change() {
    let at = tempfile::tempdir().unwrap();
    let scratch = at.path().canonicalize().unwrap();
    let program = "#!/bin/sh\necho 'write: No space left on device'\nexit 1\n";
    let p = run(&scratch, 0, program.into()).await;
    not_run(&p, "ran out of room");
}
