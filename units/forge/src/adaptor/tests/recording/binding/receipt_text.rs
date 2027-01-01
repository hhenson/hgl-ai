//! Review receipts, contract reads and withheld sign-offs on a pull request.
use super::*;
use hgl_ai_kit::Clock;
use tokio::task::JoinHandle;

const COMMENT: &str = "POST issues/40/comments";
const QUIET: &str = "retry_s 30";

struct Rig {
    bus: MemoryHub,
    clock: hgl_ai_kit::ScriptedClock,
    state: Arc<StdMutex<Forge>>,
    ingress: Arc<Ingress>,
    work: JoinHandle<()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.work.abort();
    }
}

fn working(ingress: &Arc<Ingress>) -> JoinHandle<()> {
    tokio::spawn(receipts::work(ingress.clone()))
}

/// The contract's example with findings, for PR 40 of task 12.
pub(super) fn example(id: &str, at: u64) -> Message {
    let dir = contracts();
    let file = "roles/evt.roles.receipt.v2.examples/ok/findings.json";
    let bytes = std::fs::read(dir.path().join(file)).unwrap();
    let mut m = Message::decode(&bytes, Place::new("EVT", at)).unwrap();
    m.env.id = id.into();
    m
}

fn draft(id: &str) -> Draft {
    let Message { env, body, .. } = example(id, 1);
    Draft::new(env.kind, body)
        .v(env.v)
        .id(env.id)
        .about(env.about.unwrap())
}

fn doc(id: &str) -> String {
    format!("doc.forge.receipt.{}", crate::fact::digest(&id))
}

fn marker(id: &str) -> String {
    format!("<!-- forge-receipt-{} -->", crate::fact::digest(&id))
}

impl Rig {
    async fn new() -> Self {
        let (bus, clock) = MemoryHub::scripted();
        let mut forge = Forge::default();
        forge.pulls.push(pull(40, BRANCH));
        let state = Arc::new(StdMutex::new(forge));
        let ingress = start(&bus, &state);
        let work = working(&ingress);
        Self {
            bus,
            clock,
            state,
            ingress,
            work,
        }
    }

    fn forge<T>(&self, f: impl FnOnce(&mut Forge) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }

    async fn hear(&self, m: &Message) -> Handled {
        let done = receipts::handle(&self.ingress, self.ingress.hub.as_ref(), m).await;
        self.idle().await;
        done
    }

    async fn idle(&self) {
        self.ingress.receipts.idle(self.clock.now()).await;
    }

    async fn later(&self) {
        let wait = ReceiptFigures::default().retry_s.into();
        self.clock.advance(chrono::Duration::seconds(wait));
        self.idle().await;
    }

    async fn restart(&mut self) {
        self.work.abort();
        self.ingress = start(&self.bus, &self.state);
        receipts::load(&self.ingress).await.unwrap();
        self.work = working(&self.ingress);
        self.idle().await;
    }

    fn comments(&self) -> Vec<String> {
        self.forge(|f| {
            let rows = f.comments.as_array().unwrap().iter();
            rows.map(|row| row["body"].as_str().unwrap().to_owned())
                .collect()
        })
    }

    fn trouble(&self) -> String {
        self.ingress.receipts.check().detail
    }
}

