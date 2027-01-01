//! Where the coordinator keeps a task's row. The other tests read, change and cut it
//! only through this module, so a change of the place or its form is made here.
use super::{Player, revise};
use hgl_ai_kit::{Ctx, Doc, Hub};
use serde_json::{Value, json};

/// The document of each save: the places taken, and the row of the task saved last.
pub(crate) const POOL: &str = "doc.coordinator.pool";
/// The gate before a save, and the one after it.
pub(crate) const SAVING: &str = "put:doc.coordinator.pool";
pub(crate) const SAVED: &str = "wrote:doc.coordinator.pool";
/// The call that reads it, as a counting hub names it.
pub(crate) const READ: &str = "doc_get doc.coordinator.pool";
/// The rows of the other tasks are below this prefix.
pub(crate) const ARCHIVES: &str = "doc.coordinator.task.";

pub(crate) fn archive(repo: &str, issue: u64) -> String {
    format!("{ARCHIVES}{repo}.{issue}")
}

/// The row in a document that holds one. It is null in any other.
pub(crate) fn within(doc: &Value) -> &Value {
    &doc["row"]
}

/// The whole document, if there is one.
pub(crate) async fn find_pool(ctx: &Ctx) -> Option<Doc> {
    ctx.hub.doc_get(POOL).await.unwrap()
}

pub(crate) async fn pool(ctx: &Ctx) -> Doc {
    find_pool(ctx).await.unwrap()
}

/// The row of the task saved last.
pub(crate) async fn saved(ctx: &Ctx) -> Value {
    within(&pool(ctx).await.value).clone()
}

/// The document that holds the newest row of this task.
async fn place(hub: &dyn Hub, repo: &str, issue: u64) -> String {
    let pool = hub.doc_get(POOL).await.unwrap().unwrap();
    if within(&pool.value)["task"] == json!({"repo":repo,"issue":issue}) {
        POOL.into()
    } else {
        archive(repo, issue)
    }
}

/// The row of this task, wherever it is.
pub(crate) async fn of(ctx: &Ctx, repo: &str, issue: u64) -> Value {
    let key = place(ctx.hub.as_ref(), repo, issue).await;
    let doc = ctx.hub.doc_get(&key).await.unwrap().unwrap();
    within(&doc.value).clone()
}

/// Change the row of the task saved last, as another version would have left it.
pub(crate) async fn edit(p: &Player, edit: impl FnOnce(&mut Value)) {
    edit_pool(p, |pool| edit(&mut pool["row"])).await;
}

pub(crate) async fn edit_pool(p: &Player, edit: impl FnOnce(&mut Value)) {
    revise(p, "coordinator", POOL, edit).await;
}

/// Change the row of this task, wherever it is.
pub(crate) async fn edit_of(p: &Player, repo: &str, issue: u64, edit: impl FnOnce(&mut Value)) {
    let key = place(p.connect("coordinator").as_ref(), repo, issue).await;
    revise(p, "coordinator", &key, |doc| edit(&mut doc["row"])).await;
}

/// Archive this row, which has no archive yet.
pub(crate) async fn put_archive(p: &Player, row: Value) {
    let task = &row["task"];
    let key = archive(
        task["repo"].as_str().unwrap(),
        task["issue"].as_u64().unwrap(),
    );
    let doc = json!({"revision":1,"row":row});
    p.connect("coordinator")
        .doc_create(&key, doc)
        .await
        .unwrap();
}
