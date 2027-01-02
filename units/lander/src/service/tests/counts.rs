//! Count actual calls at the hub and command boundaries of a repository look.
use super::*;
use hgl_ai_kit::hub::{Doc, EventStep, Result, StreamState};
use std::{
    cell::RefCell,
    os::unix::process::ExitStatusExt,
    process::{ExitStatus, Output},
};

type Calls = BTreeMap<String, usize>;
tokio::task_local! {
    static PUSHED: u64;
    static MOVED: &'static str;
    static CALLS: RefCell<(Calls, Calls, BTreeMap<String, String>)>;
}
fn read(key: String) {
    CALLS.with(|calls| *calls.borrow_mut().0.entry(key).or_default() += 1);
}

struct Count(
    hub::memory::MemoryClient,
    Arc<tokio::sync::Semaphore>,
    Arc<Notify>,
);
use super::forward::forward_hub;
forward_hub! {
    Count,
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        read(format!("fetch {:?}", id));
        self.0.fetch(id).await
    }
    async fn read_at(&self, _place: &Place) -> Result<Option<Message>> {
        read(format!("read_at {:?}", _place));
        // Let another reader come between the question and its answer.
        tokio::task::yield_now().await;
        self.0.read_at(_place).await
    }
    async fn events_tail(&self) -> Result<Place> {
        read("events_tail".into());
        self.0.events_tail().await
    }
    async fn stream_state(&self, _of: &str) -> Result<StreamState> {
        read(format!("stream_state {:?}", _of));
        self.0.stream_state(_of).await
    }
    async fn event_next(
        &self,
        _filters: &[String],
        _after: &Place,
        _through: &Place,
    ) -> Result<EventStep> {
        read(format!("event_next {:?}", (_filters, _after, _through)));
        self.0.event_next(_filters, _after, _through).await
    }
    async fn event_batch(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
        limit: std::num::NonZeroUsize,
    ) -> Result<Vec<EventStep>> {
        read(format!(
            "event_batch {:?}",
            (filters, after, through, limit)
        ));
        self.0.event_batch(filters, after, through, limit).await
    }
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        read(format!("settled {:?}", (identity, durable, place)));
        self.0.settled(identity, durable, place).await
    }
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        read(format!("doc_get {:?}", name));
        if name.starts_with("doc.forge.risk.") {
            self.2.notify_one();
            let _permit = self.1.acquire().await.unwrap();
        }
        self.0.doc_get(name).await
    }
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        read(format!("doc_get_at {:?}", (name, revision)));
        self.0.doc_get_at(name, revision).await
    }
    async fn doc_hold(&self, prefix: &str) -> Result<hub::Held> {
        read(format!("doc_hold {prefix}"));
        self.0.doc_hold(prefix).await
    }
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        read(format!("doc_keys {:?}", prefix));
        self.0.doc_keys(prefix).await
    }
    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> Result<hub::KeyPart> {
        read(format!("doc_keys_from {:?}", (prefix, from)));
        self.0.doc_keys_from(prefix, from).await
    }
}

pub(super) fn id(n: u64) -> String {
    format!("{n:040x}")
}

pub(super) async fn with_git<F: std::future::Future>(f: F) -> F::Output {
    CALLS
        .scope(Default::default(), crate::git::COUNTING.scope(git, f))
        .await
}

pub(super) fn take_git_calls() -> Calls {
    CALLS.with(|calls| std::mem::take(&mut calls.borrow_mut().1))
}

