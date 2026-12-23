//! Only the neighbouring commands are played when the kit exercises
//! operator requests against the real worker.
use super::*;

pub trait Admin: Send + Sync + 'static {
    fn remove_place(&self, key: &str) -> Result<Value>;
    fn refresh(&self, repo: &str, unit: &str) -> Result<()>;
}

impl Admin for Lane {
    fn remove_place(&self, key: &str) -> Result<Value> {
        self.settle_place(key)?;
        self.tree("remove", &[key, "--salvage"], None)
    }
    fn refresh(&self, repo: &str, unit: &str) -> Result<()> {
        self.refresh_recipe(repo, unit)
    }
}

impl Worker {
    pub(super) async fn remove_override(&self, item: &Value) -> Result<Changed> {
        let host = field(item, "host")?;
        ensure!(host == self.lane.cfg.host, "different host");
        let key = field(item, "id")?;
        let (owner, place) = key.split_once('=').context("missing place")?;
        ensure!(owner == host, "different key host");
        let (repo, issue) = place
            .split_once('=')
            .map_or((place, None), |(r, i)| (r, Some(i)));
        ensure!(
            hgl_ai_kit::hub::is_repo(repo)
                && issue.is_none_or(|s| !s.is_empty()
                    && s.len() <= 19
                    && !s.starts_with('0')
                    && s.bytes().all(|c| c.is_ascii_digit())),
            "invalid place key"
        );
        // Only tree can atomically check for a user and remove a place.
        // A queued build will find it removed when it tries to take it.
        let admin = self.admin.clone();
        let key = key.to_owned();
        let result = tokio::task::spawn_blocking(move || admin.remove_place(&key)).await??;
        Ok(Changed {
            before: Some(item.clone()),
            after: Some(result),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Played;
    impl Admin for Played {
        fn remove_place(&self, key: &str) -> Result<Value> {
            assert!(matches!(key, "host-a=demo=12" | "host-a=demo"));
            Ok(json!({"key":key,"marked":true}))
        }
        fn refresh(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
    }
    async fn worker(root: &std::path::Path) -> Worker {
        let cfg = serde_json::from_value(json!({"host":"host-a","root":root,"contracts":"unused",
            "tree":root.join("tree"),"checks":"unused","toolchain":"example"}))
        .unwrap();
        Worker::new(Lane::new(cfg).await.unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_whole_place_on_this_host_reaches_tree() {
        let temp = tempfile::tempdir().unwrap();
        let worker = worker(temp.path()).await.with_admin(Arc::new(Played));
        for item in [
            json!({"host":"host-b","id":"host-b=demo=12"}),
            json!({"host":"host-b","id":"host-a=demo=12"}),
            json!({"host":"host-a","id":"host-b=demo=12"}),
            json!({"host":"host-a","id":"host-a=demo=12=gate"}),
            json!({"host":"host-a","repo":"demo","issue":12,"kind":"task"}),
            json!({"id":"host-a=demo"}),
        ] {
            assert!(worker.remove_override(&item).await.is_err());
        }
        for key in ["host-a=demo=12", "host-a=demo"] {
            let item = json!({"host":"host-a","id":key});
            let change = worker.remove_override(&item).await.unwrap();
            assert_eq!(change.before, Some(item));
            assert_eq!(change.after, Some(json!({"key":key,"marked":true})));
        }
    }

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
            include_str!(
                "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/already-gone.json"
            ),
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
            include_str!("../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/removed.json"),
            include_str!(
                "../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/already-gone.json"
            ),
            include_str!("../../../../contracts/tree/cmd.tree.remove.v2.examples/ok/in-use.json"),
        ] {
            let ex: Value = serde_json::from_str(example).unwrap();
            fs::write(root.join("remove.json"), ex["result"].to_string()).unwrap();
            fs::write(root.join("remove.exit"), ex["exit"].to_string()).unwrap();
            let outcome = worker.lane.remove_ended_place("host-a=demo=12");
            assert_eq!(
                fs::read_to_string(root.join("removed")).unwrap(),
                "host-a=demo=12\n"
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
}
