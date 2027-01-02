/// hgl-ai#3219: a command is kept while the builder serves. Its peers know it at once, not
/// after the next try to free what is kept.
#[cfg(feature = "integration")]
#[tokio::test]
async fn a_kept_command_changes_the_sign_at_once() {
    use crate::exec::record::{Container, Record, Records};
    // A regular beat cannot publish the change while the hub clock stands still.
    let (memory, _) = fleet();
    let linux = Site::new(&memory, LINUX).await;
    let mut cfg = linux.worker.lane.cfg.clone();
    let stub = fs::canonicalize("tests/support/tree").unwrap();
    cfg.tree = cfg.root.join("tree");
    std::os::unix::fs::symlink(stub, &cfg.tree).unwrap();
    fs::write(cfg.root.join("list.json"), "[]").unwrap();
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.exec = linux.worker.lane.exec.clone();
    lane.arch = linux.worker.lane.arch.clone();
    let worker = &Worker::new(lane);
    let h = linux.h.as_ref();
    worker.admit();
    let mut signs = h.doc_watch("doc.builder.sign.host-a").await.unwrap();
    signs.next().await.unwrap().unwrap();
    let (beats, kept) = (worker.beats(h), worker.follow_kept());
    tokio::pin!(beats, kept);
    let mut next = async || {
        tokio::select! {
            sign = signs.next() => sign.unwrap().unwrap().value,
            () = &mut beats => unreachable!(),
            () = &mut kept => unreachable!(),
        }
    };
    assert!(next().await["refuses"].is_null());
    let lane = &worker.lane;
    let records = Records::new(lane.cfg.root.join("records"));
    let keep = |nonce: &str, root: std::path::PathBuf| {
        fs::create_dir_all(&root).unwrap();
        let record = Record {
            nonce: nonce.repeat(32),
            what: "fetch".into(),
            owner: 1,
            container: Container::Session {
                sid: Some(std::process::id()),
                leader: Some(1),
            },
            roots: vec![root.display().to_string()],
            boot: crate::procs::boot_id(),
            slice: None,
        };
        drop(records.create(record).unwrap());
        lane.exec.take_over(&Cancel::default()).unwrap();
    };
    // Tree makes no checkout in the service's own directory.
    keep("a", lane.cfg.root.join("clones/demo"));
    lane.look_new();
    assert!(lane.exec.unsettled() && !lane.refuses());
    keep("b", linux.root.path().join("clone"));
    assert_eq!(next().await["refuses"], true);
    lane.exec.set_aside(&"b".repeat(32)).unwrap();
    assert!(next().await["refuses"].is_null());
}
