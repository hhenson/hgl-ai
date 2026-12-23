//! A step reads the SDK that it needs, wherever the host has it.
use super::*;

const RECIPE: &[u8] = b"repo='demo'
unit='builder'
[[step]]
name='needs'
run='tests/check needs'
parser='cargo'
needs=['sdk:demo-kit']
[[step]]
name='plain'
run='tests/check plain'
parser='cargo'
";
/// The cap double marks each directory that it is given to read.
const CHECK: &[u8] = b"#!/bin/sh
set -eu
case \"$1\" in
needs) test \"$(cat \"$HGL_SDK_DEMO_KIT/version\")\" = one ;;
plain) test ! -e \"$HGL_SDK_OTHER/granted\" ;;
esac
echo \"test $1 ... ok\"
";

/// Run the pack with `demo-kit` at a link to the SDK, or at nothing.
async fn run(present: bool) -> (Player, tempfile::TempDir) {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let own = BTreeMap::from([
        ("artifacts/pack/tests.toml".into(), RECIPE.to_vec()),
        ("artifacts/pack/tests/check".into(), CHECK.to_vec()),
    ]);
    let (built, server) = pack_with(&p, own).await;
    // The SDKs are beside the tester's root, which a step may not read.
    let sdks = tempfile::tempdir().unwrap();
    let mut lane = lane(dir.path());
    for name in ["demo-kit", "other"] {
        let real = sdks.path().join(format!("{name}-1"));
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("version"), "one").unwrap();
        let link = sdks.path().join(name);
        if present {
            std::os::unix::fs::symlink(&real, &link).unwrap();
        }
        let link = link.display().to_string();
        lane.cfg.sdk.insert(name.into(), link);
    }
    let w = Worker::new(lane);
    let h = p.connect("tester");
    w.start(h.clone()).await.unwrap();
    let mut service = serve(h, &e, &w).await;
    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
    (p, sdks)
}

#[tokio::test]
async fn a_step_is_given_the_sdk_that_it_needs_to_read() {
    let (p, sdks) = run(true).await;
    let verdicts = events(&p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 1, "{:?}", events(&p, "evt.tester.not_run"));
    assert_eq!(verdicts[0].body["status"], "pass", "{}", verdicts[0].body);
    assert_eq!(verdicts[0].body["tests"]["passed"], 2);
    // The real cap marks nothing: there the read itself is the proof.
    let double = std::env::var_os("HGL_AI_TEST_CAP").is_none();
    assert_eq!(sdks.path().join("demo-kit-1/granted").exists(), double);
    assert!(!sdks.path().join("other-1/granted").exists());
}

#[tokio::test]
async fn a_step_whose_sdk_is_gone_is_not_run_and_the_reason_names_it() {
    let (p, sdks) = run(false).await;
    assert!(events(&p, "evt.tester.verdict").is_empty());
    let ended = events(&p, "evt.tester.not_run");
    assert_eq!(ended.len(), 1);
    let body = ended[0].body.to_string();
    assert!(body.contains("needs sdk:demo-kit"), "{body}");
    assert!(!body.contains(sdks.path().to_str().unwrap()), "{body}");
}
