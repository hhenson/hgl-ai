//! The files of a landed commit that deploy and the hub's rights need, for the record of
//! its artifact build (hgl-ai#4085): the unit's `unit.toml`, each `hub.toml` and, for the
//! release unit, its `release.toml` (`doc.builder.build.v2`, `files`).
use super::Lane;
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;

/// Whether `path` is `contracts/<owner>/hub.toml`.
fn hub_toml(path: &str) -> bool {
    let mut parts = path.split('/');
    parts.next() == Some("contracts")
        && parts.next().is_some()
        && parts.next() == Some("hub.toml")
        && parts.next().is_none()
}

impl Lane {
    /// Each file that commit `head` has of these, by its path, with its whole text.
    pub(super) fn landed_files(
        &self,
        src: &str,
        unit: &str,
        head: &str,
    ) -> Result<BTreeMap<String, String>> {
        let mut own = vec![format!("units/{unit}/unit.toml")];
        if unit == "release" {
            own.push("units/release/release.toml".into());
        }
        let mut args = vec!["--literal-pathspecs", "ls-tree", "-r", "-l", "-z", head];
        args.extend(["--", "contracts"]);
        args.extend(own.iter().map(String::as_str));
        let list = self.git(src, &args)?;
        let mut found = Vec::new();
        for entry in list.split_terminator('\0') {
            let (info, path) = entry.split_once('\t').context("invalid Git entry")?;
            if !hub_toml(path) && !own.iter().any(|p| p == path) {
                continue;
            }
            let info: Vec<_> = info.split_whitespace().collect();
            let [mode, _, object, size] = info[..] else {
                anyhow::bail!("invalid Git entry");
            };
            ensure!(mode.starts_with("100"), "{path} is no file");
            found.push((path, object, size.parse::<usize>()?));
        }
        // Without an object `git show` has the commit.
        if found.is_empty() {
            return Ok(BTreeMap::new());
        }
        // One command for all, since each is a run of cap, over ssh too. It gives the
        // texts one after the other, so the sizes tell where each ends.
        let mut args = vec!["show"];
        args.extend(found.iter().map(|(_, object, _)| *object));
        let out = self.exec.git(src, &args);
        let out = out.map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ensure!(out.ok, "cannot read the files of {head}");
        let mut rest = out.stdout.as_str();
        let mut files = BTreeMap::new();
        for (path, _, size) in found {
            // A text that is not UTF-8 has another length here than in Git.
            let (text, after) = rest
                .split_at_checked(size)
                .with_context(|| format!("cannot read {path} whole"))?;
            files.insert(path.to_owned(), text.to_owned());
            rest = after;
        }
        ensure!(rest.is_empty(), "the files of {head} have other sizes");
        Ok(files)
    }
}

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
