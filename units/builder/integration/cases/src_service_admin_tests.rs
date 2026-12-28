#[cfg(feature = "integration")]
#[tokio::test]
async fn removal_records_the_whole_tree_result_or_refuses_with_its_error() {
    use std::{fs, path::Path};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::os::unix::fs::symlink(
        Path::new("tests/support/tree").canonicalize().unwrap(),
        root.join("tree"),
    )
    .unwrap();
    let worker = worker(&root).await;
    let item = json!({"host":"host-a","id":"host-a=demo=12"});
    let (h, m) = asked();
    for example in [
        include_str!(
            "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/removed-with-salvage.json"
        ),
        include_str!(
            "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/removed-with-nothing-to-salvage.json"
        ),
        include_str!("../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/in-use.json"),
        include_str!("../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/already-gone.json"),
    ] {
        let ex: Value = serde_json::from_str(example).unwrap();
        fs::write(root.join("remove.json"), ex["result"].to_string()).unwrap();
        fs::write(root.join("remove.exit"), ex["exit"].to_string()).unwrap();
        let outcome = worker
            .remove_target(h.as_ref(), &m, &item, &json!({"life":70}))
            .await;
        assert_eq!(
            fs::read_to_string(root.join("removed")).unwrap(),
            "host-a=demo=12 --salvage --life 70 --id over\n"
        );
        fs::remove_file(root.join("removed")).unwrap();
        if ex["exit"] == 0 {
            assert_eq!(outcome.unwrap().after.as_ref(), Some(&ex["result"]));
        } else {
            assert_eq!(outcome.unwrap_err().to_string(), ex["result"]["error"]);
        }
    }
    for example in [
        include_str!("../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/removed.json"),
        include_str!("../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/already-gone.json"),
        include_str!("../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/in-use.json"),
    ] {
        let ex: Value = serde_json::from_str(example).unwrap();
        fs::write(root.join("remove.json"), ex["result"].to_string()).unwrap();
        fs::write(root.join("remove.exit"), ex["exit"].to_string()).unwrap();
        let outcome = worker.lane.remove_ended_place("host-a=demo=12", 0);
        assert_eq!(
            fs::read_to_string(root.join("removed")).unwrap(),
            "host-a=demo=12 --life 0\n"
        );
        fs::remove_file(root.join("removed")).unwrap();
        if ex["result"]["code"] == "in-use" {
            assert_eq!(outcome.unwrap_err().to_string(), ex["result"]["error"]);
        } else {
            // A bridge that removed the place first also completed cleanup.
            outcome.unwrap();
        }
    }
}

/// hgl-ai#6569: tree is rolled on its own, so it can be from before the option.
#[cfg(feature = "integration")]
#[tokio::test]
async fn a_tree_without_the_option_for_no_sizes_is_asked_without_it() {
    use std::{fs, os::unix::fs::PermissionsExt as _};
    for (knows, calls) in [
        (true, "list --no-size --json\n"),
        (false, "list --no-size --json\nlist --json\n"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let tree = root.join("tree");
        let refuse = if knows {
            "false"
        } else {
            "[ \"$2\" = --no-size ]"
        };
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nif {refuse}; then echo usage >&2; exit 2; fi\n\
             echo '[{{\"host\":\"host-a\",\"key\":\"host-a=demo=12\",\"life\":70}}]'\n",
            root.join("calls").display()
        );
        fs::write(&tree, script).unwrap();
        fs::set_permissions(&tree, fs::Permissions::from_mode(0o755)).unwrap();
        let places = worker(&root).await.lane.task_places().unwrap();
        assert_eq!(places.len(), 1);
        assert_eq!(fs::read_to_string(root.join("calls")).unwrap(), calls);
    }
}
