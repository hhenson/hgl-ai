//! Operator actions run against the local tree and Git commands. Play
//! just this boundary when the kit exercises the service in memory.
use super::*;

pub trait Admin: Send + Sync + 'static {
    fn list(&self) -> Result<Value>;
    fn head(&self, path: &str) -> Result<String>;
    fn remove_place(&self, place: &str) -> Result<()>;
    fn refresh(&self, unit: &str) -> Result<()>;
}

impl Admin for Lane {
    fn list(&self) -> Result<Value> {
        self.tree("list", &[], None)
    }
    fn head(&self, path: &str) -> Result<String> {
        let src = self.cfg.root.join(path).join("src");
        self.git(
            src.to_str().context("invalid tree path")?,
            &["rev-parse", "HEAD"],
        )
    }
    fn remove_place(&self, place: &str) -> Result<()> {
        let result = self.tree("remove", &[place], None)?;
        ensure!(
            result["key"] == place && result["marked"] == true,
            "tree was not removed"
        );
        Ok(())
    }
    fn refresh(&self, unit: &str) -> Result<()> {
        self.refresh_recipe(unit)
    }
}

// Unlike cleanup on task end, an override must never end a build to
// make a tree idle. Tree itself refuses a concurrent acquisition.
pub(super) fn remove_idle(admin: &dyn Admin, host: &str, item: &Value) -> Result<()> {
    ensure!(item["host"] == host, "different host");
    let repo = field(item, "repo")?;
    let issue = item["issue"].as_u64().context("no task")?;
    let place = format!("{host}={repo}={issue}");
    let (key, kind) = match field(item, "kind")? {
        "task" => (place.clone(), "task"),
        "copy" if item["purpose"] == "gate" => (format!("{place}=gate"), "gate"),
        _ => bail!("unknown builder tree"),
    };
    let rows = admin.list()?;
    let mut found = None;
    for row in rows.as_array().context("invalid tree list")? {
        if row["host"] != host || row["task"]["repo"] != repo || row["task"]["issue"] != issue {
            continue;
        }
        ensure!(row["user"].is_null(), "tree in use");
        if row["key"] == key && row["kind"] == kind {
            found = Some(field(row, "path")?);
        }
    }
    let head = admin.head(found.context("no matching tree")?)?;
    ensure!(item["head"] == head, "tree head changed");
    // cmd.tree.remove takes the place key even for its gate tree.
    admin.remove_place(&place)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Listed(Value, Mutex<Vec<String>>);
    impl Admin for Listed {
        fn list(&self) -> Result<Value> {
            Ok(self.0.clone())
        }
        fn head(&self, path: &str) -> Result<String> {
            assert_eq!(path, "work/demo-31-gate");
            Ok("a".repeat(40))
        }
        fn remove_place(&self, place: &str) -> Result<()> {
            self.1.lock().unwrap().push(place.into());
            Ok(())
        }
        fn refresh(&self, _: &str) -> Result<()> {
            unreachable!()
        }
    }

    #[test]
    fn only_the_named_idle_tree_at_the_observed_head_can_be_removed() {
        let mut trees = Listed(
            json!([{"host":"host-a","task":{"repo":"demo","issue":31},
            "path":"work/demo-31-gate","key":"host-a=demo=31=gate","kind":"gate"}]),
            Mutex::default(),
        );
        let mut item = json!({"host":"host-a","repo":"demo","issue":31,
            "kind":"copy","purpose":"gate","head":"b".repeat(40)});
        assert!(remove_idle(&trees, "host-a", &item).is_err());
        item["head"] = "a".repeat(40).into();
        assert!(remove_idle(&trees, "host-b", &item).is_err());
        item["kind"] = "task".into();
        assert!(remove_idle(&trees, "host-a", &item).is_err());
        item["kind"] = "copy".into();
        trees.0[0]["user"] = json!({"kind":"build","build":"20261219-090500-ab12cd"});
        assert!(remove_idle(&trees, "host-a", &item).is_err());
        trees.0[0]["user"] = Value::Null;
        assert!(trees.1.lock().unwrap().is_empty());
        remove_idle(&trees, "host-a", &item).unwrap();
        assert_eq!(trees.1.into_inner().unwrap(), ["host-a=demo=31"]);
    }
}
