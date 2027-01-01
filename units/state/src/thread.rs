//! The forge's editable pieces, keyed by forge id. A finding is a comment
//! attached to a review, never a second copy in the issue comments.
use super::*;
use serde::{Deserialize, Serialize};
pub const PART_BYTES: usize = 768 * 1024;
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Thread {
    issue: Value,
    pub(super) comments: BTreeMap<u64, Value>,
    reviews: BTreeMap<u64, Value>,
    parts: usize,
    // The issue's comments that were here and are deleted. An edit can come late.
    deleted: BTreeSet<u64>,
}
impl Thread {
    /// Whether an event of this comment was folded here, with no pull request.
    pub fn has_known(&self, id: u64) -> bool {
        self.comments.contains_key(&id) || self.deleted.contains(&id)
    }
    pub fn title(&self) -> Option<&str> {
        self.issue["title"].as_str()
    }
    pub fn fold(&mut self, t: &Task, e: &Event, out: &mut BTreeMap<String, Value>) {
        let b = e.b;
        let mut piece = json!({});
        for field in [
            "author",
            "at",
            "body",
            "cut",
            "revision",
            "title",
            "title_cut",
            "verdict",
        ] {
            let value = e.field(field);
            if !value.is_null() {
                piece[field] = value.clone();
            }
        }
        // Text too large for one message: keep none of it, not even its prefix.
        let size = &e.field("wire_cut")["original_bytes"];
        if size.is_u64() {
            piece["body"] = json!(format!(
                "[state: this text is not shown. It has {size} bytes and is too large \
                 for one message. Read it on the forge.]"
            ));
            piece["wire_cut"] = json!({"original_bytes":size});
            remove(&mut piece, &["cut"]);
        }
        match (e.kind, text(&b["kind"])) {
            ("evt.forge.issue", "issue-opened" | "issue-edited")
                if piece["title"].is_string()
                    || piece["body"].is_string()
                    || piece["author"].is_string() =>
            {
                update(&mut self.issue, piece);
            }
            ("evt.forge.review", "review")
                if piece.get("author").is_some() && e.about.get("head").is_some() =>
            {
                let Some(id) = b["review"].as_u64() else {
                    return;
                };
                piece["id"] = json!(id);
                extend(&mut piece, pick(&e.about, &["pr", "head"]));
                self.reviews.insert(id, piece);
            }
            ("evt.forge.comment", "comment-created" | "comment-edited") => {
                let Some(id) = b["comment"].as_u64() else {
                    return;
                };
                piece["id"] = json!(id);
                extend(&mut piece, pick(&e.about, &["pr"]));
                if e.field("review").is_u64() {
                    piece["review"] = b["review"].clone();
                }
                let thread = e.field("thread");
                if thread.is_object() {
                    piece["thread"] = thread["id"].clone();
                    extend(&mut piece, pick(thread, &["path", "line"]));
                }
                update(self.comments.entry(id).or_default(), piece);
            }
            ("evt.forge.comment", "comment-deleted") => {
                let Some(id) = b["comment"].as_u64() else {
                    return;
                };
                if self.comments.remove(&id).is_some() && e.about["pr"].is_null() {
                    self.deleted.insert(id);
                }
            }
            _ => return,
        }
        self.publish(t, e, out);
    }
    pub(super) fn publish(&mut self, t: &Task, e: &Event, out: &mut BTreeMap<String, Value>) {
        let mut first = t.value();
        if schema::field("doc.state.thread.v2", "issue_text", &self.issue) {
            first["issue_text"] = self.issue.clone();
        }
        let mut size = bytes(&first);
        let mut empty = first.get("issue_text").is_none();
        let mut parts = vec![first];
        let mut reviews = self.reviews.clone();
        let mut comments = Vec::new();
        for v in self.comments.values() {
            // A later edit can supply text for a metadata-only creation.
            // Findings need only text. A standalone comment needs its author too.
            if !v["body"].is_string() {
                continue;
            }
            if let Some(id) = v["review"].as_u64() {
                if let Some(review) = reviews.get_mut(&id) {
                    let mut finding = v.clone();
                    // The review names the pull request.
                    remove(&mut finding, &["review", "pr"]);
                    push(review, "findings", finding);
                }
            } else if v["author"].is_string() {
                comments.push(v.clone());
            }
        }
        for (field, pieces) in [
            ("comments", comments),
            (
                "reviews",
                reviews.into_values().flat_map(review_parts).collect(),
            ),
        ] {
            for piece in pieces {
                let n = bytes(&piece) + 1;
                // An item too large for any part stands alone, with no
                // empty part before it.
                if !empty && size + n > PART_BYTES {
                    parts.push(t.value());
                    size = 0;
                }
                push(parts.last_mut().unwrap(), field, piece);
                size += n;
                empty = false;
            }
        }
        let key = format!("doc.state.thread.{}", t.key());
        // An edit or deletion may shrink the thread. Clear and withdraw the old
        // pieces before publishing the shorter count, even for a reader of a part.
        let old = std::mem::replace(&mut self.parts, parts.len());
        parts[0]["parts"] = json!(parts.len());
        parts.resize_with(old.max(parts.len()), || {
            let mut part = t.value();
            part["withdrawn"] = json!(true);
            part
        });
        for (i, mut part) in parts.into_iter().enumerate() {
            part["folded"] = e.folded.clone();
            let k = if i == 0 {
                key.clone()
            } else {
                part["part"] = json!(i + 1);
                format!("{key}.{}", i + 1)
            };
            out.insert(k, part);
        }
    }
}
fn bytes(v: &Value) -> usize {
    serde_json::to_vec(v).unwrap().len()
}

// A review can itself span more than one document. Repeat its identity
// on continuation parts, never the text or an earlier finding.
fn review_parts(mut review: Value) -> Vec<Value> {
    let findings = review.as_object_mut().unwrap().remove("findings");
    let identity = pick(&review, &["id", "pr", "head", "author", "verdict"]);
    let mut size = bytes(&review);
    let mut pieces = Vec::new();
    if let Some(Value::Array(findings)) = findings {
        for finding in findings {
            let n = bytes(&finding) + 1;
            if size + n + 16 > PART_BYTES {
                pieces.push(review);
                review = identity.clone();
                size = bytes(&review);
            }
            push(&mut review, "findings", finding);
            size += n;
        }
    }
    pieces.push(review);
    pieces
}
fn push(v: &mut Value, field: &str, item: Value) {
    if v.get(field).is_none() {
        v[field] = json!([]);
    }
    v[field].as_array_mut().unwrap().push(item);
}
// Each text with the marks that go with it.
const TEXTS: [(&str, &[&str]); 2] = [("body", &["cut", "wire_cut"]), ("title", &["title_cut"])];
fn update(v: &mut Value, piece: Value) {
    if v.is_null() {
        *v = piece;
        return;
    }
    if v.get("revision").is_some() && piece.get("revision").is_none() {
        // A delayed opening fills gaps without replacing edited fields.
        for key in ["author", "at", "pr", "review", "thread", "path", "line"] {
            if v.get(key).is_none() {
                extend(v, pick(&piece, &[key]));
            }
        }
        for (key, marks) in TEXTS {
            if v.get(key).is_none() && piece.get(key).is_some() {
                extend(v, pick(&piece, &[key]));
                extend(v, pick(&piece, marks));
            }
        }
        return;
    }
    for (field, marks) in TEXTS {
        if piece.get(field).is_some() {
            remove(v, marks);
        }
    }
    extend(v, piece);
}