fn git(cmd: &tokio::process::Command, input: Option<&[u8]>, name: &str) -> anyhow::Result<Output> {
    let args: Vec<_> = cmd
        .as_std()
        .get_args()
        .map(|s| s.to_str().unwrap())
        .skip_while(|s| *s != name)
        .collect();
    let last = args.last().unwrap();
    let data = String::from_utf8_lossy(input.unwrap_or_default());
    CALLS.with(|calls| {
        *calls
            .borrow_mut()
            .1
            .entry(format!("{} {data}", args.join(" ")))
            .or_default() += 1
    });
    let head = |pr| id(PUSHED.try_with(|n| *n).unwrap_or(pr));
    let mut code = 0;
    let mut err = String::new();
    let out = match name {
        "diff" if args.contains(&"--name-only") => "change.txt\0".into(),
        "fetch" => {
            if let Some((remote, local)) = last.strip_prefix('+').and_then(|s| s.split_once(':')) {
                let oid = match remote {
                    MAIN => Some(id(100)),
                    crate::landing::MARK => Some(id(101)),
                    other => other
                        .strip_prefix("refs/pull/")
                        .and_then(|s| s.strip_suffix("/head"))
                        .and_then(|s| s.parse().ok())
                        .map(&head),
                };
                if let Some(oid) = oid {
                    CALLS.with(|calls| calls.borrow_mut().2.insert(local.into(), oid));
                }
            }
            String::new()
        }
        "init" | "ls-tree" | "log" | "diff" => String::new(),
        "ls-remote" => args
            .iter()
            .filter_map(|r| {
                let oid = match *r {
                    MAIN => id(100),
                    crate::landing::MARK => id(101),
                    other if other.starts_with("refs/landing/") => {
                        CALLS.with(|calls| calls.borrow().2.get(other).cloned())?
                    }
                    _ => head(
                        r.strip_prefix("refs/pull/")?
                            .strip_suffix("/head")?
                            .parse()
                            .ok()?,
                    ),
                };
                Some(format!("{oid}\t{r}\n"))
            })
            .collect(),
        "cat-file" if data.contains(':') => {
            data.lines().map(|s| format!("{s} missing\n")).collect()
        }
        "cat-file" => "commit".into(),
        "merge-tree" if last == &id(99) => {
            code = 1;
            String::new()
        }
        "merge-tree" => id(300 + u64::from_str_radix(last, 16)?),
        "merge-base" if args.contains(&"--is-ancestor") => {
            let child = args[args.len() - 2];
            if child != *last && child != id(100) {
                code = 1;
            }
            String::new()
        }
        "merge-base" => id(100),
        "show" => "1".into(),
        "rev-parse" if last == &"--is-shallow-repository" => "false".into(),
        "rev-parse" if last.ends_with("^{commit}") => {
            let name = last.strip_suffix("^{commit}").unwrap();
            CALLS
                .with(|calls| calls.borrow().2.get(name).cloned())
                .unwrap_or_else(|| name.to_owned())
        }
        "rev-parse" => id(100 + u64::from_str_radix(last.strip_suffix("^{tree}").unwrap(), 16)?),
        "rev-list" if args.contains(&"--parents") => {
            let merge = u64::from_str_radix(last, 16)?;
            if merge < 200 {
                format!("{last} {}", id(100))
            } else {
                format!("{last} {} {}", id(100), id(merge - 200))
            }
        }
        "rev-list" => String::new(),
        "mktree" => id(103),
        "commit-tree" if args.contains(&"-p") => id(200 + u64::from_str_radix(last, 16)?),
        "commit-tree" => id(104),
        "push" if last.contains("refs/lander/probe/") => {
            let mut reply = json!({"receiver":"a".repeat(32)});
            if let Some(pr) = args
                .iter()
                .find_map(|s| s.strip_prefix("--push-option=hgl-pr="))
            {
                let pr = pr.parse::<u64>()?;
                let visit = if head(pr) == id(pr) { "b" } else { "d" };
                reply["source"] = json!({"pr":pr,"visit":visit.repeat(64),"head":head(pr),"facts":"c".repeat(64)});
                if let Ok(moved) = MOVED.try_with(|at| *at) {
                    reply["source"]["moved"] = json!(moved);
                }
            }
            code = 1;
            err = format!("hgl-receiver {reply}");
            String::new()
        }
        "push"
            if last.contains("ahead-fence")
                || last.contains("refs/landing/")
                || last.contains("refs/lander/mark") =>
        {
            if let Some((oid, target)) = last.split_once(':')
                && target.starts_with("refs/landing/")
            {
                CALLS.with(|calls| calls.borrow_mut().2.insert(target.into(), oid.into()));
            }
            String::new()
        }
        _ => panic!("unexpected {args:?}"),
    };
    Ok(Output {
        status: ExitStatus::from_raw(code << 8),
        stdout: out.into_bytes(),
        stderr: err.into_bytes(),
    })
}

