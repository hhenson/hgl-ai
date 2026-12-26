//! The text of a review's receipt on its pull request (#3767).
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
            trouble.contains("demo#40 lacks a review receipt"),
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
