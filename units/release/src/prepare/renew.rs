//! Past a row of a landing that cannot be read (hgl-ai#5029): the run stops and names each, and
//! the operator's `review-renew REPO ROW --at REVISION` of `override.release.v4` puts a new one
//! in its place ([`reviews::renew()`]).

use anyhow::Result;

use super::{Held, Preparer};
use crate::{
    redact::line,
    reviews::{self, Renew, Renewed, Unread, name_of},
    run, way,
};

impl Preparer {
    /// Why the run stops, with every such row of its landings and the commands past them.
    pub(super) async fn past_unread(&self, held: &Held, met: &Unread) -> Result<String> {
        let (run, repo) = (&held.run, &held.run.repo);
        let mut unread = met.clone();
        let changes = run.changes.iter();
        let changes: Vec<_> = changes.map(|c| (c.pr, c.commit.as_str())).collect();
        unread.join(reviews::unread(&self.rows(repo).await?, &changes).await?);
        let renew = unread.rows.iter();
        let renew = renew.map(|(key, at)| format!("`{}`", way::renewing(repo, name_of(key), *at)));
        let renew = renew.collect::<Vec<_>>().join(", ");
        let ends = run::way_past(repo, &held.value);
        Ok(line(&format!(
            "{unread}. Waiting does not mend that, and nothing in it counts. In this order: \
             `{ends}`, {renew}, `hgl-ai release prepare {repo}`. A landing so renewed gets a new \
             issue for its review, and no receipt from before passes it"
        )))
    }

    /// Replace a row that cannot be read, or say why not. An error is the hub's, and the request
    /// is to come again: how far it came is not known.
    pub async fn renew(&self, asked: &Renew<'_>) -> Result<Result<Renewed, String>> {
        let _turn = self.take(asked.repo).await;
        let (hub, repo) = (self.hub.as_ref(), asked.repo);
        let held_up = match self.released(repo) {
            Err(why) => Some(why),
            Ok(_) => run::of(hub, repo).await?.and_then(|doc| {
                // What it waits for still names the old issue.
                let over = doc.run.as_ref().is_ok_and(|run| run.state.over());
                (!over).then(|| {
                    if run::is_tagged_on_forge(repo, &doc.value) {
                        format!(
                            "{repo} has a run that is already tagged on the forge: finish \
                             publication first"
                        )
                    } else {
                        let way = run::way_past(repo, &doc.value);
                        format!("{repo} has a run that is not over: `{way}` ends it first")
                    }
                })
            }),
        };
        reviews::renew(hub, asked, held_up).await
    }
}