/// `old`: how many builds of no pull request, as of an artifact, are put away before. Like all
/// the evidence then, each has a page of its own, and no storage time.
async fn measure(n: u64, width: usize, old: u64) -> anyhow::Result<()> {
    let (memory, _) = MemoryHub::scripted();
    let figures = match old {
        0 => Figures::default(),
        _ => Figures {
            page_bytes: 1,
            evidence_head_pages: 1,
            ..Figures::default()
        },
    };
    let take = async |lander: &Lander, mut event: Message| {
        if old > 0 {
            event.place = Place::new(hub::EVENTS, event.place.seq);
        }
        lander.history.lock().await.take(&event, &figures).await
    };
    let landing = tempfile::NamedTempFile::new()?;
    std::fs::write(
        landing.path(),
        "[github.gate.demo.units.repository]\nverdicts=['linux-x86_64']\n[landing]\noverriders=['operator']\n",
    )?;
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(
        file.path(),
        format!(
            "[lander]\nlanding='{}'\nfull_name='Acme/{{repo}}'\n\
 hub={{url='nats://hub',credential='seed'}}\n\
 forge={{url='https://forge/{{repo}}.git'}}\nmirror={{url='https://second/{{repo}}.git'}}\n[lander.figures]\ntrain_reads={width}\n",
            landing.path().display()
        ),
    )?;
    let started_read = Arc::new(Notify::new());
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let lander = Lander::open(
        Arc::new(Count(
            memory.connect("lander"),
            release.clone(),
            started_read.clone(),
        )),
        Box::new(Hosts),
        Live::open(file.path())?,
    )
    .await?;
    let builder = memory.connect("builder");
    let mut places = Vec::new();
    for n in 0..old {
        let about = hub::About {
            repo: Some("demo".into()),
            ..Default::default()
        };
        let draft = Draft::new("evt.builder.built", json!({"repo":"demo"})).about(about);
        let place = builder.publish(draft).await?.place;
        take(&lander, builder.read_at(&place).await?.unwrap()).await?;
        // EVT has lost every other one since.
        if n % 2 == 0 {
            memory.remove(&place);
        }
        places.push(Place::new(hub::EVENTS, place.seq));
    }
    let repo = lander.repo("demo");
    let mut lane = Lane::new("demo".into());
    lane.mark = Some(id(101));
    lane.remotes = Hosts
        .remotes("demo", &lander.settings.current(), None)
        .await?;
    {
        let mut slot = lander.free_slot(&repo, "demo", &Figures::default()).await?;
        slot.fenced = true;
        let journal = slot.journal.as_mut().unwrap();
        for pr in 1..=n {
            let mut ask = fixture!("lander/req.lander.land.v1.examples/ok/reopened-task");
            ask["env"]["about"] = json!({"repo":"demo","issue":pr+100,"pr":pr,"head":id(pr)});
            ask["env"]["id"] = json!(format!("land-demo-{pr}"));
            let msg = Message::decode(
                ask.to_string().as_bytes(),
                Place::new(hub::memory::REQUESTS, pr),
            )
            .map_err(anyhow::Error::msg)?;
            journal.enqueue(&msg, lander.now()).await?;
            {
                let mut ready = fixture!("roles/evt.roles.ready.v1.examples/ok/v3-no-authors");
                ready["env"]["about"] = ask["env"]["about"].clone();
                ready["env"]["id"] = json!(format!("ready-{pr}"));
                ready["body"]["text"] = json!(format!("Ready for #{pr}"));
                let place = memory.inject("evt.roles.ready", serde_json::to_vec(&ready)?);
                let event = lander.hub.read_at(&place).await?.unwrap();
                assert!(crate::evidence::ready(
                    &event,
                    Target {
                        repo: "demo",
                        issue: pr + 100,
                        pr,
                        head: &id(pr),
                        main: ""
                    }
                ));
                take(&lander, event).await?;
            }
            let forge = memory.connect("forge");
            for body in [
                json!({"kind":"pull-request-opened","files":["change.txt"],"whole":true,"mergeable":null}),
                fixture!("forge/evt.forge.pr.v1.examples/ok/read")["body"].clone(),
            ] {
                let draft = Draft::new("evt.forge.pr", body).about(msg.env.about.clone().unwrap());
                let place = forge.publish(draft).await?.place;
                take(&lander, forge.read_at(&place).await?.unwrap()).await?;
            }
        }
    }
    for i in 0..3 {
        lane.train = Some(train::Train::default());
        CALLS.with(|calls| calls.replace(Default::default()));
        let result = {
            let mut round = Box::pin(lander.round(&mut lane));
            if i == 0 {
                // No response yet. Exactly one group of independent reads can start.
                tokio::select! {
                    result=&mut round=>anyhow::bail!("round ended before reading risk: {result:?}"),
                    ()=started_read.notified()=>{}
                }
                let started = CALLS.with(|calls| {
                    calls
                        .borrow()
                        .0
                        .keys()
                        .filter(|key| key.contains("doc.forge.risk."))
                        .count()
                });
                assert_eq!(started, width);
                release.add_permits(1);
            }
            round.await?
        };
        assert_eq!(result, (false, None));
        let (reads, commands, _) = CALLS.with(|calls| calls.take());
        let saved = memory.connect("lander");
        for pr in 1..=n {
            let key = crate::queue::judgement_key("demo", pr)?;
            let doc = saved
                .doc_get(&key)
                .await?
                .with_context(|| format!("missing judgement {key}"))?;
            assert!(crate::schema::accepts(
                "doc.lander.judgement.v1",
                &doc.value
            ));
            if i == 2 {
                assert_eq!(doc.value["lines"][5]["status"], "holds");
            }
        }
        // The first look asks once about each old one, and no later look does.
        for place in &places {
            let asked = reads.get(&format!("read_at {place:?}"));
            let most = usize::from(i == 0);
            assert_eq!(asked.copied().unwrap_or_default(), most, "{place:?}");
        }
        eprintln!(
            "{n} requests, width {width}, pass {i}: hub {} unique {} git {} unique {}",
            reads.values().sum::<usize>(),
            reads.len(),
            commands.values().sum::<usize>(),
            commands.len()
        );
        let of = |kind: &str| -> usize {
            let reads = reads.iter().filter(|(k, _)| k.starts_with(kind));
            reads.map(|(_, n)| n).sum()
        };
        let pages = of(PAGES);
        let events = of("read_at");
        eprintln!("  {old} old builds: {pages} pages, {events} events");
        // The first look asks once for each time that the evidence lacks.
        assert!(events <= (old + 3 * n) as usize);
        // So with the pages. A new visit reads those of its own change once more.
        assert!(pages <= (old + 2 * 3 * n) as usize);
        if i == 2 {
            // Only the live receiver question scales with the queue. The other
            // three commands read main, the staged bases and the queued refs.
            let probes: usize = commands
                .iter()
                .filter(|(k, _)| k.starts_with("push "))
                .map(|(_, v)| v)
                .sum();
            assert_eq!(probes, n as usize);
            assert_eq!(commands.values().sum::<usize>(), probes + 3);
            assert_eq!(commands.len(), probes + 3);
            // What all need is read no more, and their own evidence once for the look.
            assert_eq!(events, 0);
            assert!(pages <= 3 * n as usize);
            // One doc.forge.risk and one doc.lander.judgement read per open PR.
            assert!(
                reads.values().sum::<usize>() - pages
                    <= 14 + 2 * n as usize + (n as usize).div_ceil(width)
            );
            assert_eq!(
                reads
                    .keys()
                    .filter(|k| k.contains("doc.forge.risk."))
                    .count(),
                n as usize
            );
            assert_eq!(reads["doc_hold doc.owner.thread."], 1);
        }
    }
    if width == 1 {
        let ask = repo
            .slot
            .lock()
            .await
            .journal
            .as_ref()
            .unwrap()
            .queue()
            .asks()[0]
            .clone();
        moved_after_survey(&lander, &mut lane, &ask).await?;
    }
    Ok(())
}

