use super::*;

impl Repo {
    pub(super) fn status(&self, req: Request<'_>, sha: &str) -> Reply {
        assert_eq!(req.method, Method::Get);
        let statuses = self.statuses.get(sha).map_or(&[][..], Vec::as_slice);
        let (from, size) = self.window(req);
        let page = statuses.iter().skip(from).take(size).collect::<Vec<_>>();
        ok(json!({"sha":sha,"statuses":page,"total_count":statuses.len()}))
            .with_header("x-total-count", statuses.len().to_string())
    }
}
