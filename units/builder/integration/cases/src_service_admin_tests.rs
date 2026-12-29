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
        let outcome = worker.remove_override(&item).await;
        assert_eq!(
            fs::read_to_string(root.join("removed")).unwrap(),
            "host-a=demo=12 --salvage\n"
        );
        fs::remove_file(root.join("removed")).unwrap();
        if ex["exit"] == 0 {
            assert_eq!(outcome.unwrap().after.as_ref(), Some(&ex["result"]));
        } else {
            assert_eq!(outcome.unwrap_err().to_string(), ex["result"]["error"]);
        }
    }
    for example in [
        include_str!(
            "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/removed-by-its-opening.json"
        ),
        include_str!(
            "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/gone-by-its-opening.json"
        ),
        include_str!(
            "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/other-opening-after-a-later-life.json"
        ),
        include_str!(
            "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/other-opening-after-a-reopening-by-hand.json"
        ),
        include_str!("../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/in-use.json"),
        include_str!("../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/not-on-forge.json"),
    ] {
        let ex: Value = serde_json::from_str(example).unwrap();
        fs::write(root.join("remove.json"), ex["result"].to_string()).unwrap();
        fs::write(root.join("remove.exit"), ex["exit"].to_string()).unwrap();
        let opening = "01kd9m2v7q4e8r5t6y1w3z0abc";
        let holds = || Ok(true);
        let outcome = (worker.lane).remove_opening("host-a=demo=12", opening, "end", holds);
        assert_eq!(
            fs::read_to_string(root.join("removed")).unwrap(),
            "host-a=demo=12\n"
        );
        fs::remove_file(root.join("removed")).unwrap();
        match ex["result"]["code"].as_str() {
            Some("in-use" | "not-on-forge") => {
                assert_eq!(outcome.unwrap_err().to_string(), ex["result"]["error"]);
            }
            Some("other-opening") => {
                assert_eq!(outcome.unwrap(), crate::lane::Removal::Other);
            }
            // A bridge that removed the place first also completed cleanup.
            _ => assert_eq!(outcome.unwrap(), crate::lane::Removal::Gone),
        }
    }
}
