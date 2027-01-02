//! Where the coordinator keeps a task's row. The other tests read, change and cut it
//! only through this module, so a change of the place or its form is made here.
use super::{Player, revise};
use hgl_ai_kit::{Ctx, Doc};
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

/// The row of this task, wherever it is.
pub(crate) async fn of(ctx: &Ctx, repo: &str, issue: u64) -> Value {
    of_at(ctx, &pool(ctx).await, repo, issue).await
}

/// The same, with the pool as it was read before.
pub(crate) async fn of_at(ctx: &Ctx, pool: &Doc, repo: &str, issue: u64) -> Value {
    if is_of(&pool.value, repo, issue) {
        return within(&pool.value).clone();
    }
    let doc = ctx.hub.doc_get(&archive(repo, issue)).await.unwrap();
    within(&doc.unwrap().value).clone()
}

fn is_of(doc: &Value, repo: &str, issue: u64) -> bool {
    within(doc)["task"] == json!({"repo":repo,"issue":issue})
}

/// Change the row of the task saved last, as another version would have left it.
pub(crate) async fn edit(p: &Player, edit: impl FnOnce(&mut Value)) {
    edit_pool(p, |pool| edit(&mut pool["row"])).await;
}

pub(crate) async fn edit_pool(p: &Player, edit: impl FnOnce(&mut Value)) {
    revise(p, "coordinator", POOL, edit).await;
}

/// The same where a test may come before the first save.
pub(crate) async fn edit_pool_if_any(ctx: &Ctx, edit: impl FnOnce(&mut Value)) {
    if let Some(mut doc) = find_pool(ctx).await {
        edit(&mut doc.value);
        let saved = ctx.hub.doc_update(POOL, doc.value, doc.revision).await;
        saved.unwrap();
    }
}

pub(crate) async fn delete_pool(p: &Player) {
    let own = p.connect("coordinator");
    let pool = own.doc_get(POOL).await.unwrap().unwrap();
    own.doc_delete(POOL, pool.revision).await.unwrap();
}

/// Change the row of this task in its archive, or else in the pool. It has to be there,
/// and the pool may not hold a task that is to be archived.
pub(crate) async fn edit_in(
    p: &Player,
    archived: bool,
    (repo, issue): (&str, u64),
    edit: impl FnOnce(&mut Value),
) {
    let own = p.connect("coordinator");
    let pool = own.doc_get(POOL).await.unwrap().unwrap();
    assert_eq!(is_of(&pool.value, repo, issue), !archived, "{repo}#{issue}");
    let key = if archived {
        archive(repo, issue)
    } else {
        POOL.into()
    };
    revise(p, "coordinator", &key, |doc| {
        assert!(is_of(doc, repo, issue), "{key} {repo}#{issue}");
        edit(&mut doc["row"]);
    })
    .await;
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

async fn decode_doc(hub: &dyn hgl_ai_kit::Hub, value: Value) -> Value {
    if let Some(inline) = value.get("inline").filter(|v| !v.is_null()) {
        return inline.clone();
    }
    if let Some(parts) = value
        .get("parts")
        .and_then(Value::as_array)
        .filter(|p| !p.is_empty())
    {
        let mut text = String::new();
        for part in parts {
            let key = part.as_str().unwrap();
            let doc = hub.doc_get(key).await.unwrap().unwrap();
            text.push_str(doc.value.as_str().unwrap());
        }
        return serde_json::from_str(&text).unwrap();
    }
    value
}

/// Every open task currently in the pool or its archives, as `wait::Item`s.
pub(crate) async fn open_items(hub: &dyn hgl_ai_kit::Hub) -> Vec<hgl_ai_kit::wait::Item> {
    let mut seen = std::collections::BTreeMap::<(String, u64), bool>::new();
    for key in hub.doc_keys(ARCHIVES).await.unwrap() {
        let Some(doc) = hub.doc_get(&key).await.unwrap() else {
            continue;
        };
        if doc.is_deleted() {
            continue;
        }
        let val = decode_doc(hub, doc.value).await;
        let row = within(&val);
        if let (Some(repo), Some(issue)) =
            (row["task"]["repo"].as_str(), row["task"]["issue"].as_u64())
        {
            let ended = row["work"]["ended"].as_bool().unwrap_or(false);
            seen.insert((repo.to_owned(), issue), ended);
        }
    }
    if let Some(doc) = hub.doc_get(POOL).await.unwrap().filter(|d| !d.is_deleted()) {
        let val = decode_doc(hub, doc.value).await;
        let row = within(&val);
        if let (Some(repo), Some(issue)) =
            (row["task"]["repo"].as_str(), row["task"]["issue"].as_u64())
        {
            let ended = row["work"]["ended"].as_bool().unwrap_or(false);
            seen.insert((repo.to_owned(), issue), ended);
        }
    }
    seen.into_iter()
        .filter(|(_, ended)| !ended)
        .map(|((repo, issue), _)| hgl_ai_kit::wait::Item::Task { repo, issue })
        .collect()
}
