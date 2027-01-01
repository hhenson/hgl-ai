//! Resolve a Ready's input after admission to the checkout queue. Only the
//! selected commit crosses into the gate checkout path.
use super::*;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct Refused(pub String);

#[derive(Debug, thiserror::Error)]
#[error("Ready merge has conflicts")]
pub(crate) struct Conflict(pub Value);

fn files(out: crate::exec::Out) -> Result<Vec<String>> {
    ensure!(out.code == Some(1), "cannot reproduce the merge conflict");
    let mut rows = out
        .stdout
        .trim_start_matches('\u{feff}')
        .split_terminator('\0');
    crate::check_head(rows.next().context("missing conflict tree")?)?;
    let mut paths: Vec<_> = rows.filter(|s| !s.is_empty()).map(String::from).collect();
    ensure!(!paths.is_empty(), "no conflicting files reported");
    paths.sort_unstable();
    paths.dedup();
    paths.truncate(20);
    Ok(paths)
}

impl Lane {
    /// A detached checkout gives us the remote and the pushed head even on
    /// a new host. Never move the author's checkout to discover main.
    fn probe<T>(
        &self,
        r: &Value,
        cancel: &Cancel,
        read: impl FnOnce(&str, &str, &str) -> Result<T>,
    ) -> Result<T> {
        let (id, repo, head) = (field(r, "id")?, field(r, "repo")?, field(r, "head")?);
        let user = json!({"kind":"build","build":id});
        self.taking.lock().unwrap().insert(id.into());
        let (key, result) = self.take_pooled(repo, head, &user, cancel)?;
        ensure!(result["key"] == key, "tree gave another checkout");
        let dir = self.checkout_dir(&result)?;
        self.settle(&dir)?;
        let src = format!("{dir}/src");
        let value = read(&src, repo, head);
        ensure!(
            self.free_at(&key, id, Some(dir), || ())? == Outcome::Freed,
            "cannot release Ready input checkout"
        );
        value
    }

    pub(crate) fn ready_main(&self, r: &Value, cancel: &Cancel) -> Result<Value> {
        self.probe(r, cancel, |src, repo, head| {
            if self.batch_tip(src, head)? {
                return Ok(false.into());
            }
            self.fetch_main(src, repo, cancel)?;
            let main = self.git(src, &["rev-parse", "origin/main"])?;
            crate::check_head(&main)?;
            Ok(main.into())
        })
    }

    pub(super) fn conflict(&self, r: &Value, base: &str, cancel: &Cancel) -> Result<Conflict> {
        self.probe(r, cancel, |src, repo, head| {
            let out = self
                .exec
                .conflict_paths(src, repo, base, head)
                .map_err(|e| anyhow::anyhow!("reading conflicting files: {e:?}"))?;
            Ok(Conflict(
                json!({"head":head,"base_sha":base,"files":files(out)?}),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_paths_are_sorted_distinct_and_bounded() {
        let mut stdout = format!("{}\0z\0a b\0a b\0", "a".repeat(40));
        stdout.extend((0..25).rev().map(|i| format!("x{i:02}\0")));
        let paths = files(crate::exec::Out {
            stdout,
            code: Some(1),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(paths.len(), 20);
        assert_eq!(paths[0], "a b");
        assert_eq!(paths[19], "x18");
    }
}
