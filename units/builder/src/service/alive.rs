//! Each builder's sign of life. Placement gives no work to a builder without one.
//! Its age is by the hub's own times alone, that of its write and that of the reader's
//! own mark, so no clock of a builder counts.
use super::*;
use crate::waits::{Shown, Waits};
use hgl_ai_kit::{Doc, Revisions, clock::Time, way::Alive};
use std::time::Duration;
use tokio::sync::watch;

#[cfg(test)]
mod tests;

const SIGNS: &str = "doc.builder.sign.";

fn name(host: &str) -> String {
    format!("{SIGNS}{host}")
}

/// Whether the service of `unit` on `host` lives, by its `alive.v1`.
pub(super) async fn service_lives(h: &dyn Hub, unit: &str, host: &str, now: Time) -> Result<bool> {
    let name = format!("doc.{unit}.alive.{host}");
    match h.doc_get(&name).await? {
        Some(sign) => holds(unit, &sign, now),
        None => Ok(false),
    }
}

/// Whether `sign`, an `alive.v1` of `unit`, still holds. It says itself after how many beats
/// it is silent, and three is only the default.
fn holds(unit: &str, sign: &Doc, now: Time) -> Result<bool> {
    let mut contracts = Contracts::built().map_err(anyhow::Error::msg)?;
    if !contracts.check_value("alive.v1", &sign.value).is_empty() {
        return Ok(false);
    }
    let Ok(alive) = serde_json::from_value::<Alive>(sign.value.clone()) else {
        return Ok(false);
    };
    let beats = match sign.value.get("silent_after") {
        None => Some(3),
        Some(beats) => beats.as_i64().filter(|n| *n > 0),
    };
    let end = i64::try_from(alive.every_s)
        .ok()
        .filter(|n| *n > 0)
        .zip(beats)
        .and_then(|(every, beats)| every.checked_mul(beats))
        .and_then(chrono::Duration::try_seconds)
        .and_then(|span| sign.created.checked_add_signed(span));
    Ok(alive.unit == unit
        // The host as its `up.v1` has it, which stands in the name as a key token.
        && Alive::name(unit, &alive.host).is_ok_and(|own| own == sign.name)
        && end.is_some_and(|end| now <= end))
}

/// Why no Windows builder on `host` can answer. It gives the kit's sign of life and none of
/// its own. The hub's time is that of the newest builder's sign or later, as for
/// [`stand_in`]. `None`: it lives, or no other builder's sign shows that it does not.
pub(crate) async fn windows_away(h: &dyn Hub, host: &str) -> Result<Option<String>> {
    let name = Alive::name("builder", host).map_err(anyhow::Error::msg)?;
    let mut now = None;
    for other in h.doc_keys("doc.builder.alive.").await? {
        now = now.max(h.doc_get(&other).await?.map(|sign| sign.created));
    }
    // Read last: a sign that it gave during the reads above is no older than they are.
    let sign = h.doc_get(&name).await?;
    silent(host, sign.as_ref(), now)
}

/// Why the Windows builder of `host` cannot answer, by `sign`, its `alive.v1`. `now` is a time
/// of the hub, or `None` where no other sign gives one.
fn silent(host: &str, sign: Option<&Doc>, now: Option<Time>) -> Result<Option<String>> {
    let Some(sign) = sign else {
        return Ok(Some(format!(
            "the builder of {host} has given no sign of life"
        )));
    };
    let now = now.unwrap_or(sign.created);
    Ok((!holds("builder", sign, now)?).then(|| {
        let seen = hgl_ai_kit::clock::utc_stamp(sign.created);
        format!("the builder of {host} is away: last seen {seen}")
    }))
}

/// Another builder that can act for one whose sign of life may hold no longer.
pub(crate) struct StandIn {
    pub host: String,
    /// The sign of the first one is too old for certain.
    pub gone: bool,
}

