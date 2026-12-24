//! `evt.builder.fault`: one event for a fault of main (hgl-ai#4453), whichever builds and
//! builders meet it. `doc.builder.fault.<repo>.<step>` holds the findings that were told,
//! each with when a build last met it, and the events that the hub does not have yet. A
//! build only writes the document. The sender of a started builder does the rest.
use super::*;
use crate::driver::known::{Fault, Main, key};
use hgl_ai_kit::hub::nats::MAX_MESSAGE_BYTES;

const FAULTS: &str = "doc.builder.fault.";
/// The part of a message that the findings may take. `total` counts the rest.
const LISTED: usize = MAX_MESSAGE_BYTES / 4;

/// What a document of [`FAULTS`] holds.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Known {
    repo: String,
    /// The key of each finding, with when a build last met it.
    known: BTreeMap<String, i64>,
    /// The bodies of the events to send, the oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    events: Vec<Value>,
}

impl Worker {
    /// Keep what the steps of build `r` met in main, for the sender. It is tried once, so
    /// that it holds up no build: the next one that meets the fault keeps it.
    pub(super) async fn keep_faults(&self, h: &dyn Hub, r: &Value, main: &Main) {
        let met = std::mem::take(&mut *main.met.lock().unwrap());
        for fault in &met {
            if let Err(error) = self.keep_fault(h, r, main, fault).await {
                let id = r["id"].as_str().unwrap_or_default();
                tracing::error!(%id, step = %fault.step, %error, "cannot keep a fault of main");
            }
        }
        if !met.is_empty() {
            self.faults.notify_one();
        }
    }

    pub(super) async fn keep_fault(
        &self,
        h: &dyn Hub,
        r: &Value,
        main: &Main,
        fault: &Fault,
    ) -> Result<()> {
        let repo = field(r, "repo")?;
        let name = format!("{FAULTS}{repo}.{}", fault.step);
        loop {
            let old = h.doc_get(&name).await?;
            let mut held = match &old {
                Some(d) => serde_json::from_value(d.value.clone())?,
                None => Known {
                    repo: repo.into(),
                    ..Default::default()
                },
            };
            let now = h.clock().now().timestamp();
            let kept = self.lane.cfg.waits.get().fault_known.as_secs() as i64;
            held.known.retain(|_, met| now - *met < kept);
            let mut new = Vec::new();
            for finding in &fault.findings {
                if held.known.insert(key(finding), now).is_none() {
                    new.push(finding);
                }
            }
            if !new.is_empty() {
                let event = event(field(r, "id")?, main, &fault.step, &new);
                held.events.push(event);
            }
            let saved = match &old {
                Some(d) => h.doc_update(&name, json!(held), d.revision).await,
                None => h.doc_create(&name, json!(held)).await,
            };
            match saved {
                Ok(_) => return Ok(()),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Send what is kept, at the start and after each build that met a fault. While the hub
    /// takes no event it is tried again, beside the builds.
    pub(super) async fn tell_faults(&self, h: &dyn Hub) {
        loop {
            match send_faults(h).await {
                Ok(()) => self.faults.notified().await,
                Err(error) => {
                    tracing::warn!(%error, "a fault of main is told later");
                    self.result_pause(h).await;
                }
            }
        }
    }
}

/// Send the events that any builder kept.
pub(super) async fn send_faults(h: &dyn Hub) -> Result<()> {
    for name in h.doc_keys(FAULTS).await? {
        match send(h, &name).await {
            Err(error) if is_away(&error) => return Err(error),
            // It must not keep the others waiting.
            Err(error) => tracing::error!(%name, %error, "cannot tell a fault of main"),
            Ok(()) => {}
        }
    }
    Ok(())
}

/// An event's id is of the build and the step, so the hub and its readers know it when two
/// builders send it, or one again after a lost answer.
async fn send(h: &dyn Hub, name: &str) -> Result<()> {
    while let Some(d) = h.doc_get(name).await? {
        let mut held: Known = serde_json::from_value(d.value)?;
        if held.events.is_empty() {
            break;
        }
        let body = held.events.remove(0);
        let id = format!("fault-{}-{}", field(&body, "build")?, field(&body, "step")?);
        let about = About {
            repo: Some(held.repo.clone()),
            ..Default::default()
        };
        let draft = Draft::new("evt.builder.fault", body).v(1).id(id);
        h.publish(draft.about(about)).await?;
        match h.doc_update(name, json!(held), d.revision).await {
            // A build or another builder wrote it meanwhile: read it again.
            Ok(_) | Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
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
