use super::*;

#[derive(Default)]
pub(crate) struct Issue {
    pub title: String,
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

    pub(super) fn closed(&self, n: u64) -> bool {
        let i = &self.issues[&n];
        i.closed || i.closed_at.is_some() || self.pulls.get(&n).is_some_and(|p| p.merged.is_some())
    }

    fn issue_json(&self, n: u64) -> Value {
        let pull = self.pulls.contains_key(&n);
        let i = &self.issues[&n];
        let created = i.created.as_deref().unwrap_or(LONG_AGO);
        json!({"id":n, "number":n, "state":if self.closed(n) {"closed"} else {"open"},
            "title":i.title, "created_at":created,
            "updated_at":i.updated.as_deref().or(i.closed_at.as_deref()).unwrap_or(created),
            "closed_at":i.closed_at, "assignees":[],
            "body":"", "labels": self.issue_labels(n), "user":{"login":"octo"},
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
            (Method::Get, ["issues"]) => self.page(
                req,
                self.issues
                    .keys()
                    .filter(|n| {
                        self.pulls.contains_key(n) == (query(req.url, "type") == Some("pulls"))
                    })
                    .filter(|n| match query(req.url, "state").unwrap_or("open") {
                        "open" => !self.closed(**n),
                        "closed" => self.closed(**n),
                        "all" => true,
                        state => panic!("unexpected issue state {state}"),
                    })
                    .map(|n| self.issue_json(*n))
                    // Forgejo's `since`: the items updated at or after it.
                    .filter(|v| {
                        query(req.url, "since")
                            .is_none_or(|since| v["updated_at"].as_str().unwrap() >= since)
                    })
                    .collect(),
            ),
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
