use super::*;

#[derive(Default)]
pub(crate) struct Pull {
    pub head: String,
    pub merged: Option<String>,
    pub draft: bool,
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
        if let Some(r) = &self.local {
            return r.head(n);
        }
        let p = &self.pulls[&n];
        match (&self.refs, &p.branch) {
            // A pull request opened through the API follows its branch.
            (Some(refs), Some(branch)) if p.head.is_empty() => refs(branch).unwrap_or_default(),
            _ => p.head.clone(),
        }
    }

    fn pull_json(&self, n: u64) -> Value {
        let p = &self.pulls[&n];
        let main = self.main();
        let head = self.head(n);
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
            // Forgejo marks a pull request whose title has the WIP prefix as a draft.
            "merged": merged.is_some(), "mergeable": true, "draft": p.draft || p.title.starts_with("WIP: "),
            "merge_commit_sha": merged, "title": p.title, "body": p.body.as_deref().unwrap_or("A change."),
            "html_url": format!("{web}/{}/pulls/{n}", self.full),
            "head": {"ref": branch, "sha": head, "repo": {"full_name": self.full}},
            "base": {"ref": "main", "sha": main, "repo": {"full_name": self.full}},
            "labels": self.issue_labels(n), "user": {"login": if self.local.is_some() {"hgl-bot"} else {"octo"}},
            "changed_files": p.files.len(), "additions": stats("additions"), "deletions": stats("deletions"),
            "merged_at": merged.as_ref().map(|_| "2026-12-04T10:00:00Z"),
            "merge_base": self.merge_base(&head),
            "created_at": "2026-12-06T09:00:00Z", "updated_at":"2026-12-06T09:00:00Z",
        })
    }

    pub(super) fn pulls(&mut self, req: Request<'_>, path: &[&str]) -> Reply {
        if path.is_empty() && req.method == Method::Post {
            return self.open_pull(req);
        }
        if path.is_empty() && req.method == Method::Get {
            let state = query(req.url, "state").unwrap_or("open");
            return self.page(
                req,
                self.pulls
                    .iter()
                    .rev()
                    .filter(|(_, p)| match state {
                        "open" => p.merged.is_none(),
                        "closed" => p.merged.is_some(),
                        "all" => true,
                        _ => panic!("unexpected pull state {state}"),
                    })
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
            (Method::Patch, [_]) => {
                let title = req.body.unwrap()["title"].as_str().unwrap().to_owned();
                self.pulls.get_mut(&n).unwrap().title = title;
                ok(self.pull_json(n))
            }
            (Method::Post, [_, "update"]) => {
                self.updates.push(n.to_string());
                ok(json!({}))
            }
            _ => panic!("unexpected pull request {req:?}"),
        }
    }
}

impl Repo {
    /// Forgejo numbers pull requests and issues in one sequence. The new pull request's
    /// head is its branch's tip in `refs`.
    fn open_pull(&mut self, req: Request<'_>) -> Reply {
        let body = req.body.unwrap();
        assert_eq!(body["base"], "main");
        let n = self.issues.keys().max().map_or(1, |n| n + 1);
        let pull = self.pull(n, "");
        pull.title = body["title"].as_str().unwrap().into();
        pull.body = body["body"].as_str().map(str::to_owned);
        pull.branch = Some(body["head"].as_str().unwrap().into());
        Reply::new(201, self.pull_json(n).to_string())
    }
}

impl Fake {
    pub fn merged(&self, n: u64) -> Option<String> {
        self.state().pulls[&n].merged.clone()
    }
}

#[tokio::test]
async fn advancing_main_moves_the_base_tip_but_keeps_the_common_ancestor() {
    use crate::forge::Forge;
    let fx = Fixture::new(&["alpha"]);
    let (head, main) = ("b".repeat(40), "c".repeat(40));
    let original = fx.api.set(|r| {
        let original = r.main.clone();
        r.pull(7, &head);
        r.commit(&main, &original);
        r.main = main.clone();
        original
    });
    let pr: Value = serde_json::from_str(&fx.get("pulls/7").await.body).unwrap();
    assert_eq!(pr["base"]["sha"], main);
    assert_eq!(pr["merge_base"], original);
    fx.run(async {
        let f = forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
        assert!(
            f.pull_diff_stats("alpha", 7, &main, &head)
                .await
                .unwrap()
                .is_empty()
        );
    })
    .await;
}

#[tokio::test]
async fn merged_pulls_remain_discoverable_in_closed_and_all_lists() {
    use crate::forge::Forge;
    let fx = Fixture::new(&["alpha"]);
    let head = "b".repeat(40);
    fx.api.set(|r| {
        r.pull(7, &head).merged = Some("c".repeat(40));
        r.pull(8, &"d".repeat(40));
    });
    fx.run(async {
        let f = forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
        let merged = f.merged_pulls_holding("alpha", &head).await.unwrap();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].number, 7);
        let open = f.open_pulls("alpha").await.unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].number, 8);
    })
    .await;
    for (state, expected) in [("closed", vec![7]), ("all", vec![7, 8])] {
        let reply = fx.get(&format!("pulls?state={state}")).await;
        let list: Vec<Value> = serde_json::from_str(&reply.body).unwrap();
        let mut numbers = list
            .iter()
            .map(|v| v["number"].as_u64().unwrap())
            .collect::<Vec<_>>();
        numbers.sort_unstable();
        assert_eq!(numbers, expected);
    }
}
