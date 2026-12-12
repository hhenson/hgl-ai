use super::*;

impl Repo {
    pub(super) fn status(&self, req: Request<'_>, sha: &str) -> Reply {
        assert_eq!(req.method, Method::Get);
        let statuses = self.statuses.get(sha).map_or(&[][..], Vec::as_slice);
        let (from, size) = self.window(req);
        let page = statuses.iter().skip(from).take(size).collect::<Vec<_>>();
        ok(json!({"sha":sha,"statuses":page,"total_count":page.len()}))
            .with_header("x-total-count", statuses.len().to_string())
    }
}

#[tokio::test]
async fn combined_status_counts_this_page_in_the_body_and_all_pages_in_the_header() {
    use crate::forge::Forge;
    let fx = Fixture::new(&["alpha"]);
    let main = fx.api.state().main.clone();
    fx.api.set(|r| {
        r.page_size = Some(1);
        r.statuses.insert(
            main.clone(),
            vec![
                json!({"id":1,"context":"build","status":"success"}),
                json!({"id":2,"context":"test","status":"pending"}),
            ],
        );
    });
    for page in [1, 2] {
        let reply = fx
            .get(&format!("commits/{main}/status?limit=50&page={page}"))
            .await;
        assert_eq!(reply.header("x-total-count"), Some("2"));
        let body: Value = serde_json::from_str(&reply.body).unwrap();
        assert_eq!(body["total_count"], 1);
        assert_eq!(body["statuses"][0]["id"], page);
    }
    fx.run(async {
        let f = forge::for_repo(&fx.gh, &fx.s, "alpha").unwrap();
        assert_eq!(f.commit_checks("alpha", &main).await.unwrap().len(), 2);
    })
    .await;
}
