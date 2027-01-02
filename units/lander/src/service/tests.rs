use super::*;
use hgl_ai_kit::Clock;
use hgl_ai_kit::hub::memory::MemoryHub;
use std::cell::Cell;

#[tokio::test(start_paused = true)]
async fn health_answers_while_the_watch_reads_retained_decisions() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let own = Arc::new(hub.connect("lander"));
    let figures = Figures::default();
    let mut history = History::open(own.clone(), &figures).await?;
    let place = hub
        .connect("forge")
        .publish(Draft::new("evt.forge.comment", json!({})))
        .await?
        .place;
    history
        .take(&own.read_at(&place).await?.unwrap(), &figures)
        .await?;
    let mut saved = own.doc_get("doc.lander.evidence").await?.unwrap();
    saved
        .value
        .as_object_mut()
        .unwrap()
        .remove("writer_decisions");
    own.doc_update(&saved.name, saved.value, saved.revision)
        .await?;

    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(
        file.path(),
        "[lander]\nlanding='landing.toml'\nfull_name='Acme/{repo}'\n\
        hub={url='nats://hub',credential='seed'}\n\
        forge={url='https://forge/{repo}.git'}\nmirror={url='https://second/{repo}.git'}\n",
    )?;
    // Let open confirm EVT, then fail the first recovery read.
    hub.cut("stream:EVT", 1);
    let lander = Lander::open(own.clone(), Box::new(Hosts), Live::open(file.path())?).await?;
    assert!(lander.evidence_health.borrow().pending);
    let ctx = Ctx {
        unit: "lander".into(),
        hub: own,
    };
    let front = Front(lander.clone());
    let pause = Arc::new(tokio::sync::Barrier::new(2));
    let watch = history::READS_AFTER.scope((Default::default(), pause.clone()), lander.watch_evt());
    let check = async {
        pause.wait().await;
        assert!(lander.history.try_lock().is_err());
        let pending = |checks: Vec<Check>| {
            checks
                .iter()
                .any(|c| c.line().contains("writer decision recovery deferred"))
        };
        assert!(pending(front.checks(&ctx).await));
        pause.wait().await;
        assert!(!lander.history.lock().await.recovery_pending());
        assert!(!pending(front.checks(&ctx).await));
    };
    tokio::select! {
        result = watch => panic!("watch ended: {result:?}"),
        () = check => Ok(()),
    }
}

#[test]
fn a_refused_push_has_its_own_retry_delay() {
    let mut lane = Lane::new("demo".into());
    let mut figures = Figures::default();
    assert_eq!(lane.retry_delay(&figures), 30);
    lane.refused_push = true;
    assert_eq!(lane.retry_delay(&figures), 3);
    figures.refusal_retry_seconds = 7;
    assert_eq!(lane.retry_delay(&figures), 7);
    lane.refused_push = false;
    assert_eq!(lane.retry_delay(&figures), 30);
}

#[tokio::test]
async fn evidence_is_ok_only_where_it_is_known_to_reach_the_newest_place() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let forge = hub.connect("forge");
    for _ in 0..3 {
        let event = Draft::new("evt.forge.comment", json!({}));
        forge.publish(event).await?;
    }
    let own = hub.connect("lander");
    let made = own.stream_state("evt.>").await?.created;
    let seats = own.stream_state(loss::SEATS).await?.created;
    let two = |seats| Lost {
        ranges: std::iter::once(2..=2).collect(),
        remade: None,
        seats,
    };
    let check = async |through, lost, tail| {
        let check = caught_up(&own, (made, through, lost), tail).await;
        serde_json::to_value(check).unwrap().to_string()
    };
    let ok = check(3, None, 3).await;
    assert!(ok.contains("read through EVT 3, the newest place"), "{ok}");
    for (through, lost, tail, why) in [
        (0, None, 0, "EVT 1 waits"),
        (2, None, 0, "EVT 3 waits"),
        (3, None, 0, "not known to be the newest"),
        (3, None, 5, "through EVT 3 of at least 5"),
        (
            3,
            Some(two(Some(seats))),
            3,
            "EVT 2 to 2 is lost: a change lands only",
        ),
        (3, Some(two(None)), 3, "nothing lands"),
    ] {
        let said = check(through, lost, tail).await;
        assert!(said.contains(why), "{said}");
        assert!(!said.contains("\"ok\""), "{said}");
    }
    // What the rule gets past is a warning. Where it proves nothing, it fails.
    let said = check(3, Some(two(Some(seats))), 3).await;
    assert!(said.contains("\"warn\""), "{said}");
    let said = check(3, Some(two(None)), 3).await;
    assert!(said.contains("\"fail\""), "{said}");
    hub.cut("stream:EVT", 0);
    let unread = check(3, None, 3).await;
    assert!(unread.contains("not known whether"), "{unread}");
    hub.remake_stream("EVT");
    let remade = check(3, None, 3).await;
    assert!(remade.contains("\"fail\"") && remade.contains("made again"));
    Ok(())
}