// A path failure on a cached merge must not hide a push between the
// repository snapshot and this pull's receiver probe.
async fn moved_after_survey(lander: &Lander, lane: &mut Lane, ask: &LandAsk) -> anyhow::Result<()> {
    let settings = lander.settings.current();
    let main = id(100);
    assert!(lane.merges[&ask.request].matches(&main, ask));
    let mut survey = crate::journal::Survey::start(lander, lane, [ask.pr].into_iter()).await?;
    assert_eq!(survey.refs[&pull_ref(ask.pr)], ask.head);
    PUSHED
        .scope(90, async {
            survey
                .read(lander, lane, &settings, [(ask.pr, ask.task())].into_iter())
                .await?;
            let failure = (main, crate::standing::fails(1, "path list too large"));
            let (answer, _, judged) = lander
                .look(lane, &settings, ask, Some(failure), Some(&survey))
                .await?;
            assert!(answer.is_err_and(|reason| reason.contains(&id(90))));
            let (end, why) = judged
                .standing
                .end()
                .context("moved head must end the ask")?;
            assert_eq!(end.kind, "BLOCKED");
            assert!(why.contains(&id(90)), "{why}");
            Ok(())
        })
        .await
}

const PAGES: &str = "doc_get \"doc.lander.evidence.page.";

