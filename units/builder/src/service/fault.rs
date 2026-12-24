//! `evt.builder.fault`: one event for a fault of main (hgl-ai#4453), whichever builds and
//! builders meet it. A build saves what it met with its result, in one write (`faults` of
//! its record). The sender of a started builder does the rest: it takes that over into
//! `doc.builder.fault.<repo>.<step>`, which holds the findings that were told, each with
//! when a build last met it, and the events that the hub does not have yet.
use super::*;
use crate::driver::known::{Main, key};
use crate::lane::Landed;
use hgl_ai_kit::hub::nats::MAX_MESSAGE_BYTES;

const FAULTS: &str = "doc.builder.fault.";
/// The part of a record that the findings of one build may take. `total` counts the rest.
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

/// What one step of a build met, as the build's record has it.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Met {
    pub step: String,
    /// The commit of main that has the findings.
    pub main: String,
    pub judge: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<Landed>,
    /// As the event tells them.
    pub findings: Vec<Value>,
    pub total: usize,
}

/// What the steps of a build met in main, for its record.
pub(super) fn met(main: &Main) -> Vec<Met> {
    let met = std::mem::take(&mut *main.met.lock().unwrap());
    let share = LISTED / met.len().max(1);
    let of = |fault: crate::driver::known::Fault| {
        let mut size = 0;
        let findings = fault.findings.iter().map(|f| {
            let message = f["message"].as_str().unwrap_or_default();
            let mut own = json!({"rule":f["rule"],"file":f["file"],
                "message":crate::redact::redact(message)});
            if !f["line"].is_null() {
                own["line"] = f["line"].clone();
            }
            own
        });
        Met {
            step: fault.step,
            main: main.now.clone(),
            judge: main.judge.clone(),
            program: main.program.clone(),
            findings: findings
                .take_while(|f| {
                    size += f.to_string().len();
                    size <= share
                })
                .collect(),
            total: fault.findings.len(),
        }
    };
    met.into_iter().map(of).collect()
}

impl Worker {
    /// Take over what a build of this host met, then send what is to be told, at the start
    /// and after each build that met a fault. While the hub is away it is tried again,
    /// beside the builds.
    pub(super) async fn tell_faults(&self, h: &dyn Hub) {
        loop {
            match self.send_faults(h).await {
                Ok(()) => self.faults.notified().await,
                Err(error) => {
                    tracing::warn!(%error, "a fault of main is told later");
                    self.result_pause(h).await;
                }
            }
        }
    }

    pub(super) async fn send_faults(&self, h: &dyn Hub) -> Result<()> {
        // One that fails for a reason of its own must not keep the others waiting.
        let goes_on = |name: &str, done: Result<()>| match done {
            Err(error) if is_away(&error) => Err(error),
            Err(error) => {
                tracing::error!(%name, %error, "cannot tell a fault of main");
                Ok(())
            }
            Ok(()) => Ok(()),
        };
        let met = self.met.lock().unwrap().clone();
        for id in &met {
            goes_on(id, self.take_faults(h, id).await)?;
            self.met.lock().unwrap().remove(id);
        }
        for name in h.doc_keys(FAULTS).await? {
            goes_on(&name, send(h, &name).await)?;
        }
        Ok(())
    }

    /// The record gives its faults up only once the documents have them. What a stop
    /// between the two leaves is taken over again, and is known then.
    async fn take_faults(&self, h: &dyn Hub, id: &str) -> Result<()> {
        loop {
            let mut d = get(h, id).await?;
            // Its result was not saved, so another build answers for it.
            if pending(&d.value) {
                return Ok(());
            }
            let faults = d.value["faults"].take();
            if faults.is_null() {
                return Ok(());
            }
            for met in serde_json::from_value::<Vec<Met>>(faults)? {
                self.keep_fault(h, field(&d.value, "repo")?, id, &met)
                    .await?;
            }
            d.value.as_object_mut().unwrap().remove("faults");
            match h.doc_update(&d.name, d.value, d.revision).await {
                Ok(_) => return Ok(()),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub(super) async fn keep_fault(
        &self,
        h: &dyn Hub,
        repo: &str,
        build: &str,
        met: &Met,
    ) -> Result<()> {
        let name = format!("{FAULTS}{repo}.{}", met.step);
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
            for finding in &met.findings {
                if held.known.insert(key(finding), now).is_none() {
                    new.push(finding);
                }
            }
            if !new.is_empty() {
                held.events.push(event(build, met, &new));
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

fn event(build: &str, met: &Met, new: &[&Value]) -> Value {
    let Met { step, judge, .. } = met;
    let total = new.len() + (met.total - met.findings.len());
    let file = new[0]["file"].as_str().unwrap_or_default();
    let (faults, them) = match total {
        1 => ("1 fault in main,".to_owned(), "it"),
        n => (format!("{n} faults in main, the first"), "them"),
    };
    let text = format!(
        "{step} finds {faults} in {file}, by {judge}. No change is held up by {them}. \
         Check whether main or the rule is wrong"
    );
    let mut body = json!({"step":step,"main":met.main,"build":build,"findings":new,
        "total":total,"text":crate::redact::single_line(&text, 400)});
    if let Some(program) = &met.program {
        body["program"] = json!(program);
    }
    body
}
