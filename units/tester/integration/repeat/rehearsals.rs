//! A retired rehearsal is still answered: a sound set by its run, others at once.
use super::*;

const RUN: &str = "req.tester.run.v1";

pub(super) async fn store(p: &Player, request: &Value) {
    let mut template = fixture(p, "doc.builder.build.v2", "gate-pass-replaced.json");
    template.as_object_mut().unwrap().remove("replaced");
    for u in request["body"]["set"]["units"].as_array().unwrap() {
        for b in u["builds"].as_array().unwrap() {
            let mut doc = template.clone();
            doc["id"] = b["build"].clone();
            doc["unit"] = u["unit"].clone();
            doc["version"] = u["version"].clone();
            for k in ["platform", "arch"] {
                doc[k] = b[k].clone();
            }
            p.connect("builder")
                .doc_create(
                    &format!("doc.builder.build.{}", b["build"].as_str().unwrap()),
                    doc,
                )
                .await
                .unwrap();
        }
    }
}

#[tokio::test]
async fn only_a_sound_set_is_queued_and_it_ends_as_retired() {
    let e = Examples::new();
    let mut p = Player::new(&e.roots()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let h = p.connect("tester");
    let good = fixture(&p, RUN, "rehearsal.json");
    store(&p, &good).await;
    let (w, mut service) = start(&p, &e, dir.path()).await;
    let edit = |f: &dyn Fn(&mut Value)| {
        let mut set = good["body"]["set"].clone();
        f(&mut set);
        set
    };
    let mac = json!({"platform":"macos","arch":"aarch64","build":"20261218-160500-4c5d6e"});
    let bad = [
        (edit(&|s| s["units"] = json!([])), "no unit"),
        (
            edit(&|s| {
                let twice = s["units"][0].clone();
                s["units"].as_array_mut().unwrap().push(twice)
            }),
            "named twice",
        ),
        (
            edit(&|s| s["units"][0]["builds"] = json!([])),
            "has no build",
        ),
        (
            edit(&|s| {
                let twice = s["units"][0]["builds"][0].clone();
                s["units"][0]["builds"].as_array_mut().unwrap().push(twice)
            }),
            "two builds for one platform",
        ),
        (
            edit(&|s| {
                let builds = s["units"][0]["builds"].as_array_mut().unwrap();
                builds.push(mac.clone())
            }),
            "unit deploy has no build for macos aarch64",
        ),
        (
            edit(&|s| s["deploy"] = s["units"][0]["builds"][0]["build"].clone()),
            "not from a build of deploy",
        ),
        (
            edit(&|s| s["units"][0]["version"] = s["units"][1]["version"].clone()),
            "not of builder at its version",
        ),
        (
            edit(&|s| s["units"][0]["builds"][0]["arch"] = "aarch64".into()),
            "has no build for",
        ),
        (
            edit(&|s| s["units"][0]["builds"][0]["build"] = "20261218-160500-ffffff".into()),
            "",
        ),
    ];
    for (i, (set, why)) in bad.into_iter().enumerate() {
        let mut request = good.clone();
        request["env"]["id"] = format!("bad-{i}").into();
        request["body"]["set"] = set;
        let first = ask(&mut p, &mut service, RUN, &request).await;
        assert_eq!(first.state, State::Refused, "{i}: {first:?}");
        assert!(first.reason.as_ref().unwrap().contains(why), "{first:?}");
        let again = ask(&mut p, &mut service, RUN, &request).await;
        assert_eq!((again.state, again.reason), (first.state, first.reason));
    }
    // The kit keeps its own record of each request, also of a refused one.
    for own in ["doc.tester.run.", "doc.tester.request."] {
        assert!(h.doc_keys(own).await.unwrap().is_empty(), "{own}");
    }

    let reply = ask(&mut p, &mut service, RUN, &good).await;
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    w.drained().await;
    let ended = events(&p, "evt.tester.not_run");
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].body["reason"], "rehearsals retired");
    assert!(events(&p, "evt.tester.verdict").is_empty());
    service.stop().await.unwrap();
    w.shutdown().await;
}