#[tokio::test(start_paused = true)]
async fn views_at_the_same_time_ask_for_each_storage_time_once() -> anyhow::Result<()> {
    let (memory, _) = MemoryHub::scripted();
    let hub = Arc::new(Count(
        memory.connect("lander"),
        Arc::new(tokio::sync::Semaphore::new(0)),
        Arc::default(),
    ));
    let builder = memory.connect("builder");
    let count = async {
        let figures = Figures::default();
        let mut history = crate::history::History::open(hub.clone(), &figures).await?;
        // More than are asked for at once, and of no repository, so every loop needs them.
        for _ in 0..100 {
            let draft = Draft::new("evt.builder.built", json!({}));
            let place = builder.publish(draft).await?.place;
            let mut m = builder.read_at(&place).await?.context("no event")?;
            m.place = Place::new(hub::EVENTS, place.seq);
            history.take(&m, &figures).await?;
        }
        let made = history.made();
        let mut views = Vec::new();
        for repo in ["demo", "other"] {
            let target = Target {
                repo,
                issue: 101,
                pr: 1,
                head: "",
                main: "",
            };
            views.push(history.view(target, Default::default()).await?);
        }
        CALLS.with(|calls| calls.take());
        let asked = views
            .iter_mut()
            .map(|view| view.restore_visit_times(hub.as_ref(), made));
        for restored in join_all(asked).await {
            restored?;
        }
        for view in &views {
            assert_eq!(view.events.len(), 100);
            assert!(view.events.iter().all(|m| m.accepted_at().is_some()));
        }
        let (reads, _, _) = CALLS.with(|calls| calls.take());
        let asked = reads.iter().filter(|(k, _)| k.starts_with("read_at"));
        let times: Vec<_> = asked.map(|(_, times)| *times).collect();
        assert_eq!(times, [1; 100]);
        Ok(())
    };
    CALLS.scope(Default::default(), count).await
}

#[tokio::test(start_paused = true)]
async fn waiting_train() -> anyhow::Result<()> {
    CALLS
        .scope(
            Default::default(),
            crate::git::COUNTING.scope(git, async {
                for n in [10, 20, 40] {
                    measure(n, 4, 0).await?;
                }
                measure(10, 1, 0).await
            }),
        )
        .await
}

#[tokio::test(start_paused = true)]
async fn waiting_train_with_old_evidence() -> anyhow::Result<()> {
    let counted = crate::git::COUNTING.scope(git, async {
        for n in [10, 20, 40] {
            measure(n, 4, 60).await?;
        }
        Ok(())
    });
    CALLS
        .scope(
            Default::default(),
            MOVED.scope("2026-12-29T17:05:32Z", counted),
        )
        .await
}

#[tokio::test(start_paused = true)]
async fn conflict_belongs_to_both_ids_and_only_to_preview() -> anyhow::Result<()> {
    CALLS
        .scope(
            Default::default(),
            crate::git::COUNTING.scope(git, async {
                let ws = GitWorkspace::new().await?;
                for (main, head) in [(100, 99), (100, 99), (101, 99), (100, 98)] {
                    let tree = crate::git::preview(ws.batch_tree(&id(main), &id(head))).await?;
                    assert_eq!(tree.is_none(), head == 99);
                }
                assert!(ws.batch_tree(&id(100), &id(99)).await?.is_none());
                let (_, calls, _) = CALLS.with(|calls| calls.take());
                let merges: usize = calls
                    .iter()
                    .filter(|(key, _)| key.starts_with("merge-tree "))
                    .map(|(_, n)| n)
                    .sum();
                assert_eq!(merges, 4);
                Ok(())
            }),
        )
        .await
}

#[tokio::test(start_paused = true)]
async fn count_forwards_answer_once_and_doc_keys_from() -> anyhow::Result<()> {
    let (memory, clock) = MemoryHub::scripted();
    let count = Count(
        memory.connect("lander"),
        Arc::new(tokio::sync::Semaphore::new(0)),
        Arc::default(),
    );

    super::forward::answer_once_keeps_the_first_reply(&count, &memory, &clock).await?;

    count.doc_create("doc.lander.page.a", json!(1)).await?;
    count.doc_create("doc.lander.page.b", json!(2)).await?;
    CALLS
        .scope(Default::default(), async {
            let part = count
                .doc_keys_from("doc.lander.page.", Some("doc.lander.page.b"))
                .await?;
            assert_eq!(
                part,
                hub::KeyPart {
                    names: vec!["doc.lander.page.b".into()],
                    next: None,
                }
            );
            let (reads, _, _) = CALLS.with(|calls| calls.take());
            assert_eq!(
                reads.get("doc_keys_from (\"doc.lander.page.\", Some(\"doc.lander.page.b\"))"),
                Some(&1)
            );
            assert!(!reads.keys().any(|k| k.starts_with("doc_keys ")));
            Ok(())
        })
        .await
}
