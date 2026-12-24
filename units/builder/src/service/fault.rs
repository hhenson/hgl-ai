//! `evt.builder.fault`: one event for a fault of main (hgl-ai#4453), whichever builds and
//! builders meet it. A build leaves what it met on the disk of its builder (`lane::faults`)
//! and does nothing on the hub for it. The sender of a started builder does the rest:
//! `doc.builder.fault.<repo>.<step>` holds the findings that were told, each with when a
//! build last met it, and the event until the hub has it.
//!
//! No fault is lost, by this order: all that a build met is compared with what was told,
//! then each new finding is counted in an event and known in one write, and only after it
//! does the file go. The list that an event shows is shortened last.
use super::*;
use crate::driver::known::key;
use crate::lane::Met;
use hgl_ai_kit::hub::nats::{MAX_DOC_BYTES, MAX_MESSAGE_BYTES};

const FAULTS: &str = "doc.builder.fault.";
/// The part of a message that the shown findings may take. `total` counts all.
const LISTED: usize = MAX_MESSAGE_BYTES / 4;
/// How many findings the largest document of the hub can hold beside an event: each is its
/// key, a time and their marks. One left out is new again to the next build that meets it.
const KNOWN: usize = (MAX_DOC_BYTES - LISTED - (16 << 10)) / 40;

/// What a document of [`FAULTS`] holds.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Known {
    repo: String,
    /// The key of each finding, with when a build last met it.
    known: BTreeMap<String, i64>,
    /// The body of the event to send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    event: Option<Value>,
}

impl Worker {
    /// Tell what the builds of this host met, at the start and after each that met a fault.
    /// While the hub is away it is tried again, beside the builds.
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
        // First what a builder left on the hub, which can be another one.
        for name in h.doc_keys(FAULTS).await? {
            goes_on(&name, send(h, &name).await)?;
        }
        let lane = self.lane.clone();
        for build in tokio::task::spawn_blocking(move || lane.met_builds()).await?? {
            goes_on(&build, self.tell_build(h, &build).await)?;
        }
        Ok(())
    }

    async fn tell_build(&self, h: &dyn Hub, build: &str) -> Result<()> {
        let (lane, id) = (self.lane.clone(), build.to_owned());
        for met in tokio::task::spawn_blocking(move || lane.met(&id)).await?? {
            self.tell(h, build, &met).await?;
        }
        self.lane.forget_met(build)
    }

    pub(super) async fn tell(&self, h: &dyn Hub, build: &str, met: &Met) -> Result<()> {
        let name = format!("{FAULTS}{}.{}", met.repo, met.step);
        loop {
            // The document has room for one event.
            send(h, &name).await?;
            let old = h.doc_get(&name).await?;
            let mut held = match &old {
                Some(d) => serde_json::from_value(d.value.clone())?,
                None => Known {
                    repo: met.repo.clone(),
                    ..Default::default()
                },
            };
            if held.event.is_some() {
                continue;
            }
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
                held.event = Some(event(build, met, &new));
            }
            if held.known.len() > KNOWN {
                let mut last: Vec<_> = std::mem::take(&mut held.known).into_iter().collect();
                last.sort_by_key(|(_, met)| std::cmp::Reverse(*met));
                held.known = last.into_iter().take(KNOWN).collect();
            }
            let saved = match &old {
                Some(d) => h.doc_update(&name, json!(held), d.revision).await,
                None => h.doc_create(&name, json!(held)).await,
            };
            match saved {
                Ok(_) => return send(h, &name).await,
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
        let Some(body) = held.event.take() else {
            break;
        };
        let id = format!("fault-{}-{}", field(&body, "build")?, field(&body, "step")?);
        let about = About {
            repo: Some(held.repo.clone()),
            ..Default::default()
        };
        let draft = Draft::new("evt.builder.fault", body).v(1).id(id);
        h.publish(draft.about(about)).await?;
        match h.doc_update(name, json!(held), d.revision).await {
            // Another builder wrote it meanwhile: read it again.
            Ok(_) | Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn event(build: &str, met: &Met, new: &[&Value]) -> Value {
    let Met { step, judge, .. } = met;
    let mut size = 0;
    let listed: Vec<_> = new
        .iter()
        .take_while(|f| {
            size += f.to_string().len() + 1;
            size <= LISTED
        })
        .collect();
    let file = new[0]["file"].as_str().unwrap_or_default();
    let at = format!("{:.12}", met.main);
    let (faults, them) = match new.len() {
        1 => (format!("1 fault in main at {at},"), "it"),
        n => (format!("{n} faults in main at {at}, the first"), "them"),
    };
    let text = format!(
        "{step} finds {faults} in {file}, by {judge}. No change is held up by {them}. \
         Check whether main or the rule is wrong"
    );
    let mut body = json!({"step":step,"main":met.main,"build":build,"findings":listed,
        "total":new.len(),"text":crate::redact::single_line(&text, 400)});
    if let Some(program) = &met.program {
        body["program"] = json!(program);
    }
    body
}
