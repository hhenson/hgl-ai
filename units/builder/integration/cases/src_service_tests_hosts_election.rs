#[cfg(all(feature = "integration", feature = "integration-tests"))]
#[tokio::test]
async fn lagging_source_keeps_the_sdk_owner_despite_sibling_affinity() {
    use crate::integration::git;

    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    execution::origin(repo);
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    git(
        b.root.path(),
        &["clone", "-q", repo.to_str().unwrap(), "lagging"],
    );
    fs::write(
        repo.join("units/demo/recipe.toml"),
        format!("{RECIPE}needs=['sdk:compiler']\n"),
    )
    .unwrap();
    let next = repo.join("units/next");
    fs::create_dir(&next).unwrap();
    fs::write(
        next.join("recipe.toml"),
        RECIPE.replace("unit='demo'", "unit='next'"),
    )
    .unwrap();
    fs::write(next.join("unit.toml"), "name='next'\n").unwrap();
    fs::write(next.join("tests.toml"), "").unwrap();
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "land both units"]);
    let head = git(repo, &["rev-parse", "HEAD"]);
    a.checkout(repo, false);
    b.checkout(repo, false);
    let mut current = linux_lane(&a, "other", "compiler").await;
    let mut lagging = linux_lane(&b, "compiler", "other").await;
    current
        .cfg
        .placement_sources
        .insert("demo".into(), repo.display().to_string());
    lagging.cfg.placement_sources.insert(
        "demo".into(),
        b.root.path().join("lagging").display().to_string(),
    );
    let current = Worker::new(current);
    let lagging = Worker::new(lagging);
    let event = sibling_landing(&head);
    let sibling = next_id(&event, "next-linux-x86_64");
    let id = next_id(&event, "demo-linux-x86_64");
    let name = format!("doc.builder.artifact-owner.{id}");
    let h = a.h.as_ref();
    current.handle(a.h.clone(), &event).await.unwrap();
    current.drained().await;
    let row = get(h, &sibling).await.unwrap().value;
    assert_eq!(row["host"], LINUX);
    assert_eq!(row["status"], "pass", "{row}");
    assert_eq!(row["package_present"], true);
    let claim = h.doc_get(&name).await.unwrap().unwrap().value;
    assert_eq!(claim["host"], MAC);
    assert!(claim["submission"].is_null());

    lagging.handle(b.h.clone(), &event).await.unwrap();
    let claim = h.doc_get(&name).await.unwrap().unwrap().value;
    assert_eq!(claim["host"], MAC);
    assert_eq!(claim["submission"]["host"], MAC);
    lagging.drained().await;
    current.resume_artifacts(a.h.clone(), false).await.unwrap();
    let row = get(h, &id).await.unwrap().value;
    assert_eq!(row["host"], MAC);
    assert_eq!(row["status"], "pass", "{row}");
    assert_eq!(memory.writes().iter().filter(|w| w.name == name).count(), 2);
}
