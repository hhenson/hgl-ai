//! A roll is judged by the files in the build's record, and later by deploy's copy of them.
use super::*;

pub(super) fn manifest() -> String {
    "name = 'builder'\njob = 'demo'\nplatforms = ['linux-x86_64']\n".into()
}

fn staged(f: &Fleet, file: &str) -> PathBuf {
    f.opts.manifests.join(MAIN).join(file)
}

fn taken(f: &Fleet, file: &str) -> PathBuf {
    f.opts.taken.as_ref().unwrap().join(MAIN).join(file)
}

// The event has no files, so the record can get them after it.
pub(super) async fn record(f: &Fleet, build: &str, files: Value) {
    let h = f.hub("builder");
    let key = format!("doc.builder.build.{build}");
    let mut d = h.doc_get(&key).await.unwrap().unwrap();
    d.value["files"] = files;
    f.check("doc.builder.build.v2", &d.value);
    h.doc_update(&key, d.value, d.revision).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_version_rolls_by_its_record_and_then_by_the_copy() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let text = manifest();
    record(
        &f,
        BUILD,
        json!({"contracts/common/hub.toml":"","units/builder/unit.toml":text}),
    )
    .await;
    // Nobody staged this version. The one before it has only the archive.
    std::fs::remove_file(staged(&f, "builder/unit.toml")).unwrap();
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().version, MAIN);
    let copy = taken(&f, "builder/unit.toml");
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), text);
    assert!(!staged(&f, "builder/unit.toml").exists());
    assert!(!f.opts.taken.as_ref().unwrap().join(OLD).exists());

    // The record no longer has them.
    let h = f.hub("builder");
    let key = format!("doc.builder.build.{BUILD}");
    let mut d = h.doc_get(&key).await.unwrap().unwrap();
    d.value.as_object_mut().unwrap().remove("files");
    h.doc_update(&key, d.value, d.revision).await.unwrap();
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["build"], BUILD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_staged_file_that_differs_from_the_build_holds_the_roll() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    record(&f, BUILD, json!({"units/builder/unit.toml":manifest()})).await;
    let file = staged(&f, "builder/unit.toml");
    std::fs::write(&file, manifest() + "commands = ['more']\n").unwrap();
    let held = |p: &Plan| {
        assert!(p.flight.is_none());
        assert!(p.stalled["builder"].contains("differs"), "{:?}", p.stalled);
    };
    held(&f.tick().await);
    assert!(taken(&f, "builder/unit.toml").exists());
    // Now by the copy.
    held(&f.tick().await);
    std::fs::write(&file, manifest()).unwrap();
    let p = f.tick().await;
    assert!(p.flight.is_some(), "{:?}", p.blocked);
    running.stop().await.unwrap();
}

// Else the staged file would be compared with itself.
#[tokio::test(start_paused = true)]
async fn copies_in_the_archive_hold_the_roll() {
    let (mut f, running) = memory().await;
    f.seed_builder().await;
    record(&f, BUILD, json!({"units/builder/unit.toml":manifest()})).await;
    // The same text as in the record, until the roll is ordered.
    let file = staged(&f, "builder/unit.toml");
    std::fs::write(&file, manifest()).unwrap();
    let p = f.tick().await;
    assert!(p.flight.is_some(), "{:?}", p.blocked);
    std::fs::write(&file, manifest() + "commands = ['more']\n").unwrap();
    f.opts.taken = Some(f.opts.manifests.clone());
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let report = f.report().await;
    let record = &report["units"]["builder"];
    assert_eq!(record["build"], BASE);
    let reason = record["reason"].as_str().unwrap();
    assert!(reason.contains("two directories"), "{reason}");
    running.stop().await.unwrap();
}