/// The schema's own `bad` examples do not show it (hgl-ai#3543).
#[test]
fn an_empty_prefix_in_the_paths_of_the_repository_is_refused() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let landing = dir.path().join("landing.toml");
    let host = dir.path().join("host.toml");
    let text = format!(
        "[lander]\nlanding='{}'\nfull_name='acme/{{repo}}'\n\
         hub={{url='nats://hub',credential='seed'}}\n\
         forge={{url='https://forge/{{repo}}'}}\nmirror={{url='https://second/{{repo}}'}}\n",
        landing.display()
    );
    std::fs::write(&host, text)?;
    let s = Live::open(&host)?.current();
    let read = |paths: &str| {
        let row = "[landing]\noverriders=['operator']\n[github.gate.demo.units.repository]\n\
                   verdicts=['linux-x86_64']\n";
        std::fs::write(&landing, format!("{row}paths={paths}\n"))?;
        landing_file(&s)
    };
    assert!(read("['docs/', 'ci/v3-']").is_ok());
    for bad in ["['']", "['docs/', '']", "'docs/'"] {
        let e = read(bad).unwrap_err().to_string();
        assert_eq!(e, "invalid landing settings", "{bad}");
    }
    Ok(())
}

/// An ask waits in the one request loop only for a fault that can end.
#[test]
fn only_a_fault_that_can_end_is_waited_for() {
    let away = || HubError::Unreachable {
        url: "hub".into(),
        reason: "cut".into(),
    };
    let denied = || HubError::Denied {
        subject: "doc.lander.dispatch.demo".into(),
        who: "lander".into(),
    };
    let lost = LeaseError::LeaseLost {
        name: "doc.lander.dispatch.demo".into(),
    };
    let ending: [anyhow::Error; 3] = [away().into(), LeaseError::Hub(away()).into(), lost.into()];
    for e in ending {
        assert!(passes(&e), "{e}");
        assert!(passes(
            &e.context(NotNow("the lander cannot open its queue"))
        ));
    }
    let lasting: [anyhow::Error; 4] = [
        denied().into(),
        LeaseError::Hub(denied()).into(),
        HubError::Invalid("not JSON".into()).into(),
        anyhow::anyhow!("invalid queue entry"),
    ];
    for e in lasting {
        let e = e.context(NotNow("the lander cannot read its queue"));
        assert!(!passes(&e), "{e:#}");
        // It is answered, as a fault of the lander, with its cause.
        let reply = no(&e);
        assert_eq!(reply.value, Some(json!({"again": true})));
        assert!(
            reply
                .reason
                .unwrap()
                .starts_with("the lander cannot read its queue: ")
        );
    }
}

#[test]
fn the_command_that_drops_an_unstated_refusal_stays_whole() {
    let ask = LandAsk {
        repo: "r".repeat(100),
        pr: 1_234_567,
        issue: None,
        head: "a".repeat(40),
        asked_at: Time::UNIX_EPOCH,
        request: "i".repeat(160),
        revision: 12_345,
        under_way: false,
    };
    let why = anyhow::anyhow!("{}", "a long reason ".repeat(60));
    let said = unstated(&ask, &why).to_string();
    assert!(said.len() <= crate::standing::LINE, "{said}");
    assert!(said.starts_with("this ask is refused"), "{said}");
    let end = format!(" --ask-id {} --reason TEXT", ask.request);
    assert!(said.ends_with(&end), "{said}");
}

