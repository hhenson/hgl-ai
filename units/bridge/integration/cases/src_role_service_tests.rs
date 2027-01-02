/// A process that is really out of files: the start fails, holds none of what it opened, and
/// works once there are files again.
#[tokio::test]
async fn a_start_that_finds_no_file_left_holds_none() {
    let name = "a_start_that_finds_no_file_left_holds_none";
    if !crate::alone(module_path!(), name).await {
        return;
    }
    let program = accounts::Program::new("true".into(), Vec::new());
    let job = Job {
        id: "turn-1".into(),
        turn: json!({"binding":1}),
        request: json!({}),
        delivered: false,
        ready: false,
        read: None,
        tree: None,
        undo: Default::default(),
    };
    let given = nofile::limits().unwrap();
    nofile::set(nofile::Limits { soft: 64, ..given }).unwrap();
    let open = || std::fs::File::open("/dev/null");
    let mut files = Vec::new();
    while let Ok(file) = open() {
        files.push(file);
    }
    // Room for the endpoint and the request file, and none for the command's pipes.
    files.truncate(files.len() - 2);
    let why = launch(&program, &job).await.err().unwrap();
    assert_eq!(why.step, "spawn", "{why}");
    assert_eq!(why.lack(), Some(outage::Lack::Files), "{why}");
    let free: Vec<_> = std::iter::from_fn(|| open().ok()).collect();
    assert_eq!(free.len(), 2);

    drop((free, files));
    let mut launched = launch(&program, &job).await.unwrap();
    assert!(launched.child.wait().await.unwrap().success());
}
