#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;
    use crate::integration::git;
    use serde_json::json;
    use std::fs;

    #[tokio::test]
    async fn the_files_are_those_of_the_commit_and_no_others() {
        let place = tempfile::tempdir().unwrap();
        let root = place.path().canonicalize().unwrap();
        let src = root.join("src");
        let write = |path: &str, text: &[u8]| {
            let path = src.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let commit = || {
            git(&src, &["add", "."]);
            git(&src, &["commit", "-m", "files"]);
            git(&src, &["rev-parse", "HEAD"])
        };
        write("README.md", b"none of them\n");
        git(&src, &["init", "-b", "main"]);
        let bare = commit();
        // Two with the same text are one object.
        write("contracts/one/hub.toml", b"same\n");
        write("contracts/two/hub.toml", b"same\n");
        write("contracts/empty/hub.toml", b"");
        write("contracts/hub.toml", b"no owner");
        write("contracts/one/a.examples/hub.toml", b"an example");
        write("contracts/one/a.v1.schema.json", b"{}");
        write("units/demo/unit.toml", b"\n name = 'demo' \n\n");
        write("units/demo/release.toml", b"not the release unit's");
        write("units/release/unit.toml", b"name = 'release'");
        write("units/release/release.toml", b"release = []\n");
        let head = commit();
        write("contracts/one/hub.toml", b"later\n");
        git(&src, &["rm", "-q", "contracts/two/hub.toml"]);
        commit();

        let cfg = json!({"host":"host-a","root":root.join("service"),"tree":"unused",
            "checks":"unused","toolchain":"example"});
        let lane = Lane::for_shell(serde_json::from_value(cfg).unwrap());
        let lane = lane.await.unwrap();
        let files = |unit: &str, head: &str| {
            let files = lane.landed_files(src.to_str().unwrap(), unit, head);
            files.map(|files| json!(files))
        };
        assert_eq!(files("demo", &bare).unwrap(), json!({}));
        let mut all = json!({"contracts/empty/hub.toml":"","contracts/one/hub.toml":"same\n",
            "contracts/two/hub.toml":"same\n","units/demo/unit.toml":"\n name = 'demo' \n\n"});
        assert_eq!(files("demo", &head).unwrap(), all);
        all.as_object_mut().unwrap().remove("units/demo/unit.toml");
        all["units/release/unit.toml"] = "name = 'release'".into();
        all["units/release/release.toml"] = "release = []\n".into();
        assert_eq!(files("release", &head).unwrap(), all);

        write("contracts/one/hub.toml", b"\xff\n");
        assert!(files("demo", &commit()).is_err(), "not UTF-8");
        fs::remove_file(src.join("contracts/one/hub.toml")).unwrap();
        std::os::unix::fs::symlink("a", src.join("contracts/one/hub.toml")).unwrap();
        let link = files("demo", &commit()).unwrap_err();
        assert!(link.to_string().contains("one/hub.toml is no file"));
    }
}