/// hgl-ai#4366: a trouble that stays hides none of another repository.
#[test]
fn the_trouble_of_each_repository_is_shown() {
    let said = |rows: &[(&str, &str)]| {
        let rows = rows.iter().map(|(r, why)| (r.to_string(), why.to_string()));
        let check = deferred(&rows.collect());
        serde_json::to_value(check).unwrap().to_string()
    };
    let ok = said(&[]);
    assert!(ok.contains("\"ok\""), "{ok}");
    let both = said(&[("demo", "a merge waits"), ("other", "no gate")]);
    assert!(both.contains("\"warn\""), "{both}");
    let all = "demo: a merge waits | other: no gate";
    assert!(both.contains(all), "{both}");
    // One repository with two troubles is told from two repositories.
    let two = beside("no gate", "a merge waits | b");
    let both = said(&[("demo", two.as_str()), ("other", "no gate")]);
    let all = "demo: no gate; a merge waits; b | other: no gate";
    assert!(both.contains(all), "{both}");
}

/// hgl-ai#4384: a long trouble hides neither the one beside it nor another repository.
#[test]
fn a_long_trouble_is_cut_where_it_stands() {
    let long = "\u{e9} ".repeat(4 * TROUBLE);
    let two = beside(&long, &long);
    let most = 2 * TROUBLE + 2;
    assert_eq!(two.chars().count(), most);
    assert!(beside(&long, "a merge waits").ends_with("...; a merge waits"));
    let rows = [("demo", long), ("other", two.clone())];
    let check = deferred(&rows.map(|(r, why)| (r.to_owned(), why)).into());
    let (demo, other) = check.detail.split_once(" | ").unwrap();
    assert_eq!(demo.chars().count(), "demo: ".len() + most);
    assert_eq!(other, format!("other: {two}"));
}

#[test]
fn receiver_identity_error_in_renewal_diagnostic_honors_receiver_error_chars() {
    let why = anyhow::anyhow!("part `asks`: bad row");
    let err = || Err(anyhow::anyhow!("{}", "x".repeat(200)));
    let short = renewable_error("demo", 7, &why, err(), 20).to_string();
    assert!(
        short.ends_with(&format!(
            " (the receiver's ID is not known: {}...)",
            "x".repeat(17)
        )),
        "{short}"
    );
    let tiny = renewable_error("demo", 7, &why, err(), 2).to_string();
    assert!(
        tiny.ends_with(" (the receiver's ID is not known: xx)"),
        "{tiny}"
    );
    let wide = renewable_error("demo", 7, &why, err(), 250).to_string();
    assert!(
        wide.ends_with(&format!(
            " (the receiver's ID is not known: {})",
            "x".repeat(200)
        )),
        "{wide}"
    );
}

#[test]
fn only_the_first_request_after_a_landing_measures_the_delay() {
    let start = Time::UNIX_EPOCH;
    let mut delay = GateDelay::default();
    delay.requested("a", start);
    assert_eq!(delay.last_ms, None);
    delay.observed("a", start);
    delay.observed("a", start + seconds(5));
    assert_eq!(
        delay.line("demo", start + seconds(6)),
        "demo: no sample, waiting 6000 ms"
    );
    delay.requested("a", start + seconds(9));
    delay.requested("a", start + seconds(7));
    delay.requested("a", start + seconds(15));
    delay.observed("a", start + seconds(16));
    assert_eq!(delay.line("demo", start + seconds(20)), "demo: 7000 ms");
    delay.observed("b", start + seconds(18));
    delay.requested("a", start + seconds(17));
    assert_eq!(
        delay.line("demo", start + seconds(20)),
        "demo: 7000 ms, waiting 2000 ms"
    );
}

