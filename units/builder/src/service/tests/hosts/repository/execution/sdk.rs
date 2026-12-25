//! hgl-ai#3811: a proof of a whole repository installs the hgraph SDK that its compiler names.
use super::*;
use crate::integration::sdk::{TAG, Upstream, keys};

const FOURTH: &str = "20261218-163500-4c2a23";

/// The recipe of main, with `pins` for its compiler.
fn raise(origin: &Path, pins: &str) -> String {
    let recipe = format!(
        "repo='{STD}'\nunit='repository'\n{pins}[[step]]\nname='compile'\n\
         needs=['sdk:hgraph-sdks','sdk:hgraph-deps','git:compiler']\n\
         run='cat \"$HGL_SDK_HGRAPH_SDKS/hgraph-sdk-$HGL_AI_HGRAPH_TAG/installer\"'\n"
    );
    write(origin, "recipe.toml", &recipe);
    commit(origin, "raise the compiler")
}

#[tokio::test]
async fn a_proof_installs_a_missing_sdk_by_the_activated_recipe_alone() {
    let place = tempfile::tempdir().unwrap();
    let place = place.path().canonicalize().unwrap();
    let (memory, _) = fleet();
    let mut site = Site::new(&memory, LINUX).await;
    let mut cfg = site.worker.lane.cfg.clone();
    let upstream = Upstream::new(&place, &cfg.root);
    let sdk = place.join("sdk");
    (cfg.sdk, cfg.git_urls) = (keys(&sdk), upstream.urls.clone());
    let mut lane = Lane::for_shell(cfg).await.unwrap();
    lane.arch = site.worker.lane.arch.clone();
    let local = Local::new(lane.cfg.root.clone(), keys(&sdk), Default::default());
    lane.exec = Arc::new(local.on_platform(Platform::Linux));
    site.worker = Worker::new(lane);

    let origin = place.join(STD);
    let steps = "[[step]]\nname='unit'\nrun='true'\n";
    write(
        &origin,
        "tests.toml",
        &format!("repo='{STD}'\nunit='repository'\n{steps}"),
    );
    git(&origin, &["init", "-q", "-b", "main"]);
    let first = raise(&origin, &upstream.release(TAG, "first"));
    let key = format!("{LINUX}={STD}=12");
    let step = |row: &Value| {
        let dir = site.worker.lane.log_dir(field(row, "id").unwrap()).unwrap();
        fs::read_to_string(dir.join("compile.log")).unwrap()
    };

    // Nothing was activated: neither the change nor the base that it names is a permission.
    site.give(&origin, STD, &key, &first);
    let row = site
        .build(json!({"request":{"body":ask(STD, FIRST, &first)}}))
        .await;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(
        row["reason"],
        format!(
            "sdk:hgraph-sdks: no marked SDK for {TAG} and no active recipe authorizes installation"
        )
    );
    assert!(!sdk.exists());

    site.activate(&origin, STD, &first).await;
    site.give(&origin, STD, &key, &first);
    let row = site
        .build(json!({"request":{"body":ask(STD, SECOND, &first)}}))
        .await;
    assert_eq!(row["status"], "pass", "{row}");
    assert_eq!(step(&row), "first\n");

    // The compiler of this gate names a newer release. The activated installer makes it.
    let base = raise(&origin, &upstream.release("2.3.4", "second"));
    git(&origin, &["switch", "-qc", "topic"]);
    write(&origin, "README.md", "change\n");
    let head = commit(&origin, "change");
    git(&origin, &["switch", "-q", "main"]);
    git(&origin, &["merge", "-q", "--no-ff", "-m", "gate", "topic"]);
    let merged = git(&origin, &["rev-parse", "HEAD"]);
    site.give(&origin, STD, &key, &merged);
    let gate = gate(STD, THIRD, &head, &base);
    let row = site.build(json!({"request":gate.to_json()})).await;
    assert_eq!(row["status"], "pass", "{row}");
    assert_eq!(step(&row), "first\n");
    assert!(sdk.join("hgraph-sdk-2.3.4").is_dir());

    // The change itself raises the compiler (hgl-ai#4140): its tag, and no installer of its.
    git(&origin, &["switch", "-qC", "topic"]);
    let head = raise(&origin, &upstream.release("3.4.5", "third"));
    git(&origin, &["switch", "-q", "main"]);
    git(&origin, &["merge", "-q", "--no-ff", "-m", "gate", "topic"]);
    let raised = git(&origin, &["rev-parse", "HEAD"]);
    site.give(&origin, STD, &key, &raised);
    let gate = super::gate(STD, FOURTH, &head, &merged);
    let row = site.build(json!({"request":gate.to_json()})).await;
    assert_eq!(row["status"], "pass", "{row}");
    assert_eq!(step(&row), "first\n");
    assert!(sdk.join("hgraph-sdk-3.4.5").is_dir());
}
