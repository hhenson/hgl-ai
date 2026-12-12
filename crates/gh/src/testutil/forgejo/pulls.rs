use super::*;

#[derive(Default)]
pub(crate) struct Pull {
    pub head: String,
    pub merged: Option<String>,
    pub title: String,
    pub body: Option<String>,
    pub branch: Option<String>,
    pub files: Vec<Value>,
    pub diff: String,
}

impl Repo {
    pub fn pull(&mut self, n: u64, head: &str) -> &mut Pull {
        if self.local.is_none() {
            self.parents
                .entry(head.into())
                .or_insert_with(|| vec![self.main.clone()]);
        }
        self.issues.entry(n).or_default();
        self.pulls.insert(
            n,
            Pull {
                head: head.into(),
                title: "A change".into(),
                ..Pull::default()
            },
        );
        self.pulls.get_mut(&n).unwrap()
    }

    pub(super) fn head(&self, n: u64) -> String {
        self.local
            .as_ref()
            .map_or_else(|| self.pulls[&n].head.clone(), |r| r.head(n))
    }

    fn pull_json(&self, n: u64) -> Value {
        let p = &self.pulls[&n];
        let main = self.main();
        let merged = &p.merged;
        let branch = p.branch.clone().unwrap_or_else(|| format!("codex/q{n}"));
        let stats = |field: &str| {
            p.files
                .iter()
                .filter_map(|f| f[field].as_u64())
                .sum::<u64>()
        };
        let web = if self.local.is_some() {
            "https://forge.example.test/forge"
        } else {
            FORGEJO_API.trim_end_matches("/api/v1")
        };
        json!({
            "id": n, "number": n, "state": if merged.is_some() { "closed" } else { "open" },
            "merged": merged.is_some(), "mergeable": true, "draft": false,
            "merge_commit_sha": merged, "title": p.title, "body": p.body.as_deref().unwrap_or("A change."),
            "html_url": format!("{web}/{}/pulls/{n}", self.full),
            "head": {"ref": branch, "sha": self.head(n), "repo": {"full_name": self.full}},
            "base": {"ref": "main", "sha": main, "repo": {"full_name": self.full}},
            "labels": self.issue_labels(n), "user": {"login": if self.local.is_some() {"hgl-bot"} else {"octo"}},
            "changed_files": p.files.len(), "additions": stats("additions"), "deletions": stats("deletions"),
            "merged_at": merged.as_ref().map(|_| "2026-12-04T10:00:00Z"),
            "merge_base": self.local.as_ref().map_or(&main, |r| &r.base),
            "created_at": "2026-12-06T09:00:00Z", "updated_at":"2026-12-06T09:00:00Z",
        })
    }

    pub(super) fn pulls(&mut self, req: Request<'_>, path: &[&str]) -> Reply {
        if path.is_empty() && req.method == Method::Get {
            return self.page(
                req,
                self.pulls
                    .iter()
                    .rev()
                    .filter(|(_, p)| p.merged.is_none())
                    .map(|(n, _)| self.pull_json(*n))
                    .collect(),
            );
        }
        let n = path[0].trim_end_matches(".diff").parse::<u64>().unwrap();
        let Some(p) = self.pulls.get(&n) else {
            return missing();
        };
        match (req.method, path) {
            (Method::Get, [name]) if name.ends_with(".diff") => Reply::new(200, &p.diff),
            (Method::Get, [_]) => ok(self.pull_json(n)),
            (Method::Get, [_, "files"]) => self.page(req, p.files.clone()),
            (Method::Post, [_, "merge"]) => {
                let body = req.body.unwrap();
                assert_eq!(body["Do"], "manually-merged");
                let id = body["MergeCommitID"].as_str().unwrap();
                let local = self.local.as_ref().expect("landing requires local Git");
                if !git::git_ok(&local.forge, &["merge-base", "--is-ancestor", id, "main"]) {
                    return Reply::new(405, r#"{"message":"Wrong commit ID"}"#);
                }
                self.marks += 1;
                self.pulls.get_mut(&n).unwrap().merged = Some(id.into());
                ok(json!({}))
            }
            (Method::Post, [_, "update"]) => {
                self.updates.push(n.to_string());
                ok(json!({}))
            }
            _ => panic!("unexpected pull request {req:?}"),
        }
    }
}

impl Fake {
    pub fn merged(&self, n: u64) -> Option<String> {
        self.state().pulls[&n].merged.clone()
    }
}