#[tokio::test]
async fn a_failed_send_keeps_the_wait_and_a_sent_request_without_a_reply_ends_it() -> Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    hub.only("req.builder.run", &["lander"]);
    let own = hub.connect("lander");
    let delays = GateDelays::default();
    let start = own.clock().now();
    delays
        .lock()
        .unwrap()
        .entry("demo".into())
        .or_default()
        .observed("a", start);
    let request = || Draft::new("req.builder.run", json!({"repo":"demo"})).id("gate");
    hub.answered_by(&["other".to_owned()]);
    clock.advance(seconds(2));
    let failed = request_gate(&own, &delays, request(), own.clock().now()).await;
    assert!(matches!(failed, Err(HubError::NoRoute(_))));
    assert!(delays.lock().unwrap()["demo"].waiting);
    hub.answered_by(&["builder".to_owned()]);
    clock.advance(seconds(3));
    let sent = request_gate(&own, &delays, request(), own.clock().now()).await?;
    assert!(matches!(sent, Answer::NoAnswer { .. }));
    assert_eq!(delays.lock().unwrap()["demo"].last_ms, Some(5000));
    Ok(())
}

/// Two runs of the lander on one hub, the first with the lease of `demo`.
struct Roll {
    memory: MemoryHub,
    clock: hgl_ai_kit::clock::ScriptedClock,
    old: Arc<Lander>,
    new: Arc<Lander>,
    figures: Figures,
    file: tempfile::NamedTempFile,
}

const DISPATCH: &str = "doc.lander.dispatch.demo";

impl Roll {
    async fn begin() -> Result<Self> {
        let (memory, clock) = MemoryHub::scripted();
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            "[lander]\nlanding='landing.toml'\nfull_name='Acme/{repo}'\n\
            hub={url='nats://hub',credential='seed'}\n\
            forge={url='https://forge/{repo}.git'}\nmirror={url='https://second/{repo}.git'}\n",
        )?;
        let open = async || {
            let own = Arc::new(memory.connect("lander"));
            Lander::open(own, Box::new(Hosts), Live::open(file.path())?).await
        };
        let (old, new) = (open().await?, open().await?);
        let figures = Figures::default();
        drop(old.free_slot(&old.repo("demo"), "demo", &figures).await?);
        Ok(Self {
            memory,
            clock,
            old,
            new,
            figures,
            file,
        })
    }

    async fn until(&self) -> Result<Option<Time>> {
        Journal::held_until(self.new.hub.as_ref(), "demo").await
    }

    fn landing(&self, gates: &str) -> Result<tempfile::NamedTempFile> {
        let landing = tempfile::NamedTempFile::new()?;
        std::fs::write(
            landing.path(),
            format!("[landing]\noverriders=['operator']\n{gates}\n"),
        )?;
        let host = std::fs::read_to_string(self.file.path())?;
        let host = host.replace("landing.toml", landing.path().to_str().unwrap());
        std::fs::write(self.file.path(), host)?;
        Ok(landing)
    }

    fn ask(&self) -> Result<Message> {
        let mut ask = fixture!("lander/req.lander.land.v1.examples/ok/reopened-task");
        ask["env"]["about"] = json!({"repo":"demo","pr":1,"issue":2,"head":"a".repeat(40)});
        let place = Place::new(hub::memory::REQUESTS, 1);
        Message::decode(ask.to_string().as_bytes(), place).map_err(anyhow::Error::msg)
    }
}