/// Who can act for the builder of `host`. The caller may write no mark, and its own clock
/// says nothing of the hub's time, which is only known to be that of the newest sign or
/// later. `None`: no other's sign outlasts the builder's own. So that one still holds, or
/// all have expired: any other that lives would have signed again.
pub(crate) async fn stand_in(h: &dyn Hub, host: &str) -> Result<Option<StandIn>> {
    let mut signs = Vec::new();
    for name in h.doc_keys(SIGNS).await? {
        if let Some(of) = name.strip_prefix(SIGNS)
            && let Some(sign) = h.doc_get(&name).await?
        {
            signs.push((sign.created, of.to_owned()));
        }
    }
    signs.sort_unstable();
    let Some(&(now, _)) = signs.last() else {
        return Ok(None);
    };
    let own = seen(h, host, now).await?;
    // The newest first: it is the least likely to be gone too.
    for (_, other) in signs.into_iter().rev() {
        if other == host {
            continue;
        }
        let its = seen(h, &other, now).await?;
        if its.answers && its.until > own.until {
            return Ok(Some(StandIn {
                host: other,
                gone: !own.answers,
            }));
        }
    }
    Ok(None)
}

/// Delete the sign that an older builder of `host` left at the name which is now the kit's,
/// for `alive.v1` (hgl-ai#4020). The kit writes nothing there before.
pub(super) async fn drop_old(h: &dyn Hub, host: &str) -> Result<()> {
    let name = format!("doc.builder.alive.{host}");
    while let Some(old) = h.doc_get(&name).await? {
        if old.value["holds_secs"].is_null() {
            break;
        }
        match h.doc_delete(&name, old.revision).await {
            Ok(()) => break,
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Held while a sign is written, so that none follows the one that withdraws them.
#[derive(Default)]
pub(super) struct Signs {
    /// The epoch of this start. An earlier start writes no sign over a later one's.
    pub owner: i64,
    /// Recomputed at startup and on recipe activation, reused on every beat.
    installed: Option<Arc<inventory::Installed>>,
    /// The peers can read these recipes by the document of this start.
    shared: bool,
    /// Only the latest activation may finish updating the inventory.
    scan: u64,
    /// The last sign was withdrawn. What still runs here goes on.
    pub(super) withdrawn: bool,
    /// The interval that was in force for that sign. It may not last for a longer one.
    every: Duration,
}

impl Signs {
    /// The repositories whose installed recipes have been shared with peers.
    /// `None` while the scan or share has not completed yet.
    pub(super) fn repos(&self) -> Option<BTreeSet<String>> {
        self.installed
            .as_ref()
            .filter(|_| self.shared)
            .map(|installed| installed.keys().cloned().collect())
    }
}

/// [`give`], by a builder that can make a new checkout.
#[cfg(test)]
pub(super) async fn beat(
    h: &dyn Hub,
    host: &str,
    owner: i64,
    holds: Duration,
    runs: bool,
) -> Result<()> {
    give(h, host, owner, holds, runs, false).await
}

/// `runs`: whether it can run a build now. One that cannot still answers for its own.
/// `refuses`: a former command keeps it from making a new checkout.
#[cfg(test)]
pub(super) async fn give(
    h: &dyn Hub,
    host: &str,
    owner: i64,
    holds: Duration,
    runs: bool,
    refuses: bool,
) -> Result<()> {
    let sign = running_sign(host, owner, holds, runs, refuses);
    owner::post_own(h, &name(host), owner, sign).await
}

fn running_sign(host: &str, owner: i64, holds: Duration, runs: bool, refuses: bool) -> Value {
    let mut sign = json!({"host":host,"owner":owner,"holds_secs":holds.as_secs(),"runs":runs});
    if refuses {
        sign["refuses"] = true.into();
    }
    sign
}

/// The sign of a builder that takes no more requests. It holds no longer, but for `keeps`
/// the builds that still run there are its own.
async fn withdrawn(h: &dyn Hub, host: &str, owner: i64, keeps: Duration) -> Result<()> {
    let mut sign = json!({"host":host,"owner":owner,"holds_secs":0,"runs":false});
    if !keeps.is_zero() {
        sign["keeps_secs"] = keeps.as_secs().into();
    }
    owner::post_own(h, &name(host), owner, sign).await
}

/// [`withdrawn`], again while builds still run here. The sign of a later start stays while it
/// holds: for how long that is. Once it does not, its builder may be gone, and the builds
/// here are still the host's own.
async fn still_ending(
    h: &dyn Hub,
    host: &str,
    owner: i64,
    keeps: Duration,
) -> Result<Option<Duration>> {
    let last = h.doc_get(&name(host)).await?;
    let later = last.and_then(|d| Some((d.value["owner"].as_i64()?, d)));
    let Some((later, d)) = later.filter(|(later, _)| *later > owner) else {
        withdrawn(h, host, owner, keeps).await?;
        return Ok(None);
    };
    if d.value["holds_secs"] != 0 {
        let now = hub_now(h, host).await?;
        let seen = seen(h, host, now).await?;
        if let Some(until) = seen.until.filter(|_| seen.answers) {
            let left = (until - now).to_std().unwrap_or_default();
            return Ok(Some(left.max(Duration::from_secs(1))));
        }
    }
    // Never for a shorter time: that builder can still end builds of its own.
    let keeps = keeps.max(lasts(&d.value, "keeps_secs"));
    let sign = json!({"host":host,"owner":later,"holds_secs":0,"runs":false,
        "keeps_secs":keeps.as_secs()});
    match h.doc_update(&d.name, sign, d.revision).await {
        // The host has given another sign.
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Wait for a sign of a later start that can end before the next look, by waits that this
/// builder does not know: for how long it lasts. One that covers the builds here for as long
/// as this builder's own would, as after [`still_ending`], is none.
///
/// `given` is the watch, kept from one call to the next. A new one begins with the sign that is
/// there, so nothing is missed where it opens late or is lost.
async fn other_sign(
    h: &dyn Hub,
    host: &str,
    given: &mut Option<Revisions>,
    owner: i64,
    keeps: Duration,
) -> Duration {
    loop {
        let Some(signs) = given.as_mut() else {
            match h.doc_watch(&name(host)).await {
                Ok(signs) => *given = Some(signs),
                Err(error) => {
                    tracing::debug!(%error, "cannot watch the sign of this host yet");
                    before_another_watch(h).await;
                }
            }
            continue;
        };
        let Some(Ok(d)) = signs.next().await else {
            *given = None;
            before_another_watch(h).await;
            continue;
        };
        let (holds, kept) = (lasts(&d.value, "holds_secs"), lasts(&d.value, "keeps_secs"));
        let later = d.value["owner"].as_i64().is_some_and(|o| o > owner);
        if later && (!holds.is_zero() || kept < keeps) {
            return holds.max(kept);
        }
    }
}

/// The shortest `waits.alive_every`, so no sign ends before the watch is tried again.
async fn before_another_watch(h: &dyn Hub) {
    let clock = h.clock();
    clock.until(clock.now() + Duration::from_secs(1)).await;
}

/// The time `k` of a sign.
fn lasts(sign: &Value, k: &str) -> Duration {
    let secs = Duration::from_secs(sign[k].as_u64().unwrap_or(0));
    secs.min(crate::waits::MOST_ALIVE_FOR)
}

/// The hub's time now, from a write by the builder of `here`.
pub(super) async fn hub_now(h: &dyn Hub, here: &str) -> Result<Time> {
    let mark = format!("doc.builder.mark.{here}");
    owner::replace(h, &mark, json!({"host":here})).await?;
    Ok(h.doc_get(&mark).await?.context("lost own mark")?.created)
}

/// Why a builder whose executor is lost takes no work, as its peers and itself say it.
pub(super) fn cut_off(host: &str) -> String {
    format!("builder {host} is away: its executor is not connected")
}

/// What a builder's last sign of life says.
#[derive(Debug)]
pub(super) struct Seen {
    last: Option<Time>,
    /// When its sign expires.
    until: Option<Time>,
    /// Until when its builds are its own, by that sign alone.
    keeps: Option<Time>,
    /// Its sign still holds, so it takes requests for what it has.
    pub answers: bool,
    /// It can run a build too.
    pub runs: bool,
    /// But not one that needs a new checkout.
    pub refuses: bool,
}

impl Seen {
    /// What `sign` says at `now`, a time of the hub.
    pub(super) fn of(sign: &Doc, now: Time) -> Self {
        let holds = lasts(&sign.value, "holds_secs");
        let until = sign.created + holds;
        // A withdrawal never holds, even if it was written after the scan that gave us `now`.
        let answers = !holds.is_zero() && now < until;
        Self {
            last: Some(sign.created),
            until: Some(until),
            keeps: Some(until.max(sign.created + lasts(&sign.value, "keeps_secs"))),
            answers,
            runs: answers && sign.value["runs"] == true,
            refuses: sign.value["refuses"] == true,
        }
    }

    /// Whether at `now` its last sign had ended for `grace` or longer. One that never gave a
    /// sign may be older than the signs, so nothing says that it is away.
    fn absent(&self, now: Time, grace: Duration) -> bool {
        self.keeps.is_some_and(|until| now >= until + grace)
    }

    /// Why the builder of `host` takes no work.
    pub(super) fn reason(&self, host: &str) -> String {
        match self.last {
            None => format!("builder {host} is away: it never started"),
            Some(_) if self.answers => cut_off(host),
            Some(last) => format!("builder {host} is away: last seen {}", utc_stamp(last)),
        }
    }
}

/// The builder of `host` at `now`, a time of the hub. Its sign holds for as long as it
/// says.
pub(super) async fn seen(h: &dyn Hub, host: &str, now: Time) -> Result<Seen> {
    let Some(sign) = h.doc_get(&name(host)).await? else {
        return Ok(Seen {
            last: None,
            until: None,
            keeps: None,
            answers: false,
            runs: false,
            refuses: false,
        });
    };
    Ok(Seen::of(&sign, now))
}

/// The other builders that have been away for `grace`, each with the time of its last sign.
/// This writes nothing: the newest sign gives the least that the hub's time can be.
pub(super) async fn absent(
    h: &dyn Hub,
    here: &str,
    grace: Duration,
) -> Result<BTreeMap<String, Time>> {
    let mut signs = Vec::new();
    for name in h.doc_keys(SIGNS).await? {
        if let Some(host) = name.strip_prefix(SIGNS)
            && let Some(sign) = h.doc_get(&name).await?
        {
            signs.push((host.to_owned(), sign.created));
        }
    }
    let Some(now) = signs.iter().map(|(_, at)| *at).max() else {
        return Ok(BTreeMap::new());
    };
    let mut absent = BTreeMap::new();
    for (host, _) in signs {
        let its = seen(h, &host, now).await?;
        if host != here
            && its.absent(now, grace)
            && let Some(last) = its.last
        {
            absent.insert(host, last);
        }
    }
    Ok(absent)
}

/// Whether the builder of `host` is still away for `grace`, by the hub's time now.
pub(super) async fn is_absent(
    h: &dyn Hub,
    here: &str,
    host: &str,
    grace: Duration,
) -> Result<bool> {
    let now = hub_now(h, here).await?;
    Ok(seen(h, host, now).await?.absent(now, grace))
}

/// Whether a request of `kind` only reads what a build left.
pub(super) fn only_reads(kind: &str) -> bool {
    matches!(kind, "req.builder.log" | "req.builder.artifact")
}

impl Worker {
    /// The consumer of this builder's requests has started: give signs of life.
    pub fn admit(&self) {
        self.admits.send_replace(true);
    }

    /// Before that consumer stops: no more signs of life, and the last one holds no longer.
    pub async fn withdraw(&self, h: &dyn Hub) -> Result<()> {
        self.admits.send_replace(false);
        let mut signs = self.signs.lock().await;
        signs.withdrawn = true;
        let waits = self.lane.cfg.waits.get();
        signs.every = waits.alive_every;
        if h.host().is_some() {
            let keeps = self.keeps(&waits);
            withdrawn(h, &self.lane.cfg.host, signs.owner, keeps).await?;
            self.publish_offer(h, &signs).await;
        }
        Ok(())
    }

    /// For how long a withdrawn sign says that the builds here are this host's: its own, and
    /// those that another builder still finishes.
    fn keeps(&self, waits: &Waits) -> Duration {
        if self.active.lock().unwrap().is_empty() && !self.any_beside() {
            return Duration::ZERO;
        }
        waits.alive_for
    }

    /// After the withdrawal, while builds still run here: withdraw the sign anew each time,
    /// so that no peer takes over these builds. A change of the waits does so at once, as the
    /// last sign may not last until a later one. Never returns. `handed`: another builder may
    /// give signs of this host by now, and the first look comes at once.
    async fn beats_while_ending(
        &self,
        h: &dyn Hub,
        changes: &mut watch::Receiver<Shown>,
        handed: bool,
    ) {
        let clock = h.clock();
        let (mut given, mut at_once) = (None, handed);
        loop {
            // Not the interval in force: a change can have come just after the withdrawal.
            let (owner, every) = {
                let signs = self.signs.lock().await;
                let every = match signs.withdrawn {
                    true => signs.every,
                    false => self.lane.cfg.waits.get().alive_every,
                };
                (signs.owner, every)
            };
            let watches = handed && h.host().is_some();
            let host = &self.lane.cfg.host;
            let keeps = self.keeps(&self.lane.cfg.waits.get());
            let due = clock.now() + every;
            if !std::mem::take(&mut at_once) {
                tokio::select! {
                    () = clock.until(due) => {}
                    _ = changes.changed() => {}
                    lasts = other_sign(h, host, &mut given, owner, keeps), if watches => {
                        // Also for the next try, if this look fails.
                        let mut signs = self.signs.lock().await;
                        signs.every = signs.every.min(lasts.max(Duration::from_secs(1)));
                    }
                }
            }
            let mut signs = self.signs.lock().await;
            let waits = self.lane.cfg.waits.get();
            let (keeps, next) = (self.keeps(&waits), waits.alive_every);
            if !signs.withdrawn || keeps.is_zero() || h.host().is_none() {
                signs.every = next;
                continue;
            }
            signs.every = match still_ending(h, &self.lane.cfg.host, signs.owner, keeps).await {
                Ok(left) => left.map_or(next, |left| left.min(next)),
                Err(error) => {
                    tracing::warn!(%error, "cannot say that builds still run here");
                    // The sign that the hub has was made for the former interval.
                    signs.every.min(next)
                }
            };
        }
    }

    /// For a builder that has handed over: its owner task gives no sign any more. The first
    /// one comes at once, as the last of that task can be old.
    pub(super) async fn beats_after_handover(&self, h: &dyn Hub) {
        let mut changes = self.lane.cfg.waits.changes();
        self.beats_while_ending(h, &mut changes, true).await;
    }

    /// A beat or withdrawal never waits for the file system. While scanning
    /// the installed set is unknown. Before admission the first beat publishes it.
    pub(super) async fn refresh_repositories(
        &self,
        h: &dyn Hub,
        scan: impl Future<Output = Result<inventory::Installed>>,
    ) {
        let generation = {
            let mut signs = self.signs.lock().await;
            signs.installed = None;
            signs.scan += 1;
            signs.scan
        };
        let result = scan.await;
        let mut signs = self.signs.lock().await;
        if signs.scan != generation {
            return;
        }
        match result {
            Ok(installed) => {
                signs.installed = Some(installed.into());
                signs.shared = false;
            }
            Err(error) => tracing::warn!(%error, "cannot list installed build recipes"),
        }
        drop(signs);
        self.share(h, self.sharing.lock().await).await;
        if let Err(error) = self.sign(h).await {
            tracing::warn!(%error, "cannot give a sign of life");
        }
    }

    /// The first turn of [`Self::beats`]: a sign now, and another one once the peers can read
    /// the recipes here.
    #[cfg(test)]
    pub(super) async fn beat(&self, h: &dyn Hub) -> Result<()> {
        self.sign(h).await?;
        // An activation that shares them now gives the next sign itself.
        let shared = match self.sharing.try_lock() {
            Ok(one) => self.share(h, one).await,
            Err(_) => false,
        };
        match shared {
            true => self.sign(h).await,
            false => Ok(()),
        }
    }

    async fn sign(&self, h: &dyn Hub) -> Result<()> {
        let cfg = &self.lane.cfg;
        let signs = self.signs.lock().await;
        if h.host().is_some() && *self.admits.borrow() {
            let holds = cfg.waits.get().alive_for;
            let (runs, refuses) = (self.lane.available(), self.lane.refuses());
            let mut sign = running_sign(&cfg.host, signs.owner, holds, runs, refuses);
            // A repository in the sign says that its recipes can be read.
            if let Some(installed) = signs.installed.as_ref().filter(|_| signs.shared) {
                sign["buildable_repositories"] = json!(installed.keys().collect::<Vec<_>>());
            }
            owner::post_own(h, &name(&cfg.host), signs.owner, sign).await?;
            self.publish_offer(h, &signs).await;
        }
        Ok(())
    }

    /// Give the peers the recipes here, one share after the other by the lock `_one`. No sign
    /// or withdrawal waits for this. True if the next sign can name them by it.
    async fn share(&self, h: &dyn Hub, _one: tokio::sync::MutexGuard<'_, ()>) -> bool {
        let (installed, owner, scan) = {
            let signs = self.signs.lock().await;
            match &signs.installed {
                Some(installed) if !signs.shared && h.host().is_some() && *self.admits.borrow() => {
                    (installed.clone(), signs.owner, signs.scan)
                }
                _ => return false,
            }
        };
        let share = inventory::share_installed(h, &self.lane.cfg.host, owner, &installed);
        if let Err(error) = share.await {
            tracing::warn!(%error, "cannot list the recipes here");
            return false;
        }
        let mut signs = self.signs.lock().await;
        // The latest activation shares its own.
        signs.shared = signs.scan == scan;
        signs.shared
    }

    /// Neither of the two waits for the other: a beat that is due ends no share.
    pub(super) async fn beats(&self, h: &dyn Hub) {
        let shared = tokio::sync::Notify::new();
        tokio::join!(self.signs(h, &shared), self.shares(h, &shared));
    }

    /// Share the recipes here for as long as the next sign cannot name them, and tell `shared`
    /// once it can.
    async fn shares(&self, h: &dyn Hub, shared: &tokio::sync::Notify) {
        let clock = h.clock();
        let waits = &self.lane.cfg.waits;
        let mut open = self.admits.subscribe();
        loop {
            let _ = open.wait_for(|open| *open).await;
            if self.share(h, self.sharing.lock().await).await {
                shared.notify_one();
            }
            // Again if it failed, or for what was found since.
            waits.pause(clock.as_ref(), |w| w.alive_every).await;
        }
    }

    async fn signs(&self, h: &dyn Hub, shared: &tokio::sync::Notify) {
        let clock = h.clock();
        let waits = &self.lane.cfg.waits;
        let mut changes = waits.changes();
        let mut open = self.admits.subscribe();
        let mut executor = self.lane.connection_changes();
        let mut refuses = self.lane.refusal_changes();
        loop {
            let opened = async {
                let _ = open.wait_for(|open| *open).await;
            };
            tokio::select! {
                biased;
                () = opened => {}
                () = self.beats_while_ending(h, &mut changes, false) => {
                    unreachable!("goes on for ever")
                }
            }
            if let Err(error) = self.sign(h).await {
                tracing::warn!(%error, "cannot give a sign of life");
            }
            let due = clock.now() + waits.get().alive_every;
            let connection = async {
                let changed = match &mut executor {
                    Some(up) => up.changed().await.is_ok(),
                    None => false,
                };
                if !changed {
                    std::future::pending::<()>().await;
                }
            };
            // A change gives a sign at once: the last one may not hold until a later beat,
            // or says what is no longer so.
            tokio::select! {
                () = clock.until(due) => {}
                () = shared.notified() => {}
                _ = changes.changed() => {}
                _ = open.changed() => {}
                _ = refuses.changed() => {}
                () = connection => {}
            }
        }
    }

    pub(super) async fn owner_here(&self, h: &dyn Hub, m: &Message) -> Result<()> {
        let id = field(&m.body, "id")?;
        match self.owner_away(h, id, only_reads(&m.env.kind)).await? {
            Some(reason) => bail!(reason),
            None => Ok(()),
        }
    }

    /// Why the builder that has the build `id` cannot answer for it, if it is away. `reads`:
    /// it is asked for a log or an artifact only. A Windows builder answers these, but gives
    /// the kit's sign of life and none of its own, which would offer it shared builds
    /// (hgl-ai#6397).
    pub(super) async fn owner_away(
        &self,
        h: &dyn Hub,
        id: &str,
        reads: bool,
    ) -> Result<Option<String>> {
        let row = saved_work(h, id).await?.value;
        let host = field(&row, "host")?;
        if h.host().is_none() || host == self.lane.cfg.host {
            return Ok(None);
        }
        let now = hub_now(h, &self.lane.cfg.host).await?;
        // Who wrote the record tells, not which signs are there: the host may have an old one
        // of a full builder. Such a builder marks each record `builder_job`, also that of a
        // Windows build that none could run. The Windows service never does.
        if reads && row["platform"] == "windows" && row["builder_job"] != true {
            let name = Alive::name("builder", host).map_err(anyhow::Error::msg)?;
            let why = silent(host, h.doc_get(&name).await?.as_ref(), Some(now))?;
            return Ok(why.map(|why| format!("{why}; restart it")));
        }
        let seen = seen(h, host, now).await?;
        Ok((!seen.answers).then(|| {
            format!(
                "{}; restart it, or, if it will not come back, `hgl-ai build override retire \
                 {host} --reason TEXT`",
                seen.reason(host)
            )
        }))
    }
}
