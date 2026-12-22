use super::*;

#[derive(Default)]
pub(crate) struct Issue {
    pub title: String,
    pub body: String,
    pub closed: bool,
    pub labels: Vec<u64>,
    pub comments: Vec<Value>,
    pub timeline: Vec<Value>,
    /// RFC 3339 times; the defaults stand for an issue opened and last changed long ago.
    pub created: Option<String>,
    pub updated: Option<String>,
    /// Closed at this time (also closed when `closed` is set).
    pub closed_at: Option<String>,
}

const LONG_AGO: &str = "2026-12-06T09:00:00Z";

impl Repo {
    pub fn issue(&mut self, n: u64) -> &mut Issue {
        self.issues.entry(n).or_default()
    }

    pub(super) fn issue_labels(&self, n: u64) -> Vec<Value> {
        self.issues[&n]
            .labels
            .iter()
            .map(|id| json!({"id":id,"name":self.labels[id]}))
            .collect()
    }

    pub fn set_labels(&mut self, n: u64, names: &[&str]) {
        let ids = names
            .iter()
            .map(|name| {
                if let Some((&id, _)) = self.labels.iter().find(|(_, label)| label == name) {
                    return id;
                }
                self.next += 1;
                self.labels.insert(self.next, (*name).into());
                self.next
            })
            .collect();
        self.issue(n).labels = ids;
    }

    pub(super) fn closed(&self, n: u64) -> bool {
        let i = &self.issues[&n];
        i.closed || i.closed_at.is_some() || self.pulls.get(&n).is_some_and(|p| p.merged.is_some())
    }

    fn updated(&self, n: u64) -> &str {
        let i = &self.issues[&n];
        i.updated
            .as_deref()
            .or(i.closed_at.as_deref())
            .or(i.created.as_deref())
            .unwrap_or(LONG_AGO)
    }

    fn issue_json(&self, n: u64) -> Value {
        let pull = self.pulls.contains_key(&n);
        let i = &self.issues[&n];
        let created = i.created.as_deref().unwrap_or(LONG_AGO);
        json!({"id":n, "number":n, "state":if self.closed(n) {"closed"} else {"open"},
            "title":i.title, "created_at":created,
            "updated_at":self.updated(n),
            "closed_at":i.closed_at, "assignees":[],
            "body":i.body, "labels": self.issue_labels(n), "user":{"login":"octo"},
            "pull_request":pull.then(|| json!({})), "repository":{"full_name":self.full},
            "html_url":format!("https://forge.example.test/{}/issues/{n}",self.full)})
    }

    pub(super) fn issues(&mut self, req: Request<'_>, path: &[&str], login: &str) -> Reply {
        match (req.method, path) {
            (Method::Get, ["labels"]) => self.page(
                req,
                self.labels
                    .iter()
                    .map(|(id, name)| json!({"id":id,"name":name}))
                    .collect(),
            ),
            (Method::Patch, ["labels", id]) => {
                let id = id.parse::<u64>().unwrap();
                let Some(name) = self.labels.get_mut(&id) else {
                    return missing();
                };
                *name = req.body.unwrap()["name"].as_str().unwrap().into();
                ok(json!({"id":id,"name":name}))
            }
            (Method::Get, ["issues"]) => {
                let parse = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap();
                let since = query(req.url, "since").map(parse);
                let items = self
                    .issues
                    .keys()
                    .copied()
                    .filter(|n| match query(req.url, "type") {
                        Some("issues") => !self.pulls.contains_key(n),
                        Some("pulls") => self.pulls.contains_key(n),
                        None => true,
                        other => panic!("unexpected issue type {other:?}"),
                    })
                    .filter(|&n| match query(req.url, "state").unwrap_or("open") {
                        "open" => !self.closed(n),
                        "closed" => self.closed(n),
                        "all" => true,
                        state => panic!("unexpected issue state {state}"),
                    })
                    .filter(|&n| since.is_none_or(|t| parse(self.updated(n)) >= t))
                    .map(|n| self.issue_json(n))
                    .collect();
                self.page(req, items)
            }
            (Method::Post, ["issues"]) => {
                let n = self.issues.keys().chain(self.pulls.keys()).max();
                let n = n.map_or(1, |n| n + 1);
                let field = |name: &str| req.body.unwrap()[name].as_str().unwrap().to_owned();
                let (title, body) = (field("title"), field("body"));
                let issue = self.issue(n);
                (issue.title, issue.body) = (title, body);
                Reply::new(201, self.issue_json(n).to_string())
            }
            (_, ["issues", id, rest @ ..]) => {
                let n = id.parse::<u64>().unwrap();
                let Some(issue) = self.issues.get(&n) else {
                    return missing();
                };
                match (req.method, rest) {
                    (Method::Get, []) => ok(self.issue_json(n)),
                    (Method::Get, ["labels"]) => ok(json!(self.issue_labels(n))),
                    (Method::Post, ["labels"]) => {
                        for name in req.body.unwrap()["labels"].as_array().unwrap() {
                            if let Some((&id, _)) = self
                                .labels
                                .iter()
                                .find(|(_, label)| name.as_str() == Some(label.as_str()))
                                && !self.issues[&n].labels.contains(&id)
                            {
                                self.issue(n).labels.push(id);
                            }
                        }
                        ok(json!(self.issue_labels(n)))
                    }
                    (Method::Delete, ["labels", id]) => {
                        let id = id.parse::<u64>().unwrap();
                        self.issue(n).labels.retain(|&label| label != id);
                        Reply::new(204, "")
                    }
                    (Method::Get, ["timeline"]) => self.page(req, issue.timeline.clone()),
                    (Method::Get, ["comments"]) => self.page(req, issue.comments.clone()),
                    (Method::Post, ["comments"]) => {
                        self.next += 1;
                        let c = json!({"id":self.next,"body":req.body.unwrap()["body"],
                            "user":{"login":login},"created_at":"2026-12-04T10:00:01Z"});
                        self.issue(n).comments.push(c.clone());
                        Reply::new(201, c.to_string())
                    }
                    _ => panic!("unexpected issue request {req:?}"),
                }
            }
            _ => panic!("unexpected request {req:?}"),
        }
    }
}
#[tokio::test]
async fn issue_filters_precede_pagination_and_include_closed_pulls() {
    let fx = Fixture::new(&["alpha"]);
    fx.api.set(|r| {
        r.issue(1).updated = Some("2026-12-04T01:00:00Z".into());
        r.issue(2).closed = true;
        r.pull(3, &"b".repeat(40)).merged = Some("c".repeat(40));
        r.issue(4);
    });
    for (query, expected) in [
        (
            "state=all&type=issues&since=2026-12-05T00:00:00Z&limit=1",
            vec![2],
        ),
        ("state=closed&type=pulls", vec![3]),
        ("state=open&type=issues", vec![1, 4]),
        ("state=all", vec![1, 2, 3, 4]),
    ] {
        let reply = fx.get(&format!("issues?{query}")).await;
        let list: Vec<Value> = serde_json::from_str(&reply.body).unwrap();
        assert_eq!(
            list.iter()
                .map(|v| v["number"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            expected
        );
        for row in list {
            assert_eq!(
                row["state"],
                if matches!(row["number"].as_u64(), Some(2 | 3)) {
                    "closed"
                } else {
                    "open"
                }
            );
        }
    }
}
