//! The events of one kind that the consumer does not give: it passed them before that
//! kind was among its filters (#3469). A start reads them in EVT, from the last one
//! that was saved.
use hgl_ai_kit::{EventStep, Hub, HubError, Message, Place, Revision, hub::EVENTS};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct Missed {
    kind: &'static str,
    /// The document that says how far the events are saved.
    through: &'static str,
    /// What it means that events were gone, for the log and the health check.
    risk: &'static str,
    /// The first start leaves out what is there already.
    from_now: bool,
    /// The last event that the first start left out.
    left_out: AtomicU64,
    gone: Mutex<Option<Gone>>,
    /// The last event that was read, and the last one to read, while a scan runs.
    at: Mutex<Option<(u64, u64)>>,
}

/// Which kinds a scan reads.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Which {
    All,
    /// Those that no start has read. A standby may read these: the adaptor that works has
    /// no saved place of them, so the two never write the same one.
    New,
}

#[derive(Serialize, Deserialize)]
struct Through {
    /// When the stream was made: another one counts anew.
    stream: String,
    seq: u64,
    /// The last event that the first start left out. 0: none.
    #[serde(default)]
    left_out: u64,
}

/// Places that the start could not read, since EVT no longer holds them.
#[derive(Clone, Copy)]
struct Gone {
    first: u64,
    last: u64,
    events: u64,
}

impl Missed {
    pub fn new(kind: &'static str, through: &'static str, risk: &'static str) -> Self {
        Self {
            kind,
            through,
            risk,
            from_now: false,
            left_out: AtomicU64::new(0),
            gone: Mutex::default(),
            at: Mutex::default(),
        }
    }

    pub fn kind(&self) -> &str {
        self.kind
    }

    /// The first start reads no event from before it.
    pub fn starting_now(mut self) -> Self {
        self.from_now = true;
        self
    }

    /// Whether the first start left this one out. A new consumer still gives it, as does
    /// one that waited while the program was changed.
    pub fn leaves_out(&self, place: &Place) -> bool {
        place.stream == EVENTS && place.seq <= self.left_out.load(Ordering::Relaxed)
    }

    fn lost(&self, first: u64, last: u64) {
        let mut gone = self.gone.lock().unwrap();
        let old = gone.unwrap_or(Gone {
            first,
            last,
            events: 0,
        });
        *gone = Some(Gone {
            first: old.first,
            last,
            events: old.events + last - first + 1,
        });
    }

    /// What the start could not read.
    pub fn gone(&self) -> Option<String> {
        let gone = *self.gone.lock().unwrap();
        let Gone {
            first,
            last,
            events,
        } = gone?;
        Some(format!(
            "{events} events from EVT/{first} to EVT/{last} were gone before the start read \
             them: {}",
            self.risk
        ))
    }

    /// How far a scan is, while one runs.
    pub fn reading(&self) -> Option<String> {
        let (at, last) = (*self.at.lock().unwrap())?;
        Some(format!("reads EVT for {}, at {at} of {last}", self.kind))
    }

    /// The consumer gives the events in order, so all up to this one are saved. If this
    /// is not written, the next start only reads more.
    pub async fn passed(&self, hub: &dyn Hub, place: &Place) {
        let Ok(Some(doc)) = hub.doc_get(self.through).await else {
            return;
        };
        // In a stream that was made again since the start, the old name makes the next
        // start read all of it.
        let Ok(mut through) = serde_json::from_value::<Through>(doc.value) else {
            return;
        };
        // One that is given again, as by an unskip, is an older one.
        if place.stream == EVENTS && place.seq > through.seq {
            through.seq = place.seq;
            let _ = hub
                .doc_update(self.through, json!(through), doc.revision)
                .await;
        }
    }

