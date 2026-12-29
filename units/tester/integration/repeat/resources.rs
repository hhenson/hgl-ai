use super::*;
use sha2::{Digest, Sha256};

const RECIPE: &str = r#"repo='demo'
unit='builder'
[[step]]
name='fallback'
run='tests/check fallback'
parser='cargo'
needs=['resource:absent', 'resource:bad']
env={ HGL_AI_RESOURCE_BAD='spoof', OMIT='prefix/$HGL_AI_RESOURCE_BAD', ALSO='${HGL_AI_RESOURCE_ABSENT}' }
[[step]]
name='reader'
run='tests/check reader'
parser='cargo'
needs=['resource:support_lib/plain']
env={ SUPPORT='${HGL_AI_RESOURCE_SUPPORT_LIB}' }
[[step]]
name='writer'
run='tests/check writer'
parser='cargo'
needs=['step:reader', 'step:fallback', 'resource:support_lib/plain']
"#;

const PROGRAM: &str = r#"#!/bin/sh
set -eu
case "$1" in
fallback)
    test -z "${HGL_AI_RESOURCE_BAD+x}${HGL_AI_RESOURCE_ABSENT+x}${OMIT+x}${ALSO+x}"
    test -z "${HGL_AI_RESOURCE_SUPPORT_LIB+x}"
    ;;
reader)
    test "$SUPPORT" = "$HGL_AI_RESOURCE_SUPPORT_LIB"
    test "$(cat "$SUPPORT/version")" = one
    ;;
writer)
    dir="$HGL_AI_RESOURCE_SUPPORT_LIB"
    # The cap double marks grants but does not enforce them.
    if test ! -e "$dir/granted"; then
        if (echo new > "$dir/extra"); then exit 0; fi
        test ! -e "$dir/extra"
    fi
    if (echo changed > "$dir/version"); then exit 0; fi
    test "$(cat "$dir/version")" = one
    echo 'write denied and original intact'
    exit 7
    ;;
esac
echo "test $1 ... ok"
"#;

#[tokio::test]
async fn a_resource_is_optional_scoped_to_its_step_and_read_only() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_ustar();
    header.set_size(3);
    header.set_mode(0o644);
    tar.append_data(&mut header, "version", &b"one"[..])
        .unwrap();
    let archive = tar.into_inner().unwrap();
    let good = "artifacts/@resource/support_lib/plain.tar";
    let bad = "artifacts/@resource/bad/plain.tar";
    let digest = hex::encode(Sha256::digest(&archive));
    let own = BTreeMap::from([
        (
            "artifacts/pack/tests.toml".into(),
            RECIPE.as_bytes().to_vec(),
        ),
        (
            "artifacts/pack/tests/check".into(),
            PROGRAM.as_bytes().to_vec(),
        ),
        (good.into(), archive.clone()),
        (bad.into(), archive),
    ]);
    let (built, server) = pack_with(&p, own).await;
    let h = p.connect("builder");
    let id = built["body"]["id"].as_str().unwrap();
    let name = format!("doc.builder.build.{id}");
    let mut doc = h.doc_get(&name).await.unwrap().unwrap();
    let key = "a".repeat(64);
    doc.value["resources"] = json!([
        {"name":"support_lib","mode":"plain","key":key,"status":"taken",
         "artifact":good,"digest":digest},
        {"name":"bad","mode":"plain","key":"b".repeat(64),"status":"made",
         "artifact":bad,"digest":"0".repeat(64)}
    ]);
    h.doc_update(&name, doc.value, doc.revision).await.unwrap();
    let (w, mut service) = start(&p, &e, dir.path()).await;
    deliver_build(&mut p, &mut service, &built).await;
    w.drained().await;
    let verdicts = events(&p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 1, "{:?}", events(&p, "evt.tester.not_run"));
    let id = verdicts[0].body["id"].as_str().unwrap();
    let h = p.connect("tester");
    let name = format!("doc.tester.run.{id}");
    let run = h.doc_get(&name).await.unwrap().unwrap().value;
    let steps = &run["steps"];
    assert_eq!(steps[0]["status"], "pass", "{run}");
    assert_eq!(steps[0]["resources"][0]["reason"], "absent");
    assert_eq!(steps[0]["resources"][1]["reason"], "digest mismatch");
    assert_eq!(steps[1]["status"], "pass", "{run}");
    assert_eq!(steps[1]["resources"][0]["key"], key);
    assert_eq!(steps[2]["status"], "fail", "{run}");
    assert_eq!(steps[2]["exit"], 7);
    let log = |step| w.lane.log(&run, &json!({"step":step})).unwrap();
    let fallback = String::from_utf8(log("fallback")).unwrap();
    assert!(fallback.contains("resource:bad/plain digest mismatch"));
    let writer = String::from_utf8(log("writer")).unwrap();
    assert!(writer.contains("write denied and original intact"));
    service.stop().await.unwrap();
    w.shutdown().await;
    server.abort();
}