// The roots are apart, and only this landing is one directory.
#[tokio::test(start_paused = true)]
async fn a_landing_linked_to_the_archive_holds_the_roll() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    record(&f, BUILD, json!({"units/builder/unit.toml":manifest()})).await;
    let link = f.opts.taken.as_ref().unwrap().join(MAIN);
    std::os::unix::fs::symlink(f.opts.manifests.join(MAIN), &link).unwrap();
    let file = staged(&f, "builder/unit.toml");
    let held = |p: &Plan| {
        assert!(p.flight.is_none());
        assert!(p.stalled["builder"].contains("a link"), "{:?}", p.stalled);
    };
    // It differs from the record, and is not taken for a copy.
    std::fs::write(&file, manifest() + "commands = ['more']\n").unwrap();
    held(&f.tick().await);
    // Nothing is written through the link.
    std::fs::remove_file(&file).unwrap();
    held(&f.tick().await);
    assert!(!file.exists());

    std::fs::remove_file(link).unwrap();
    let p = f.tick().await;
    assert!(p.flight.is_some(), "{:?}", p.blocked);
    assert!(!file.exists() && taken(&f, "builder/unit.toml").exists());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_record_without_the_file_or_with_a_foreign_one_holds_the_roll() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    for (files, why) in [
        (json!({}), "has no units/builder/unit.toml"),
        (
            json!({"units/builder/unit.toml":manifest(),"units/tester/unit.toml":""}),
            "not its own: units/tester/unit.toml",
        ),
    ] {
        record(&f, BUILD, files).await;
        let p = f.tick().await;
        assert!(p.flight.is_none());
        assert!(p.stalled["builder"].contains(why), "{:?}", p.stalled);
        assert!(!taken(&f, "builder/unit.toml").exists());
    }
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_package_is_checked_by_the_release_list_of_its_record() {
    let (f, running) = memory().await;
    let packed =
        json!([{"unit":"builder","version":MAIN,"platform":"linux","arch":"x86_64","build":BUILD}]);
    f.seed_with_package("builder", Some(packed)).await;
    let mut files = json!({});
    for name in ["unit.toml", "release.toml"] {
        let file = staged(&f, "release").join(name);
        files[format!("units/release/{name}")] = json!(std::fs::read_to_string(&file).unwrap());
        std::fs::remove_file(file).unwrap();
    }
    record(&f, PACKAGE, files.clone()).await;
    let p = f.tick().await;
    assert!(p.release.units.contains_key("release"), "{:?}", p.stalled);
    let copy = std::fs::read_to_string(taken(&f, "release/release.toml")).unwrap();
    assert_eq!(files["units/release/release.toml"], copy);
    running.stop().await.unwrap();
}

#[test]
fn the_installer_is_where_install_stages_it_unless_the_host_file_names_it() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("host.toml");
    let load = |more: &str| {
        let text =
            format!("[deploy]\nrepo = 'hgl-ai'\nhost = 'demo'\nhub = ''\ncredential = ''\n{more}");
        std::fs::write(&file, text).unwrap();
        Options::load(&file).unwrap().installer
    };
    let staged = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".local/bin/v3/units/install/bin/hgl-ai-install"));
    assert_eq!(load(""), staged);
    assert_eq!(load("installer = '/other'\n"), Some("/other".into()));
}

#[test]
fn the_copies_are_beside_the_archive_unless_the_host_file_names_them() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("host.toml");
    let load = |more: &str| {
        // An older installation still names the contracts.
        let text = format!(
            "[deploy]\nrepo = 'hgl-ai'\nhost = 'demo'\ncontracts = 'gone'\nhub = ''\ncredential = ''\n{more}"
        );
        std::fs::write(&file, text).unwrap();
        Options::load(&file).unwrap().taken
    };
    assert_eq!(load(""), Some(dir.path().join("manifests-taken")));
    assert_eq!(
        load("manifests = '/base/manifests'\n"),
        Some("/base/manifests-taken".into())
    );
    assert_eq!(
        load("manifests = '/base/manifests'\ntaken = '/other'\n"),
        Some("/other".into())
    );
}
