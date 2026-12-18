use super::*;

impl Repo {
    pub(super) fn reviews(
        &mut self,
        req: Request<'_>,
        n: u64,
        rest: &[&str],
        login: &str,
    ) -> Reply {
        if !self.pulls.contains_key(&n) {
            return missing();
        }
        let reviews = self.reviews.iter().filter(|(p, _, _)| *p == n);
        match (req.method, rest) {
            (Method::Post, []) => {
                let body = req.body.unwrap();
                self.next += 1;
                let mut review = json!({"id":self.next, "state":body["event"],"body":body["body"],
                    "user":{"login":login}, "comments_count":0,"commit_id":body["commit_id"]});
                let mut comment = Value::Null;
                if let Some(inline) = body["comments"].as_array() {
                    assert_eq!(inline.len(), 1);
                    self.next += 1;
                    review["comments_count"] = json!(1);
                    let c = &inline[0];
                    comment = json!({"id": self.next, "path": c["path"], "body": c["body"],
                        "position": c["new_position"], "original_position": 0,
                        "user":{"login":login}, "created_at":"2026-12-04T09:30:00Z",
                        "original_commit_id":body["commit_id"], "commit_id":body["commit_id"]});
                }
                self.reviews.push((n, review.clone(), comment));
                Reply::new(201, review.to_string())
            }
            (Method::Get, []) => {
                let list: Vec<_> = reviews.map(|(_, r, _)| r.clone()).collect();
                if self.reviews_short {
                    return Reply::new(200, json!(list).to_string())
                        .with_header("x-total-count", (list.len() + 1).to_string());
                }
                self.page(req, list)
            }
            (Method::Get, [id, "comments"]) => {
                let id = id.parse::<u64>().unwrap();
                ok(Value::Array(
                    reviews
                        .filter(|(_, r, _)| r["id"] == id)
                        .map(|(_, _, c)| c.clone())
                        .filter(|c| !c.is_null())
                        .collect(),
                ))
            }
            _ => panic!("unexpected review request {req:?}"),
        }
    }
}

impl Fake {
    /// A review with a single inline comment. Returns its comment ID.
    pub fn thread(&self, n: u64, login: &str) -> u64 {
        self.set(|s| {
            let head = s.head(n);
            s.next += 2;
            let review = json!({"id": s.next, "comments_count": 1, "state": "COMMENT",
                "user": {"login": login}, "commit_id": head});
            let comment = json!({"id": s.next + 1, "path": "b.txt", "position": 1,
                "original_position": 0, "body": "Please change this.",
                "user": {"login": login}, "created_at": "2026-12-04T09:00:00Z",
                "original_commit_id": head, "commit_id": head});
            s.reviews.push((n, review, comment));
            s.next + 1
        })
    }
}
