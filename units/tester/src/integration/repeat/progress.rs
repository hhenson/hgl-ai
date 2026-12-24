//! Progress that cannot be published leaves the run's outcome alone.
use super::*;

const PROGRESS: &str = "evt.tester.progress";
const CHECK: &str = "artifacts/pack/tests/check";

fn ids(p: &Player) -> Vec<String> {
    events(p, PROGRESS).into_iter().map(|m| m.env.id).collect()
}

/// The ids that a run's progress has, in order and without a gap.
fn numbered(ids: &[String]) -> bool {
    let run = ids[0].strip_suffix("p0").unwrap();
    ids.iter()
        .enumerate()
        .all(|(n, id)| *id == format!("{run}p{n}"))
}

#[tokio::test]
async fn an_unpublished_progress_event_does_not_end_a_passing_run() {
    let e = Examples::new();
    // The program ends only when the test lets it, after the failure is seen.
    let gates = tempfile::tempdir().unwrap();
    let gate = gates.path().join("gate");
    let path = std::ffi::CString::new(gate.to_str().unwrap()).unwrap();
    // SAFETY: a valid path that ends in NUL.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let program = format!(
        "#!/bin/sh\nread line <'{}'\necho 'test unit ... ok'\n",
        gate.display()
    );
    let mut undisturbed = 0;
    // None, one that its retry replaces, and every one.
    for failures in [0, 1, 50] {
        let mut p = Player::new(&e.roots()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let own = BTreeMap::from([(CHECK.to_owned(), program.clone().into_bytes())]);
        let (built, server) = pack_with(&p, own).await;
        for _ in 0..failures {
            p.hub.cut(PROGRESS, 0);
        }
        let hub = cut::Cut::new(p.connect("tester"));
        let (w, mut service) = start_on(hub.clone(), &e, dir.path()).await;
        // Open at both ends, so the line waits for the program and this test
        // waits for neither, also when the program never starts.
        let mut both = std::fs::OpenOptions::new();
        let mut line = both.read(true).write(true).open(&gate).unwrap();
        deliver_build(&mut p, &mut service, &built).await;
        if failures > 0 {
            tokio::select! {
                biased;
                _ = hub.publish_failed.notified() => {}
                _ = w.drained() => panic!("{:?}", events(&p, "evt.tester.not_run")),
            }
        }
        std::io::Write::write_all(&mut line, b"go\n").unwrap();
        w.drained().await;
        drop(line);
        let verdicts = events(&p, "evt.tester.verdict");
        assert_eq!(verdicts.len(), 1, "{:?}", events(&p, "evt.tester.not_run"));
        assert_eq!(verdicts[0].body["status"], "pass");
        assert!(verdicts[0].body["not_run_cause"].is_null());
        let sent = ids(&p);
        match failures {
            0 => undisturbed = sent.len(),
            1 => assert_eq!(sent.len(), undisturbed),
            _ => assert!(sent.is_empty()),
        }
        assert!(sent.is_empty() || numbered(&sent), "{sent:?}");
        server.abort();
    }
    assert!(undisturbed > 1);
}

#[tokio::test]
async fn an_end_still_stops_a_run_whose_progress_is_not_published() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    // The program holds this pipe open for as long as it runs.
    let pipes = tempfile::tempdir().unwrap();
    let held = pipes.path().join("held");
    let path = std::ffi::CString::new(held.to_str().unwrap()).unwrap();
    // SAFETY: a valid path that ends in NUL.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    // A line that never comes. That pipe is inside the step's own workspace.
    let wait = format!(
        "#!/bin/sh\nexec 3>'{}'\necho >&3\nmkfifo never && read line <never\n",
        held.display()
    );
    let own = BTreeMap::from([(CHECK.to_owned(), wait.into_bytes())]);
    let (built, server) = pack_with(&p, own).await;
    for _ in 0..50 {
        p.hub.cut(PROGRESS, 0);
    }
    let hub = cut::Cut::new(p.connect("tester"));
    let (w, mut service) = start_on(hub.clone(), &e, dir.path()).await;
    deliver_build(&mut p, &mut service, &built).await;
    hub.publish_failed.notified().await;
    let started = move || {
        let mut held = std::fs::File::open(held).unwrap();
        std::io::Read::read_exact(&mut held, &mut [0]).unwrap();
        held
    };
    let mut held = tokio::task::spawn_blocking(started).await.unwrap();
    let id = "20261219-101502-3cb902";
    let mut end = fixture(&p, "override.tester.v2", "end.json");
    end["body"]["item"]["id"] = id.into();
    let reply = ask(&mut p, &mut service, "override.tester.v2", &end).await;
    assert_eq!(reply, Reply::done());
    w.drained().await;
    let ended = events(&p, "evt.tester.not_run");
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].body["reason"], "ended");
    assert_eq!(ended[0].body["not_run_cause"], "ended");
    assert!(events(&p, "evt.tester.verdict").is_empty());
    // hgl-ai#3739: the pipe has its end once no process of the step is left.
    let left = move || std::io::Read::read_to_end(&mut held, &mut Vec::new()).unwrap();
    assert_eq!(tokio::task::spawn_blocking(left).await.unwrap(), 0);
    server.abort();
}

#[tokio::test]
async fn a_step_that_the_trigger_leaves_out_is_no_suite_that_remains() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (built, server) = pack(&p).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let mut request = requests::custom(&p, &built);
    request["body"]["steps"] = json!(["unit", "night"]);
    request["body"]["worktree_trigger"] = "full".into();
    request["body"].as_object_mut().unwrap().remove("times");
    let reply = ask(&mut p, &mut service, "req.tester.run.v1", &request).await;
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    w.drained().await;
    let note = &events(&p, "note.test")[0].body;
    assert_eq!(note["steps"][1]["name"], "night");
    assert_eq!(note["steps"][1]["status"], "skipped");
    let left: Vec<_> = events(&p, PROGRESS)
        .iter()
        .map(|m| {
            let fields = m.body["fields"].as_array().unwrap();
            let left = fields.iter().find(|f| f["name"] == "suites_left").unwrap();
            left["value"].as_u64().unwrap()
        })
        .collect();
    assert_eq!(left.first(), Some(&1), "{left:?}");
    assert_eq!(left.last(), Some(&0), "{left:?}");
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}