#[tokio::test(start_paused = true)]
async fn an_orderly_stop_ends_its_write_and_the_next_lander_has_the_lease_at_once() -> Result<()> {
    let roll = Roll::begin().await?;
    let (start, end) = (roll.clock.now(), roll.until().await?);
    assert!(end.is_some());
    // The next lander has seen the lease before the stop, and waits for it.
    let next = roll.new.repo("demo");
    let mut taken = std::pin::pin!(roll.new.wait_lease("demo"));
    assert!(futures::poll!(&mut taken).is_pending());

    let ask = roll.ask()?;
    let gate = roll.memory.gate(&format!("put:{DISPATCH}"));
    let used = roll.old.repo("demo");
    let mut write = std::pin::pin!(async {
        let mut slot = used.slot.lock().await;
        let journal = slot.journal.as_mut().context("no journal")?;
        journal.enqueue(&ask, start).await
    });
    assert!(futures::poll!(&mut write).is_pending());
    gate.reached().await;
    // Another use waits for the slot, ahead of the stop.
    let mut queued = std::pin::pin!(used.slot.lock());
    assert!(futures::poll!(&mut queued).is_pending());

    let mut stopped = std::pin::pin!(roll.old.work_until(roll.old.work(), async { Ok(()) }));
    assert!(futures::poll!(&mut stopped).is_pending());
    assert!(roll.old.stopping.load(Ordering::Relaxed));
    assert_eq!(
        roll.until().await?,
        end,
        "released in the middle of a write"
    );
    assert!(futures::poll!(&mut taken).is_pending());

    gate.open();
    let ended = async { tokio::join!(write, stopped, taken) };
    let (written, stopped, taken) = tokio::select! {
        biased;
        _ = &mut queued => panic!("work began during the stop"),
        ended = ended => ended,
    };
    written?;
    stopped?;
    taken?;
    let slot = roll.new.free_slot(&next, "demo", &roll.figures).await?;
    let journal = slot.journal.as_ref().context("no journal")?;
    assert_eq!(journal.queue().asks().len(), 1);
    assert_eq!(roll.clock.now(), start);
    assert!(roll.old.leases.lock().unwrap().is_empty());
    drop(slot);

    // The one that stops takes no lease again, also where it is free.
    roll.new.give_back().await;
    assert_eq!(roll.until().await?, None);
    assert!(futures::poll!(&mut queued).is_pending());
    let mut again = std::pin::pin!(roll.old.free_slot(&used, "demo", &roll.figures));
    assert!(futures::poll!(&mut again).is_pending());
    assert_eq!(roll.until().await?, None);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn the_lease_of_a_lander_that_was_killed_is_left_to_its_time() -> Result<()> {
    let roll = Roll::begin().await?;
    let end = roll.until().await?.context("no lease")?;
    let Roll {
        clock,
        old,
        new,
        figures,
        ..
    } = roll;
    let next = new.repo("demo");
    let mut taken = std::pin::pin!(new.wait_lease("demo"));
    assert!(futures::poll!(&mut taken).is_pending());
    drop(old);
    clock.set(end - seconds(1));
    assert!(futures::poll!(&mut taken).is_pending());
    clock.set(end);
    taken.await?;
    assert!(
        new.free_slot(&next, "demo", &figures)
            .await?
            .journal
            .is_some()
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_stop_leaves_the_lease_of_a_write_that_does_not_end() -> Result<()> {
    let roll = Roll::begin().await?;
    let end = roll.until().await?;
    let used = roll.old.repo("demo");
    let slot = used.slot.lock().await;
    let mut stopped = std::pin::pin!(roll.old.work_until(roll.old.work(), async { Ok(()) }));
    assert!(futures::poll!(&mut stopped).is_pending());
    roll.clock.advance(seconds(STOP_WAIT));
    stopped.await?;
    assert_eq!(roll.until().await?, end);
    drop(slot);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_save_of_a_running_lander_is_no_release() -> Result<()> {
    let roll = Roll::begin().await?;
    let start = roll.clock.now();
    let used = roll.old.repo("demo");
    let mut slot = used.slot.lock().await;
    let journal = slot.journal.as_mut().context("no journal")?;
    journal.enqueue(&roll.ask()?, start).await?;
    let mut taken = std::pin::pin!(roll.new.wait_lease("demo"));
    assert!(futures::poll!(&mut taken).is_pending());

    // The drop is saved, and the new lease is not taken yet.
    let a = journal.queue().asks()[0].clone();
    let item = json!({"repo":a.repo,"pr":a.pr,"head":a.head,"id":a.request,"at":a.revision});
    let tail = roll.old.hub.stream_state("evt.>").await?;
    let gate = roll.memory.gate(&format!("wrote:{DISPATCH}"));
    let mut dropping = Box::pin(journal.drop_ask("drop-1", &item, &tail, &|| Ok(())));
    assert!(futures::poll!(&mut dropping).is_pending());
    gate.reached().await;
    assert!(futures::poll!(&mut taken).is_pending());
    assert!(roll.until().await?.is_some());
    gate.open();
    assert!((&mut dropping).await?.is_some());
    drop(dropping);
    assert!(futures::poll!(&mut taken).is_pending());
    assert!(journal.queue().asks().is_empty());
    journal.refresh().await
}

#[tokio::test(start_paused = true)]
async fn a_release_is_seen_also_after_the_lease_was_refreshed() -> Result<()> {
    let roll = Roll::begin().await?;
    let first = roll.until().await?.context("no lease")?;
    let next = roll.new.repo("demo");
    let mut taken = std::pin::pin!(roll.new.wait_lease("demo"));
    assert!(futures::poll!(&mut taken).is_pending());
    roll.clock.set(first - seconds(1));
    let used = roll.old.repo("demo");
    let mut slot = used.slot.lock().await;
    slot.journal
        .as_mut()
        .context("no journal")?
        .refresh()
        .await?;
    drop(slot);
    roll.clock.set(first);
    taken.await?;
    let attempt = roll.new.free_slot(&next, "demo", &roll.figures).await;
    assert!(attempt.is_err_and(|e| held_elsewhere(&e)));

    let _landing = roll.landing("[github.gate.demo]")?;
    let mut news = next.news.subscribe();
    let mut pause = std::pin::pin!(roll.new.wait_lease_or_news("demo", &mut news));
    assert!(futures::poll!(&mut pause).is_pending());
    roll.old.give_back().await;
    // Intake acquires the lease before the worker can reread the document.
    let mut ask = roll.ask()?;
    ask.place = ask.place.with_accepted_at(first);
    roll.new.take_ask(&ask).await?;
    assert!(roll.until().await?.is_some_and(|until| until > first));
    pause.await?;
    let slot = roll.new.free_slot(&next, "demo", &roll.figures).await?;
    let journal = slot.journal.as_ref().context("no journal")?;
    assert_eq!(journal.queue().asks()[0].request, ask.env.id);
    assert_eq!(roll.clock.now(), first);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn following_clears_stale_health_before_waiting_for_a_held_train() -> Result<()> {
    let roll = Roll::begin().await?;
    let now = roll.clock.now();
    let repo = roll.new.repo("demo");
    let mut news = repo.news.subscribe();
    let mut warned = BTreeSet::new();
    let mut lane = Lane::new("demo".into());
    lane.served = true;
    let mut standing = Standing::default();
    standing.take::<()>(2, Err(on(2, crate::evidence::earlier(17))));
    let report = Report::new(json!({}), json!({"pr":12,"outcome":"not_ready"}), &standing);
    lane.note_stale("ask", 12, report.stale);
    let limit = roll.figures.not_ready_seconds;
    assert!(lane.stale_evidence(now - seconds(limit), limit).is_empty());
    let next = roll
        .new
        .after_round(&mut lane, &mut warned, &mut news, Ok((true, None)))
        .await;
    assert!(next.is_none());
    assert!(roll.new.trouble.lock().unwrap().contains_key("demo#12"));

    let old = roll.old.repo("demo");
    old.slot
        .lock()
        .await
        .journal
        .as_mut()
        .unwrap()
        .set_train_place(true)
        .await?;
    lane.served = false;
    let drain = {
        let mut slot = repo.slot.lock().await;
        roll.new
            .drain_followed(&mut slot, "demo", &roll.figures)
            .await
    };
    let held = drain.unwrap_err();
    assert!(held_elsewhere(&held));
    {
        let wait = roll
            .new
            .after_round(&mut lane, &mut warned, &mut news, Err(held));
        tokio::pin!(wait);
        assert!(futures::poll!(&mut wait).is_pending());
        assert!(!roll.new.trouble.lock().unwrap().contains_key("demo#12"));
    }
    assert!(warned.is_empty() && lane.stale.is_empty());
    assert!(roll.until().await?.is_some_and(|end| end > now));
    assert_eq!(roll.clock.now(), now);
    Ok(())
}

/// A stop of compiling ahead can last for long, while ordinary gates run.
#[tokio::test(start_paused = true)]
async fn a_stop_of_compiling_ahead_is_shown_and_changes_no_wait() -> Result<()> {
    let roll = Roll::begin().await?;
    let demo = roll.new.repo("demo");
    let mut news = demo.news.subscribe();
    let mut warned = BTreeSet::new();
    let mut lane = Lane::new("demo".into());
    let shown = || roll.new.trouble.lock().unwrap().get("demo").cloned();
    let mut waits = Vec::new();
    for stop in [None, Some("compiling ahead has stopped")] {
        lane.ahead_stop = stop.map(String::from);
        for why in [None, Some("no new mark")] {
            let round = Ok((false, why.map(String::from)));
            let next = roll
                .new
                .after_round(&mut lane, &mut warned, &mut news, round)
                .await;
            waits.push(next.unwrap());
            let all = shown().unwrap_or_default();
            assert!([stop, why].into_iter().flatten().all(|w| all.contains(w)));
        }
        // More to read at once: the stop is neither a trouble of the round nor forgotten.
        let round = roll
            .new
            .finish_round(&lane, false, true, None, Ok(()), None, None);
        assert_eq!((round, shown()), ((true, None), stop.map(String::from)));
    }
    assert_ne!(waits[0], waits[1]);
    assert_eq!(waits[..2], waits[2..]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_failure_during_the_stop_is_told_after_the_release() -> Result<()> {
    let roll = Roll::begin().await?;
    let used = roll.old.repo("demo");
    let slot = used.slot.lock().await;
    let mut stopped = std::pin::pin!(roll.old.work_until(roll.old.work(), async { Ok(()) }));
    assert!(futures::poll!(&mut stopped).is_pending());
    roll.memory.remake_stream("EVT");
    roll.old.remade.notify_one();
    assert!(futures::poll!(&mut stopped).is_pending());
    assert!(roll.until().await?.is_some());
    drop(slot);
    assert!(stopped.await.is_err_and(|e| e.is::<Remade>()));
    assert_eq!(roll.until().await?, None);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn work_that_gets_the_slot_as_the_service_ends_does_not_begin() -> Result<()> {
    let roll = Roll::begin().await?;
    let used = roll.old.repo("demo");
    let slot = used.slot.lock().await;
    let began = Cell::new(false);
    let work = async {
        drop(used.slot.lock().await);
        began.set(true);
        std::future::pending().await
    };
    let (end, ended) = tokio::sync::oneshot::channel();
    let ended = async {
        ended.await.expect("an end");
        Ok(())
    };
    let mut stopped = std::pin::pin!(roll.old.work_until(work, ended));
    assert!(futures::poll!(&mut stopped).is_pending());
    // The work is next in line, and is woken together with the end.
    drop(slot);
    end.send(()).expect("a lander that waits");
    stopped.await?;
    assert!(!began.get());
    assert_eq!(roll.until().await?, None);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_failure_is_told_also_where_the_release_is_ready_with_it() -> Result<()> {
    let roll = Roll::begin().await?;
    let work = async { anyhow::bail!("failed at the end") };
    let stopped = roll.old.work_until(work, async { Ok(()) }).await;
    assert_eq!(stopped.unwrap_err().to_string(), "failed at the end");
    assert_eq!(roll.until().await?, None);
    Ok(())
}

#[cfg(unix)]
mod counts;
pub(super) mod forward;
#[cfg(unix)]
mod ready;

#[tokio::test(start_paused = true)]
async fn replacing_evt_joins_every_repository_even_during_a_round() -> Result<()> {
    struct Held(mpsc::UnboundedSender<(String, Arc<()>)>);
    #[async_trait]
    impl Site for Held {
        async fn remotes(
            &self,
            repo: &str,
            _: &Settings,
            _: Option<&Remotes>,
        ) -> Result<Option<Remotes>> {
            let active = Arc::new(());
            self.0.send((repo.to_owned(), active.clone())).unwrap();
            let result = std::future::pending().await;
            drop(active);
            result
        }
    }

    let mut roll = Roll::begin().await?;
    let _landing = roll.landing("[github.gate.one]\n[github.gate.two]")?;
    let (tx, mut started) = mpsc::unbounded_channel();
    Arc::get_mut(&mut roll.new).unwrap().site = Box::new(Held(tx));
    // The EVT check must also run while maintenance waits on the writer.
    let _writer = roll.new.history.lock().await;
    let work = roll.new.work();
    tokio::pin!(work);
    let mut active = BTreeMap::new();
    for _ in 0..2 {
        tokio::select! {
            Some((repo, held)) = started.recv() => { active.insert(repo, held); }
            result = &mut work => panic!("{result:?}"),
        }
    }
    assert!(active.contains_key("one") && active.contains_key("two"));
    roll.clock.advance(seconds(1));
    roll.memory.remake_stream("EVT");
    assert!(roll.new.same_evt().await.unwrap_err().is::<Remade>());
    assert!(work.await.unwrap_err().is::<Remade>());
    assert!(active.values().all(|held| Arc::strong_count(held) == 1));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn quiet_risk_recovery_retries_an_unknown_visit_without_holding_the_slot() -> Result<()> {
    let roll = Roll::begin().await?;
    roll.memory.only("req.forge.refresh-risk", &["lander"]);
    let forge = roll.memory.connect("forge");
    let repo = roll.old.repo("demo");
    let mut news = repo.news.subscribe();
    let doc = fixture!("forge/doc.forge.risk.v1.examples/ok/closes-nothing");
    let mut ask = roll.ask()?;
    let about = ask.env.about.as_mut().unwrap();
    about.pr = Some(40);
    about.issue = Some(12);
    about.head = Some(doc["read"]["head"].as_str().unwrap().into());
    let id = &ask.env.id;
    {
        let mut slot = repo.slot.lock().await;
        let j = slot.journal.as_mut().unwrap();
        j.enqueue(&ask, roll.clock.now()).await?;
        let mut wait = j.review_wait().clone();
        wait.hold_risk(
            id,
            risk::Persistent {
                stay: risk::Stay::Opened,
                reason: "timeline unavailable".into(),
            },
        );
        j.save_train(vec![], None, wait).await?;
    }
    let name = "doc.forge.risk.demo.40";
    let mut incomplete = doc.clone();
    incomplete["read"]["complete"] = json!(false);
    incomplete["read"]["subjects"][0]["transitions"] =
        json!({"state":"unknown","reason":"timeline unavailable"});
    let mut rev = forge.doc_create(name, incomplete.clone()).await?;
    incomplete["read"]["visit"] = json!({"by":"unknown"});
    let mut requests = forge.requests("forge").await?;
    let mut retry = std::pin::pin!(roll.old.recheck_risk(&repo));
    assert!(futures::poll!(&mut retry).is_pending());
    let recovered = async {
        for (refresh, mut answer) in [("rf-0008", incomplete), ("rf-0009", doc.clone())] {
            roll.clock.advance(seconds(roll.figures.retry_seconds));
            let delivery = requests.next().await.unwrap()?;
            let m = delivery.message.clone().unwrap();
            assert_eq!(m.env.about, ask.env.about);
            assert_eq!(m.body["visit"], doc["read"]["visit"]);
            assert!(repo.slot.slot.try_lock().is_ok());
            delivery.ack().await?;
            answer["read"]["refresh"] =
                json!({"id":refresh,"through":412,"causes":["asked"],"asks":[m.env.id]});
            rev = forge.doc_update(name, answer, rev).await?;
            let reply = Reply::value(json!({"revision":rev.0,"refresh":refresh}));
            forge.answer(&m, reply.body(&m.env.id)).await?;
            news.changed().await?;
        }
        let slot = repo.slot.lock().await;
        let j = slot.journal.as_ref().unwrap();
        let queued = &j.queue().asks()[0];
        let t = Target {
            repo: &queued.repo,
            pr: queued.pr,
            issue: queued.task(),
            head: &queued.head,
            main: "",
        };
        let (at, _) = risk::labels(
            roll.old.hub.as_ref(),
            t,
            "acme/demo",
            &risk::tests::opened_read(),
            None,
        )
        .await?;
        let mut wait = j.review_wait().clone();
        wait.reconsider(id, at.complete(), true);
        assert!(wait.excluded.is_empty());
        anyhow::Ok(())
    };
    tokio::select! {
        () = &mut retry => panic!("risk recheck ended"),
        result = recovered => result,
    }
}