    /// Read on from the last one that was saved, up to the last event that there is now.
    /// None: the kind is not one of `which`.
    pub async fn scan<'a>(
        &'a self,
        ingress: &'a super::Ingress,
        which: Which,
    ) -> crate::Result<Option<Scan<'a>>> {
        let hub = ingress.hub.as_ref();
        let state = ingress
            .recover("read stream", self.kind, || hub.stream_state(self.kind))
            .await?;
        let stream = state.created.to_rfc3339();
        let saved = ingress.get(self.through).await?;
        if which == Which::New && saved.is_some() {
            return Ok(None);
        }
        let revision = saved.as_ref().map(|doc| doc.revision);
        let (from, left_out) = match saved {
            None if self.from_now => (state.last, state.last),
            saved => saved
                .and_then(|doc| serde_json::from_value::<Through>(doc.value).ok())
                .filter(|through| through.stream == stream)
                .map_or((0, 0), |through| (through.seq, through.left_out)),
        };
        *self.at.lock().unwrap() = Some((from, state.last));
        Ok(Some(Scan {
            ingress,
            renewals: BTreeSet::new(),
            missed: self,
            hub,
            kinds: [self.kind.to_owned()],
            stream,
            revision,
            left_out,
            at: Place::new(EVENTS, from),
            tail: Place::new(EVENTS, state.last),
        }))
    }
}

/// Save the document of an event. One that is there by now was made of the same event, by
/// another adaptor that started at the same time (hgl-ai#7291).
pub(super) async fn create(hub: &dyn Hub, key: &str, value: Value) -> Result<(), HubError> {
    match hub.doc_create(key, value).await {
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(error) => Err(error),
    }
}

pub(super) struct Scan<'a> {
    ingress: &'a super::Ingress,
    renewals: BTreeSet<String>,
    missed: &'a Missed,
    hub: &'a dyn Hub,
    kinds: [String; 1],
    stream: String,
    revision: Option<Revision>,
    left_out: u64,
    at: Place,
    tail: Place,
}

impl Scan<'_> {
    /// Ordinary deliveries must renew before acknowledgement. A scan can
    /// combine all renewals because it commits a single position in finish.
    pub async fn renew(scan: Option<&mut Self>, hub: &dyn Hub, key: &str) -> Result<(), HubError> {
        if let Some(scan) = scan {
            scan.renewals.insert(key.to_owned());
            Ok(())
        } else {
            super::recovery::mark(hub, key).await
        }
    }

    /// The next event of the kind. None: the end is reached.
    pub async fn next(&mut self) -> crate::Result<Option<Message>> {
        loop {
            let step = self
                .ingress
                .recover("read next event", self.missed.kind, || {
                    self.hub.event_next(&self.kinds, &self.at, &self.tail)
                })
                .await?;
            let Some(place) = step.place() else {
                return Ok(None);
            };
            self.at = place.clone();
            *self.missed.at.lock().unwrap() = Some((self.at.seq, self.tail.seq));
            match step {
                EventStep::Event(msg) => return Ok(Some(*msg)),
                EventStep::Gap { first, last } => self.missed.lost(first.seq, last.seq),
                _ => (),
            }
        }
    }

    /// Once all that it gave is saved: the next start reads on from here.
    pub async fn finish(self) -> Result<(), HubError> {
        self.ingress
            .index_batch(
                self.renewals.iter().map(String::as_str).collect(),
                super::recovery::Batch::Renew,
            )
            .await
            .map_err(|err| HubError::Invalid(err.to_string()))?;
        if let Some(gone) = self.missed.gone() {
            tracing::warn!("{gone}");
        }
        let name = self.missed.through;
        let through = json!(Through {
            stream: self.stream,
            seq: self.at.seq,
            left_out: self.left_out,
        });
        let mut left_out = self.left_out;
        match self.revision {
            Some(revision) => {
                self.hub.doc_update(name, through, revision).await?;
            }
            None => match self.hub.doc_create(name, through).await {
                Ok(_) => (),
                // Another adaptor read the kind at the same time and was first. Its place
                // stands for both, with what it left out.
                Err(HubError::Conflict { .. }) => {
                    let saved = self
                        .ingress
                        .get(name)
                        .await
                        .map_err(|err| HubError::Invalid(err.to_string()))?;
                    let saved = saved.and_then(|doc| serde_json::from_value(doc.value).ok());
                    left_out = saved.map_or(0, |through: Through| through.left_out);
                }
                Err(error) => return Err(error),
            },
        }
        self.missed.left_out.store(left_out, Ordering::Relaxed);
        *self.missed.at.lock().unwrap() = None;
        Ok(())
    }
}
