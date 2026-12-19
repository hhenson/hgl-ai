//! The sample unit: a service of about thirty lines. It says each `evt.feed.say` with its
//! greeting, and cannot get past `jam` while it is jammed.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use hgl_ai_kit::{Check, Ctx, Handled, Hub, HubError, Message, Running, Service, Unit, settings};

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default)]
    pub greeting: String,
}

#[derive(Default)]
pub struct Sample {
    pub settings: Settings,
    pub said: Arc<Mutex<Vec<String>>>,
    pub jammed: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl Unit for Sample {
    async fn checks(&self, _: &Ctx) -> Vec<Check> {
        match self.settings.greeting.is_empty() {
            true => vec![Check::fail("greeting", "not set", "set [sample] greeting")],
            false => vec![Check::ok("greeting", "set")],
        }
    }

    async fn handle(&self, _: &Ctx, m: &Message) -> Handled {
        let Some(text) = m.body["text"].as_str().filter(|t| !t.is_empty()) else {
            return Handled::Refused("no text".into());
        };
        if text == "jam" && self.jammed.load(Ordering::SeqCst) {
            return Handled::Stuck("jammed".into());
        }
        let line = format!("{} {text}", self.settings.greeting);
        self.said.lock().unwrap().push(line);
        Handled::Done
    }
}

/// The host's boot that the tests give.
pub const BOOT: &str = "2026-12-18T08:00:12Z";

/// When the binary started, as the tests give it.
pub const STARTED: &str = "2026-12-18T08:01:00Z";

/// Read `[sample]` of the host file and run on `hub`.
pub async fn start(
    hub: Arc<dyn Hub>,
    host_file: &Path,
    mut sample: Sample,
) -> Result<Running, HubError> {
    sample.settings =
        settings::load_from(host_file, "sample").map_err(|e| HubError::Invalid(e.to_string()))?;
    let service = Service::new("sample", env!("CARGO_PKG_VERSION"), hub)
        .boot(BOOT.parse().unwrap(), None)
        .started(STARTED.parse().unwrap());
    service.consume(&["evt.feed.say"]).start(sample).await
}