#[tokio::test(start_paused = true)]
async fn a_receipt_is_one_comment_with_its_whole_text() {
    let mut rig = Rig::new().await;
    let mut m = example("evt-1", 5);
    m.body["limitations"] = json!("Linux only.");
    for _ in 0..2 {
        assert_eq!(rig.hear(&m).await, Handled::Done);
        rig.restart().await;
    }
    let head = m.body["head"].as_str().unwrap();
    let main = m.body["main"].as_str().unwrap();
    let text = format!(
        "Review receipt: **findings** for head {head}, on main {main}.\n\n```text\n\
         Reviewer: seat-r, gpt, gpt-5, effort high\n\n\
         Evidence:\nOne P1.\n\n\
         Limitations:\nLinux only.\n\n\
         Rules that should have caught a finding:\n- PC-12\n\n\
         Disputes:\n- PC-10: false-positive\n```\n\n{}",
        marker("evt-1")
    );
    assert_eq!(rig.comments(), [text]);
    assert_eq!(rig.trouble(), QUIET);
    // The hub keeps no second copy of what the forge has.
    let saved = rig.ingress.hub.doc_get(&doc("evt-1")).await.unwrap();
    let saved = saved.unwrap().value;
    assert_eq!(
        (&saved["settled"], &saved["text"]),
        (&json!(true), &json!(""))
    );
    // One that a person deleted stays deleted, and the next review has its own.
    rig.forge(|f| f.comments = json!([]));
    rig.hear(&m).await;
    assert_eq!(rig.comments().len(), 0);
    rig.hear(&example("evt-2", 6)).await;
    assert_eq!(rig.comments().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_copy_of_the_issues_reads_the_comment_too() {
    let rig = Rig::new().await;
    rig.ingress.find.take_heard();
    let m = example("evt-1", 5);
    rig.hear(&m).await;
    let about = m.env.about.unwrap();
    let on = (about.repo.unwrap(), about.pr.unwrap());
    assert_eq!(rig.ingress.find.take_heard(), [on]);
}

#[tokio::test(start_paused = true)]
async fn what_the_reviewer_wrote_is_masked_and_stays_in_its_block() {
    let rig = Rig::new().await;
    let mut m = example("evt-1", 5);
    m.body["reviewer"] = json!({"kind":"worker","role":"review-final","repo":"demo","issue":12});
    // Built here, so that the source holds no local path.
    let home = ["/", "home"].concat();
    let evidence =
        format!("Ran with token=abc123 in {home}/someone/work.\r\n````\n@owner closes #7\u{1b}[0m");
    m.body["evidence"] = json!(evidence);
    rig.hear(&m).await;
    let text = rig.comments().pop().unwrap();
    assert!(text.contains("Reviewer: review-final, gpt"), "{text}");
    assert!(
        text.contains("Ran with [redacted] in [redacted]\n"),
        "{text}"
    );
    for gone in ["abc123", "someone", "\r", "\u{1b}"] {
        assert!(!text.contains(gone), "{gone:?}: {text}");
    }
    // The block's fence is longer than the one in the evidence.
    let parts: Vec<_> = text.split("\n`````").collect();
    assert_eq!(parts.len(), 3, "{text}");
    assert!(parts[1].contains("````\n@owner closes #7"), "{text}");
}

#[test]
fn only_the_block_of_a_shown_receipt_is_kept_from_the_closing_references() {
    let mut body = example("evt-1", 5).body;
    body["evidence"] = json!("It cites #7.\n```\ncloses #8\n```");
    for base in [None, Some(NEXT)] {
        if let Some(base) = base {
            body["review_base"] = json!(base);
        }
        let text = receipts::text(&body);
        assert_eq!(receipts::outside_block(&text), "````");
        // What somebody adds below it counts.
        let more = format!("{text}\n\ncloses #9");
        assert_eq!(receipts::outside_block(&more), "````\n\ncloses #9");
        // So does all of a comment of another form.
        for other in [
            format!("closes #9 {text}"),
            text.replace("on main", "on main #9"),
            text.trim_end_matches('`').to_owned(),
            "```text\n#9\n```".to_owned(),
        ] {
            assert_eq!(receipts::outside_block(&other), other);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_long_line_is_broken_and_a_long_text_is_cut_and_says_so() {
    let rig = Rig::new().await;
    let mut m = example("evt-1", 5);
    let words = "word ".repeat(60);
    m.body["evidence"] = json!(words);
    rig.hear(&m).await;
    let text = rig.comments().pop().unwrap();
    assert_eq!(text.matches("word").count(), 60);
    let long = |line: &&str| line.starts_with("word") && line.chars().count() > 101;
    assert_eq!(text.lines().filter(long).count(), 0, "{text}");
    assert!(!text.contains("left out"));
    let mut m = example("evt-2", 6);
    m.body["evidence"] = json!("é".repeat(70_000));
    rig.hear(&m).await;
    let text = rig.comments().pop().unwrap();
    assert!(text.chars().count() < 61_000);
    let end = format!(
        "\n```\n\nThe rest is left out: it is too long.\n\n{}",
        marker("evt-2")
    );
    assert!(text.ends_with(&end));
}

#[tokio::test(start_paused = true)]
async fn a_failure_is_told_and_tried_again_and_a_lost_answer_writes_no_second_one() {
    for answer in [Some(403), None] {
        let mut rig = Rig::new().await;
        rig.forge(|f| f.write_answers = vec![answer]);
        assert_eq!(rig.hear(&example("evt-1", 5)).await, Handled::Done);
        let trouble = rig.trouble();
        assert!(
            trouble.contains("demo#40 has a comment waiting"),
            "{trouble}"
        );
        // By the retry, or by a start.
        if answer.is_some() {
            rig.later().await;
        } else {
            rig.restart().await;
        }
        assert_eq!(rig.comments().len(), 1, "{answer:?}");
        assert_eq!(rig.trouble(), QUIET);
    }
    // The comment is there, and the note of that is not saved.
    let rig = Rig::new().await;
    rig.bus.cut(&doc("evt-1"), 1);
    rig.hear(&example("evt-1", 5)).await;
    assert!(rig.trouble().contains("the hub could not"));
    rig.later().await;
    assert_eq!(rig.forge(|f| f.written.clone()), [COMMENT]);
    assert_eq!(rig.trouble(), QUIET);
    // It is not saved at all: the kit gives it again.
    let rig = Rig::new().await;
    rig.bus.cut(&doc("evt-1"), 0);
    let m = example("evt-1", 5);
    assert!(matches!(rig.hear(&m).await, Handled::Stuck(_)));
    assert_eq!(rig.hear(&m).await, Handled::Done);
    assert_eq!(rig.comments().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_delayed_comment_commit_survives_retry_and_restart_without_a_second_post() {
    let mut rig = Rig::new().await;
    rig.forge(|f| f.delay_comment = true);
    rig.hear(&example("evt-1", 5)).await;
    rig.later().await;
    rig.restart().await;
    assert_eq!(rig.forge(|f| f.written.clone()), [COMMENT]);
    let trouble = rig.trouble();
    assert!(trouble.contains("does not say yet"), "{trouble}");
    rig.forge(Forge::arrive);
    rig.later().await;
    assert_eq!(rig.forge(|f| f.written.clone()), [COMMENT]);
    assert_eq!(rig.comments().len(), 1);
    assert_eq!(rig.trouble(), QUIET);
}

#[tokio::test(start_paused = true)]
async fn a_comment_that_never_arrived_is_sent_again_after_settlement() {
    let mut rig = Rig::new().await;
    rig.forge(|f| f.delay_comment = true);
    rig.hear(&example("evt-1", 5)).await;
    let settle = i64::from(WriteFigures::default().settle_s);
    rig.clock.advance(chrono::Duration::seconds(settle - 1));
    rig.restart().await;
    assert_eq!(rig.forge(|f| f.written.clone()), [COMMENT]);
    rig.later().await;
    assert_eq!(rig.forge(|f| f.written.clone()), [COMMENT, COMMENT]);
    assert_eq!(rig.comments().len(), 1);
    assert_eq!(rig.trouble(), QUIET);
}

#[tokio::test(start_paused = true)]
async fn a_marker_that_a_review_quotes_hides_no_comment() {
    let rig = Rig::new().await;
    let mut m = example("evt-1", 5);
    m.body["evidence"] = json!(format!("It has {}", marker("evt-2")));
    rig.hear(&m).await;
    // Nor does the marker of another author.
    let other = json!({"id":9,"user":{"id":8},"body":marker("evt-2")});
    rig.forge(|f| f.comments.as_array_mut().unwrap().push(other));
    rig.hear(&example("evt-2", 6)).await;
    assert_eq!(rig.forge(|f| f.written.len()), 2);
}

#[tokio::test(start_paused = true)]
async fn only_a_bridges_receipt_for_a_repository_of_ours_is_shown() {
    let mut rig = Rig::new().await;
    let mut foreign = example("evt-1", 5);
    foreign.env.sender = "lander".into();
    let mut other = example("evt-2", 6);
    other.env.about.as_mut().unwrap().pr = Some(39);
    let mut broken = example("evt-3", 7);
    broken.body["verdict"] = json!("maybe");
    for m in [foreign, other, broken] {
        assert!(matches!(rig.hear(&m).await, Handled::Refused(_)));
    }
    // One that v3 only follows has no row.
    let mut followed = example("evt-4", 8);
    followed.env.about.as_mut().unwrap().repo = Some("other".into());
    followed.body["repo"] = json!("other");
    assert_eq!(rig.hear(&followed).await, Handled::Done);
    // A configured row without a matching repository writes nothing either.
    rig.work.abort();
    rig.ingress = start(&rig.bus, &rig.state);
    Arc::get_mut(&mut rig.ingress).unwrap().rows = rows(&["demo", "missing"]);
    rig.work = working(&rig.ingress);
    let mut missing = example("evt-5", 9);
    missing.env.about.as_mut().unwrap().repo = Some("missing".into());
    missing.body["repo"] = json!("missing");
    assert_eq!(rig.hear(&missing).await, Handled::Done);
    assert_eq!(rig.comments().len(), 0);
}

#[tokio::test(start_paused = true)]
async fn the_first_start_leaves_out_what_was_there_and_a_later_one_finds_what_it_missed() {
    let mut rig = Rig::new().await;
    rig.bus
        .rights(&json!({"unit":"bridge","identity":"bridge","per_host":true}));
    rig.bus.grant("bridge", "evt.roles.>");
    // No consumer gives these.
    let bridge = rig.bus.connect("bridge.host-a");
    let old = bridge.publish(draft("evt-1")).await.unwrap().place;
    // Nor is it shown where a new consumer gives it, also after another start.
    for _ in 0..2 {
        rig.restart().await;
        let done = rig.hear(&example("evt-1", old.seq)).await;
        assert_eq!(done, Handled::Done);
        assert_eq!(rig.comments().len(), 0);
    }
    let sent = bridge.publish(draft("evt-2")).await.unwrap().place;
    rig.restart().await;
    assert_eq!(rig.comments().len(), 1);
    assert!(rig.comments()[0].ends_with(&marker("evt-2")));
    // A delivery after all writes nothing more.
    rig.hear(&example("evt-2", sent.seq)).await;
    rig.restart().await;
    assert_eq!(rig.comments().len(), 1);
    assert_eq!(rig.trouble(), QUIET);
}

pub(super) fn designer_read(kind: &str, id: &str, at: u64, said: &str) -> Message {
    let mut m = example(id, at);
    m.env.kind = kind.into();
    m.env.v = if kind == receipts::BLOCKED { 1 } else { 2 };
    m.env.role = Some("designer".into());
    let about = m.env.about.as_mut().unwrap();
    about.head = Some(HEAD.into());
    about.step = Some("read-contract".into());
    m.body = json!({"text": said});
    m
}

#[tokio::test(start_paused = true)]
async fn designer_reads_are_masked_and_posted_once_with_the_head_and_place() {
    let mut rig = Rig::new().await;
    let said = format!(
        "First edit: token=abc123.\nSecond edit:\n````\n{}\nThird edit: closes #7.",
        "details ".repeat(150)
    );
    for (kind, outcome, seq) in [
        (receipts::BLOCKED, "blocked", 5),
        (receipts::DONE, "passed", 6),
    ] {
        let m = designer_read(kind, outcome, seq, &said);
        // Forgejo keeps the comment, but the worker loses the POST answer.
        rig.forge(|f| f.write_answers = vec![None]);
        assert_eq!(rig.hear(&m).await, Handled::Done);
        assert!(rig.trouble().contains("demo#40 has a comment waiting"));
        rig.restart().await;
        assert_eq!(rig.hear(&m).await, Handled::Done);
        assert_eq!(rig.trouble(), QUIET);
        let comments = rig.comments();
        let text = comments.last().unwrap();
        assert!(text.starts_with(&format!(
            "Designer contract read: **{outcome}** for head {HEAD} at EVT {seq}.\n\n`````text\n"
        )));
        assert!(text.contains("First edit: [redacted]"));
        assert!(!text.contains("abc123"));
        assert!(text.contains("Second edit:"));
        assert!(text.contains("Third edit: closes #7."));
        assert_eq!(
            receipts::outside_block(text),
            format!("`````\n\n{}", marker(outcome))
        );
    }
    assert_eq!(rig.comments().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_withheld_sign_off_survives_a_lost_answer_and_replay_in_full() {
    let mut rig = Rig::new().await;
    let said = format!(
        "First edit.\n{}\ntoken=abc123\n````\ncloses #7\n{}\n{}\nLast edit.",
        "é".repeat(59_982),
        "patch line with spaces ".repeat(20),
        "字".repeat(60_000)
    );
    let mut m = designer_read(receipts::BLOCKED, "objection", 17, &said);
    m.env.role = Some("architect".into());
    let about = m.env.about.as_mut().unwrap();
    about.issue = None;
    about.step = None;
    rig.forge(|f| f.write_answers = vec![None]);
    assert_eq!(rig.hear(&m).await, Handled::Done);
    assert!(rig.trouble().contains("demo#40 has a comment waiting"));
    rig.restart().await;
    assert_eq!(rig.hear(&m).await, Handled::Done);
    assert_eq!(rig.trouble(), QUIET);
    let comments = rig.comments();
    assert_eq!(comments.len(), 3);
    let mut full = String::new();
    for (index, text) in comments.iter().enumerate() {
        let number = index + 1;
        assert!(text.starts_with(&format!(
            "Architect sign-off: **withheld** for head {HEAD} at EVT 17, part {number} of 3.\n\n"
        )));
        let (_, block) = text.split_once("text\n").unwrap();
        let outside = receipts::outside_block(text);
        assert!(outside.contains("<!-- forge-receipt-"));
        assert!(!outside.contains("#7"));
        full.push_str(
            block
                .strip_suffix(outside)
                .unwrap()
                .strip_suffix('\n')
                .unwrap(),
        );
        let edited = format!("{text}\n\ncloses #8");
        assert!(receipts::outside_block(&edited).ends_with("closes #8"));
    }
    assert_eq!(full, said.replace("token=abc123", "[redacted]"));
    assert_eq!(rig.forge(|f| f.written.len()), 3);
}

#[tokio::test(start_paused = true)]
async fn only_a_bridges_own_objection_naming_a_pr_and_head_is_posted() {
    let rig = Rig::new().await;
    let mut valid = designer_read(receipts::BLOCKED, "objection", 5, "Change this.");
    valid.env.role = Some("architect".into());
    let mut refused = valid.clone();
    refused.body["commit_refused"] = json!({"turn":"turn","at":[]});
    let mut passed = valid.clone();
    passed.env.kind = receipts::DONE.into();
    passed.env.v = 2;
    let mut foreign = valid.clone();
    foreign.env.sender = "coordinator".into();
    let mut no_pr = valid.clone();
    no_pr.env.about.as_mut().unwrap().pr = None;
    let mut no_head = valid.clone();
    no_head.env.about.as_mut().unwrap().head = None;
    for m in [refused, passed, foreign, no_pr, no_head] {
        assert_eq!(rig.hear(&m).await, Handled::Done);
    }
    assert!(rig.comments().is_empty());
    assert_eq!(rig.hear(&valid).await, Handled::Done);
    assert_eq!(rig.comments().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn only_a_bridges_designer_contract_read_for_a_ready_repository_is_posted() {
    let rig = Rig::new().await;
    for kind in [receipts::BLOCKED, receipts::DONE] {
        let valid = designer_read(kind, "read", 5, "Here is the read.");
        let mut other_role = valid.clone();
        other_role.env.role = Some("impl".into());
        let mut other_sender = valid.clone();
        other_sender.env.sender = "coordinator".into();
        let mut other_step = valid.clone();
        other_step.env.about.as_mut().unwrap().step = Some("review".into());
        let mut no_pr = valid.clone();
        no_pr.env.about.as_mut().unwrap().pr = None;
        let mut no_head = valid.clone();
        no_head.env.about.as_mut().unwrap().head = None;
        let mut other_repo = valid;
        other_repo.env.about.as_mut().unwrap().repo = Some("other".into());
        for m in [
            other_role,
            other_sender,
            other_step,
            no_pr,
            no_head,
            other_repo,
        ] {
            assert_eq!(rig.hear(&m).await, Handled::Done);
        }
    }
    assert!(rig.comments().is_empty());
}

pub(super) fn read_draft(m: Message) -> Draft {
    Draft::new(m.env.kind, m.body)
        .v(m.env.v)
        .id(m.env.id)
        .about(m.env.about.unwrap())
        .from_parts(
            hgl_ai_kit::Seat::Topic {
                name: "designer".into(),
                repo: "demo".into(),
                issue: 12,
            },
            "designer",
        )
}

#[tokio::test(start_paused = true)]
async fn the_first_start_recovers_both_kinds_of_retained_designer_read() {
    let mut rig = Rig::new().await;
    rig.bus
        .rights(&json!({"unit":"bridge","identity":"bridge","per_host":true}));
    rig.bus.grant("bridge", "evt.roles.>");
    let bridge = rig.bus.connect("bridge.host-a");
    let mut reads = [
        designer_read(receipts::BLOCKED, "before-blocked", 0, "Earlier edits."),
        designer_read(receipts::DONE, "before-passed", 0, "Earlier approval."),
    ];
    for read in &mut reads {
        read.place = bridge
            .publish(read_draft(read.clone()))
            .await
            .unwrap()
            .place;
    }

    rig.restart().await;
    let comments = rig.comments();
    assert_eq!(comments.len(), 2);
    for read in &reads {
        let text = comments
            .iter()
            .find(|text| text.ends_with(&marker(&read.env.id)))
            .unwrap();
        assert!(text.contains(&format!("at EVT {}.", read.place.seq)));
        assert!(text.contains(read.body["text"].as_str().unwrap()));
    }

    for read in &reads {
        assert_eq!(rig.hear(read).await, Handled::Done);
    }
    rig.restart().await;
    assert_eq!(rig.comments(), comments);
}

#[tokio::test(start_paused = true)]
async fn an_upgrade_recovers_an_objection_behind_the_saved_designer_position() {
    const DESIGNER: &str = "doc.forge.contract-read-blocked";
    const ARCHITECT: &str = "doc.forge.architect-objection";
    let mut rig = Rig::new().await;
    rig.bus
        .rights(&json!({"unit":"bridge","identity":"bridge","per_host":true}));
    rig.bus.grant("bridge", "evt.roles.>");
    let bridge = rig.bus.connect("bridge.host-a");
    rig.restart().await;
    // Before the upgrade only the designer had a saved position.
    let hub = &rig.ingress.hub;
    let saved = hub.doc_get(ARCHITECT).await.unwrap().unwrap();
    hub.doc_delete(ARCHITECT, saved.revision).await.unwrap();
    let draft = Draft::new(receipts::BLOCKED, json!({"text": "Earlier objection."}))
        .id("earlier")
        .about(example("earlier", 0).env.about.unwrap())
        .from_seat("arch", "architect");
    let earlier = bridge.publish(draft).await.unwrap().place;
    let mut read = designer_read(receipts::BLOCKED, "later", 0, "Later edits.");
    read.place = bridge
        .publish(read_draft(read.clone()))
        .await
        .unwrap()
        .place;
    assert!(earlier.seq < read.place.seq);
    assert_eq!(rig.hear(&read).await, Handled::Done);
    assert_eq!(
        hub.doc_get(DESIGNER).await.unwrap().unwrap().value["seq"],
        read.place.seq
    );
    assert_eq!(rig.comments().len(), 1);

    rig.restart().await;
    let comments = rig.comments();
    assert_eq!(comments.len(), 2);
    assert!(comments[1].contains(&format!("at EVT {}, part 1 of 1.", earlier.seq)));
    assert!(comments[1].contains("Earlier objection."));
    rig.restart().await;
    assert_eq!(rig.comments(), comments);
}

#[tokio::test(start_paused = true)]
async fn a_later_receipt_does_not_skip_a_designer_read_on_restart() {
    let mut rig = Rig::new().await;
    rig.bus
        .rights(&json!({"unit":"bridge","identity":"bridge","per_host":true}));
    rig.bus.grant("bridge", "evt.roles.>");
    let bridge = rig.bus.connect("bridge.host-a");
    rig.restart().await;
    // The consumer only gives the later receipt. Restart reads the missed block.
    let m = designer_read(receipts::BLOCKED, "missed-read", 2, "Later edits.");
    let read = bridge.publish(read_draft(m)).await.unwrap().place;
    let receipt = bridge.publish(draft("later-receipt")).await.unwrap().place;
    rig.hear(&example("later-receipt", receipt.seq)).await;
    assert_eq!(rig.comments().len(), 1);
    rig.restart().await;
    let comments = rig.comments();
    assert_eq!(comments.len(), 2);
    assert!(comments[1].contains(&format!("at EVT {}.", read.seq)));
    assert!(comments[1].ends_with(&marker("missed-read")));
}

#[tokio::test(start_paused = true)]
async fn replay_of_a_cut_contract_scan_renews_the_page_once_before_advancing() {
    const CURSOR: &str = "doc.forge.contract-read-done";
    const PAGE: &str = "doc.forge.owed.v2.receipt";
    let (bus, _) = MemoryHub::scripted();
    bus.rights(&json!({"unit":"bridge","identity":"bridge","per_host":true}));
    bus.grant("bridge", "evt.roles.>");
    let bridge = bus.connect("bridge.host-a");
    let state = Arc::new(StdMutex::new(Forge::default()));
    let mut read = designer_read(receipts::DONE, "read", 0, "Earlier approval.");
    for n in 0..64 {
        read.env.id = format!("read-{n}");
        bridge.publish(read_draft(read.clone())).await.unwrap();
    }

    // Stop after saving all the comments, just before committing the position.
    bus.cut(CURSOR, 0);
    assert!(receipts::load(&start(&bus, &state)).await.is_err());
    let hub = bus.connect(ROLE);
    assert!(hub.doc_get(CURSOR).await.unwrap().is_none());
    let old = hub.doc_get(PAGE).await.unwrap().unwrap();
    let tokens = old.value["entries"].as_object().unwrap();
    assert_eq!(tokens.len(), 64);
    let before = bus.writes().len();

    receipts::load(&start(&bus, &state)).await.unwrap();
    let saved = hub.doc_get(PAGE).await.unwrap().unwrap();
    let cursor = hub.doc_get(CURSOR).await.unwrap().unwrap();
    assert!(saved.revision < cursor.revision);
    for (key, token) in tokens {
        let renewed = &saved.value["entries"][key.as_str()];
        assert!(renewed.is_string() && renewed != token, "{key}");
    }
    let bytes: usize = bus
        .writes()
        .iter()
        .skip(before)
        .filter(|write| write.name.starts_with("doc.forge.owed."))
        .map(|write| serde_json::to_vec(&write.value).unwrap().len())
        .sum();
    assert_eq!(bytes, serde_json::to_vec(&saved.value).unwrap().len());
}
