//! `evt.builder.fault`: one event for a fault of main (hgl-ai#4453), whichever builds and
//! builders meet it. `doc.builder.fault.<repo>.<step>` holds the findings that were told,
//! each with when a build last met it, and the event until the hub has it.
use super::*;
use crate::driver::known::{Fault, Main, key};
use hgl_ai_kit::hub::{Revision, nats::MAX_MESSAGE_BYTES};

const FAULTS: &str = "doc.builder.fault.";
/// The part of a message that the findings may take. `total` counts the rest.
const LISTED: usize = MAX_MESSAGE_BYTES / 4;

impl Worker {
    /// Tell what the steps of build `r` met in main. It never fails the build: the next one
    /// that meets the fault tells it.
    pub(super) async fn tell_faults(&self, h: &dyn Hub, r: &Value, main: &Main) {
        let met = std::mem::take(&mut *main.met.lock().unwrap());
        let id = r["id"].as_str().unwrap_or_default();
        for fault in &met {
            let told = self.insist(h, id, || self.tell(h, r, main, fault)).await;
            if let Err(error) = told {
                tracing::error!(%id, step = %fault.step, %error, "cannot tell a fault of main");
            }
        }
    }

    /// Send the events that a former start left.
    pub(super) async fn resume_faults(&self, h: &dyn Hub) -> Result<()> {
        for name in h.doc_keys(FAULTS).await? {
            let Some(d) = h.doc_get(&name).await? else {
                continue;
            };
            match send(h, &name, d.value, d.revision).await {
                Err(error) if is_away(&error) => return Err(error),
                // It must not keep a builder from its start.
                Err(error) => tracing::error!(%name, %error, "cannot tell a fault of main"),
                Ok(()) => {}
            }
        }
        Ok(())
    }

    pub(super) async fn tell(
        &self,
        h: &dyn Hub,
        r: &Value,
        main: &Main,
        fault: &Fault,
    ) -> Result<()> {
        let repo = field(r, "repo")?;
        let name = format!("{FAULTS}{repo}.{}", fault.step);
        loop {
            let old = match h.doc_get(&name).await? {
                Some(d) if !d.value["event"].is_null() => {
                    send(h, &name, d.value, d.revision).await?;
                    continue;
                }
                old => old,
            };
            let now = h.clock().now().timestamp();
            let kept = self.lane.cfg.waits.get().fault_known.as_secs() as i64;
            let mut known: BTreeMap<String, i64> = match &old {
                Some(d) => serde_json::from_value(d.value["known"].clone())?,
                None => BTreeMap::new(),
            };
            known.retain(|_, met| now - *met < kept);
            let mut new = Vec::new();
            for finding in &fault.findings {
                if known.insert(key(finding), now).is_none() {
                    new.push(finding);
                }
            }
            let mut value = json!({"known":known});
            if !new.is_empty() {
                value["event"] = event(field(r, "id")?, main, &fault.step, &new);
                value["repo"] = repo.into();
            }
            let saved = match &old {
                Some(d) => h.doc_update(&name, value.clone(), d.revision).await,
                None => h.doc_create(&name, value.clone()).await,
            };
            match saved {
                Ok(revision) => return send(h, &name, value, revision).await,
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

fn event(build: &str, main: &Main, step: &str, new: &[&Value]) -> Value {
    let mut size = 0;
    let listed: Vec<_> = new
        .iter()
        .map(|f| {
            let mut own = json!({"rule":f["rule"],"file":f["file"]});
            let message = f["message"].as_str().unwrap_or_default();
            own["message"] = crate::redact::redact(message).into();
            if !f["line"].is_null() {
                own["line"] = f["line"].clone();
            }
            own
        })
        .take_while(|f| {
            size += f.to_string().len();
            size <= LISTED
        })
        .collect();
    let file = new[0]["file"].as_str().unwrap_or_default();
    let (faults, them) = match new.len() {
        1 => ("1 fault in main,".to_owned(), "it"),
        n => (format!("{n} faults in main, the first"), "them"),
    };
    let text = format!(
        "{step} finds {faults} in {file}, by {}. No change is held up by {them}. \
         Check whether main or the rule is wrong",
        main.judge
    );
    let mut body = json!({"step":step,"main":main.now,"build":build,"findings":listed,
        "total":new.len(),"text":crate::redact::single_line(&text, 400)});
    if let Some(program) = &main.program {
        body["program"] = json!(program);
    }
    body
}

/// Send the event that the document holds, if any. Its id is of the build and the step, so the hub
/// and its readers know it when two builders send it, or one again after a lost answer.
async fn send(h: &dyn Hub, name: &str, mut value: Value, revision: Revision) -> Result<()> {
    let body = value["event"].take();
    if body.is_null() {
        return Ok(());
    }
    let id = format!("fault-{}-{}", field(&body, "build")?, field(&body, "step")?);
    let about = About {
        repo: value["repo"].as_str().map(str::to_owned),
        ..Default::default()
    };
    let draft = Draft::new("evt.builder.fault", body).v(1).id(id);
    h.publish(draft.about(about)).await?;
    let held = value.as_object_mut().unwrap();
    held.remove("event");
    held.remove("repo");
    match h.doc_update(name, value, revision).await {
        // Another builder sent it too.
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}
