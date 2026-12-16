//! `hgl-ai note resend`: send again notes the bridge dead-lettered (hgl-ai#1084): those
//! of a seat refused for quota before the refusal was known as one. Since hgl-ai#1023 a
//! failed run publishes a `failed` event, so `--since` reads only notices written before
//! that change; `--seat`/`--seq` still sends any named note again.

use std::collections::BTreeSet;

use anyhow::bail;
use hgl_ai_bus::{Bus, StreamNote};
use hgl_ai_proto::{Kind, Note, Seat, TaskKey};

use super::super::{Ctx, EXIT_FAIL, EXIT_OK};

/// Notes read from the hub per page.
const PAGE: usize = 256;

#[derive(clap::Args)]
#[command(group = clap::ArgGroup::new("which").required(true).args(["seq", "since"]))]
pub(super) struct ResendArgs {
    /// The seat the notes were for; with `--since`, only that seat's dead letters.
    #[arg(long, value_name = "SEAT", required_unless_present = "since")]
    seat: Option<Seat>,
    /// Stream sequence of a note to send again (repeatable), as its dead letter names it.
    #[arg(long, value_name = "N", requires = "seat")]
    seq: Vec<u64>,
    /// Every note whose dead-letter notice was sent at or after this time (`YYYYMMDDTHHMMSSZ`), before hgl-ai#1023.
    #[arg(long, value_name = "STAMP", value_parser = stamp)]
    since: Option<String>,
    /// With `--since`: only dead letters sent at or before this time.
    #[arg(long, value_name = "STAMP", value_parser = stamp, requires = "since")]
    until: Option<String>,
    /// Print what would be sent; send nothing.
    #[arg(long)]
    dry_run: bool,
}

fn stamp(s: &str) -> Result<String, String> {
    hgl_ai_proto::parse_stamp(s)
        .map(|_| s.to_string())
        .ok_or_else(|| format!("invalid time {s:?}: use YYYYMMDDTHHMMSSZ (UTC)"))
}

/// Every subject a note to `seat` can be on: its own, the owner's, the screen's,
/// builders', build-recovery notices, and broadcasts (PROTO-20, hgl-ai#1383).
fn subjects(seat: &Seat) -> Vec<String> {
    vec![
        seat.subject(),
        seat.owner_subject(),
        seat.screen_subject(),
        seat.builder_subject(),
        seat.build_recovery_subject(),
        Seat::broadcast().subject(),
    ]
}

/// What `resend` needs of the hub.
pub(super) trait Hub {
    /// One page of the notes on `subjects` from stream sequence `from`, and the last
    /// sequence read (`None`: none).
    async fn page(
        &self,
        subjects: &[String],
        from: u64,
    ) -> anyhow::Result<(Vec<StreamNote>, Option<u64>)>;
    /// The sequence of a note on `subjects` after `after` sent with `msg_id`, if any.
    async fn sent_with_id(
        &self,
        subjects: &[String],
        after: u64,
        msg_id: &str,
    ) -> anyhow::Result<Option<u64>>;
    /// The sequence of the note that ended `task` for `seat`, if it ended.
    async fn ended(&self, seat: &Seat, task: &TaskKey) -> anyhow::Result<Option<u64>>;
    /// Publish `note` with `msg_id`; its sequence.
    async fn send(&self, note: &Note, msg_id: &str, source: u64) -> anyhow::Result<u64>;
}

struct Sender<'a> {
    bus: &'a Bus,
    cfg: &'a hgl_ai_config::Config,
    stream: String,
}

impl Hub for Sender<'_> {
    async fn page(
        &self,
        subjects: &[String],
        from: u64,
    ) -> anyhow::Result<(Vec<StreamNote>, Option<u64>)> {
        Ok(self
            .bus
            .read_subjects_page(subjects.to_vec(), from, PAGE, None)
            .await?)
    }
    async fn sent_with_id(
        &self,
        subjects: &[String],
        after: u64,
        msg_id: &str,
    ) -> anyhow::Result<Option<u64>> {
        let mut from = after + 1;
        loop {
            let (notes, last) = self
                .bus
                .read_subjects_page(subjects.to_vec(), from, PAGE, Some(msg_id))
                .await?;
            if let Some(n) = notes.first() {
                return Ok(Some(n.seq));
            }
            match last {
                Some(last) => from = last + 1,
                None => return Ok(None),
            }
        }
    }
    async fn ended(&self, seat: &Seat, task: &TaskKey) -> anyhow::Result<Option<u64>> {
        let start = self.stream.parse::<i128>()?;
        Ok(self
            .bus
            .ended_marker(seat, task)
            .await?
            .filter(|(_, at)| *at >= start)
            .map(|(seq, _)| seq))
    }
    async fn send(&self, note: &Note, msg_id: &str, source: u64) -> anyhow::Result<u64> {
        Box::pin(super::super::land::check_note(
            self.cfg,
            note,
            Some(self.bus),
        ))
        .await?;
        if note.kind == Kind::Assign {
            let settings = hgl_ai_gh::Settings::from_config(self.cfg)?;
            let dispatch = hgl_ai_gh::cap::Dispatch::new(
                &settings,
                self.bus,
                hgl_ai_gh::exec::GhLaunch::Operator,
            );
            return match Box::pin(dispatch.replay(note, source, &self.stream)).await? {
                hgl_ai_gh::cap::Admission::Sent(receipt) => Ok(receipt.seq),
                hgl_ai_gh::cap::Admission::Refused(why) => bail!("{why}"),
            };
        }
        Ok(self.bus.send_with_id(note, msg_id).await?.seq)
    }
}

pub(super) async fn run(ctx: &Ctx, a: ResendArgs) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    let controller = cfg.controller()?;
    let bus = Bus::connect(&cfg).await?;
    let mut out = hgl_ai_output::stdout().lock();
    let failed = resend(
        &Sender {
            bus: &bus,
            cfg: &cfg,
            stream: bus.notes_tail().await?.0,
        },
        &controller,
        &a,
        &mut out,
    )
    .await?;
    Ok(if failed { EXIT_FAIL } else { EXIT_OK })
}

/// Send the chosen notes again; one line each on `out`. Whether a send failed.
pub(super) async fn resend(
    hub: &impl Hub,
    controller: &Seat,
    a: &ResendArgs,
    out: &mut impl std::io::Write,
) -> anyhow::Result<bool> {
    let wanted: BTreeSet<(Seat, u64)> = match (&a.since, &a.seat) {
        (Some(since), _) => {
            dead_letters(hub, controller, since, a.until.as_deref(), a.seat.as_ref()).await?
        }
        (None, Some(seat)) => a.seq.iter().map(|s| (seat.clone(), *s)).collect(),
        (None, None) => bail!("--seat with --seq, or --since"),
    };
    if wanted.is_empty() {
        writeln!(out, "no dead-lettered notes found")?;
    }
    let mut failed = false;
    for (seat, seq) in wanted {
        let line = match one(hub, &seat, seq, a.dry_run).await {
            Ok(line) => line,
            Err(e) => {
                failed = true;
                format!("not sent: {e:#}")
            }
        };
        writeln!(out, "{seat} seq {seq}: {line}")?;
    }
    Ok(failed)
}

/// The notes named by the dead letters the controller seat got in the window.
async fn dead_letters(
    hub: &impl Hub,
    controller: &Seat,
    since: &str,
    until: Option<&str>,
    only: Option<&Seat>,
) -> anyhow::Result<BTreeSet<(Seat, u64)>> {
    let mut found = BTreeSet::new();
    let mut from = 1;
    loop {
        // The bridge sends a dead letter as the seat, so it is on the controller's subject.
        let (notes, last) = hub.page(&[controller.subject()], from).await?;
        for n in notes {
            // Compact stamps compare in time order.
            let at = n.note.created_at.as_str();
            if at < since || until.is_some_and(|u| at > u) {
                continue;
            }
            if let Some((seat, seq)) = hgl_ai_bridge::dead_letter_of(&n.note.body)
                && only.is_none_or(|s| *s == seat)
            {
                found.insert((seat, seq));
            }
        }
        match last {
            Some(last) => from = last + 1,
            None => return Ok(found),
        }
    }
}

/// Send note `seq` of `seat` again, as it was; what happened.
async fn one(hub: &impl Hub, seat: &Seat, seq: u64, dry_run: bool) -> anyhow::Result<String> {
    let subjects = subjects(seat);
    let (notes, _) = hub.page(&subjects, seq).await?;
    let Some(stored) = notes.into_iter().find(|n| n.seq == seq) else {
        return Ok("not found: past the hub's 14 days, or not a note to the seat".into());
    };
    if stored.subject == seat.builder_subject()
        || hgl_ai_proto::is_builder_note_subject(&stored.subject)
    {
        return Ok(format!(
            "skipped: protected builder note on {}; broker redelivery or builder recovery retains authority",
            stored.subject
        ));
    }
    if stored.subject == seat.build_recovery_subject()
        || hgl_ai_proto::is_build_recovery_note_subject(&stored.subject)
    {
        return Ok(format!(
            "skipped: protected build-recovery note on {}; broker redelivery or coordinator recovery retains authority",
            stored.subject
        ));
    }
    let note = stored.note;
    if note.recipient.is_broadcast() {
        return Ok(format!(
            "skipped: a broadcast; send it to {seat} with `hgl-ai note send`"
        ));
    }
    if note.kind == Kind::Tick {
        return Ok("skipped: a tick (the console sends the next)".into());
    }
    if hgl_ai_bridge::dead_letter_of(&note.body).is_some() {
        return Ok("skipped: a dead letter itself".into());
    }
    // The senders `note send` refuses: they speak only through the console or as builds.
    if note.sender.is_reserved() && !note.sender.is_screen() {
        return Ok(format!(
            "skipped: only the console speaks as {}",
            note.sender
        ));
    }
    if hgl_ai_proto::build::is_build_address(&note.sender) {
        return Ok(format!(
            "skipped: from the build address {}; run the build again",
            note.sender
        ));
    }
    let id = hgl_ai_proto::resend_note_id(seat, seq);
    if let Some(again) = hub.sent_with_id(&subjects, seq, &id).await? {
        return Ok(format!("skipped: already sent again as seq {again}"));
    }
    if let Some(task) = note.task()
        && let Some(end) = hub.ended(seat, &task).await?
        && end > seq
    {
        return Ok(format!(
            "skipped: {}#{} ended after it (seq {end})",
            task.repo, task.issue
        ));
    }
    note.validate()?;
    let what = format!("{} from {}", note.kind, note.sender);
    if dry_run {
        return Ok(format!("would send again ({what})"));
    }
    let again = hub.send(&note, &id, seq).await?;
    Ok(format!("sent again as seq {again} ({what})"))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn seat(s: &str) -> Seat {
        Seat::new(s).unwrap()
    }

    #[derive(Default)]
    struct Fake {
        /// Each note with the `Nats-Msg-Id` it was sent with, if `send` sent it.
        notes: Mutex<Vec<(StreamNote, Option<String>)>>,
        ended: Vec<(Seat, TaskKey, u64)>,
    }

    impl Fake {
        fn push(&self, note: Note) -> u64 {
            self.publish(note, None)
        }
        fn push_on(&self, subject: String, note: Note, id: Option<&str>) -> u64 {
            let mut notes = self.notes.lock().unwrap();
            let seq = notes.len() as u64 + 1;
            notes.push((
                StreamNote::with_meta(seq, subject, id.map(String::from), note),
                id.map(String::from),
            ));
            seq
        }
        fn publish(&self, note: Note, id: Option<&str>) -> u64 {
            let subject = note.subject();
            self.push_on(subject, note, id)
        }
        fn count(&self) -> usize {
            self.notes.lock().unwrap().len()
        }
        fn note(&self, seq: u64) -> Note {
            self.notes.lock().unwrap()[seq as usize - 1].0.note.clone()
        }
    }

    impl Hub for Fake {
        async fn page(
            &self,
            subjects: &[String],
            from: u64,
        ) -> anyhow::Result<(Vec<StreamNote>, Option<u64>)> {
            // Two per page, so paging is exercised; each note on its own subject.
            let page: Vec<StreamNote> = self
                .notes
                .lock()
                .unwrap()
                .iter()
                .map(|(n, _)| n)
                .filter(|n| n.seq >= from && subjects.contains(&n.subject))
                .take(2)
                .cloned()
                .collect();
            let last = page.last().map(|n| n.seq);
            Ok((page, last))
        }
        async fn sent_with_id(
            &self,
            subjects: &[String],
            after: u64,
            msg_id: &str,
        ) -> anyhow::Result<Option<u64>> {
            Ok(self
                .notes
                .lock()
                .unwrap()
                .iter()
                .find(|(n, id)| {
                    n.seq > after && id.as_deref() == Some(msg_id) && subjects.contains(&n.subject)
                })
                .map(|(n, _)| n.seq))
        }
        async fn ended(&self, seat: &Seat, task: &TaskKey) -> anyhow::Result<Option<u64>> {
            Ok(self
                .ended
                .iter()
                .find(|(s, t, _)| s == seat && t == task)
                .map(|(_, _, seq)| *seq))
        }
        async fn send(&self, note: &Note, msg_id: &str, _source: u64) -> anyhow::Result<u64> {
            Ok(self.publish(note.clone(), Some(msg_id)))
        }
    }

    fn note(from: &str, to: &str, kind: Kind, issue: u64, at: &str) -> Note {
        let mut n = Note::new(seat(from), seat(to), kind, "the work");
        if issue > 0 {
            n.repo = Some("demo".into());
            n.issue = issue;
        }
        if kind.needs_head() {
            n.head = Some("a".repeat(40));
        }
        n.created_at = at.into();
        n
    }

    /// A dead letter as the bridge sends it to the controller.
    fn dead_letter(fake: &Fake, of: &Seat, seq: u64, at: &str) {
        let body = format!(
            "[bridge] Dead letter: build-1/{of}: note seq {seq} (note from claude) failed 5 times and is dropped, not retried. Last failure: exit 3: Third-party quota reached. Fix the cause and send it again. The note:\n\n--- seq={seq}"
        );
        let mut n = Note::new(of.clone(), seat("controller"), Kind::Note, body);
        n.created_at = at.into();
        fake.push(n);
    }

    fn args(
        seat: Option<&str>,
        seq: &[u64],
        since: Option<&str>,
        until: Option<&str>,
    ) -> ResendArgs {
        ResendArgs {
            seat: seat.map(super::tests::seat),
            seq: seq.to_vec(),
            since: since.map(String::from),
            until: until.map(String::from),
            dry_run: false,
        }
    }

    async fn lines(fake: &Fake, a: &ResendArgs) -> (bool, Vec<String>) {
        let mut out = Vec::new();
        let failed = resend(fake, &seat("controller"), a, &mut out)
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        (failed, text.lines().map(String::from).collect())
    }

    /// hgl-ai#1084: the dead letters of a window name the notes; each runnable one is sent
    /// again as it was, once; ticks, dead letters, ended tasks and other windows are not.
    #[tokio::test]
    async fn resend_sends_the_dead_letters_of_a_window_again_once() {
        let fake = Fake {
            ended: vec![(
                seat("w1"),
                TaskKey {
                    repo: "demo".into(),
                    issue: 9,
                },
                100,
            )],
            ..Fake::default()
        };
        let w1 = seat("w1");
        let controller = seat("controller");
        let assign = fake.push(note(
            "controller",
            "w1",
            Kind::Assign,
            3,
            "20261204T225000Z",
        ));
        let ended = fake.push(note("controller", "w1", Kind::Note, 9, "20261204T225100Z"));
        let mut tick = note("console", "controller", Kind::Tick, 0, "20261204T225500Z");
        tick.body = "tick\n".into();
        let tick = fake.push(tick);
        let reply = fake.push(note(
            "w1",
            "controller",
            Kind::Question,
            3,
            "20261204T225600Z",
        ));
        let built = fake.push(note(
            "builder-x1",
            "controller",
            Kind::Receipt,
            3,
            "20261204T225700Z",
        ));
        // On `hgl.notes.screen.w1` and `hgl.notes.all`, not `hgl.notes.w1`.
        let mut screen = note("controller", "w1", Kind::Note, 3, "20261204T225800Z");
        screen.sender = Seat::screen();
        let screen = fake.push(screen);
        let mut all = note("controller", "w1", Kind::Note, 0, "20261204T225900Z");
        all.recipient = Seat::broadcast();
        let all = fake.push(all);
        let earlier = fake.push(note("controller", "w1", Kind::Note, 4, "20261204T200000Z"));
        dead_letter(&fake, &w1, earlier, "20261204T200500Z");
        dead_letter(&fake, &w1, assign, "20261204T225500Z");
        dead_letter(&fake, &w1, ended, "20261204T225600Z");
        dead_letter(&fake, &controller, tick, "20261204T230000Z");
        dead_letter(&fake, &controller, reply, "20261204T230100Z");
        dead_letter(&fake, &controller, built, "20261204T230200Z");
        dead_letter(&fake, &w1, screen, "20261204T230300Z");
        dead_letter(&fake, &w1, all, "20261204T230400Z");
        let window = args(
            None,
            &[],
            Some("20261204T225400Z"),
            Some("20261205T013000Z"),
        );

        let mut dry = args(None, &[], Some("20261204T225400Z"), None);
        dry.dry_run = true;
        let before = fake.count();
        let (failed, out) = lines(&fake, &dry).await;
        assert!(!failed);
        assert_eq!(fake.count(), before, "a dry run sends nothing");
        assert!(
            out.contains(&format!(
                "w1 seq {assign}: would send again (assign from controller)"
            )),
            "{out:?}"
        );

        let (failed, out) = lines(&fake, &window).await;
        assert!(!failed, "{out:?}");
        // By seat, then sequence: the reply to the controller goes first.
        let again = before as u64 + 1;
        assert_eq!(
            out,
            [
                format!("controller seq {tick}: skipped: a tick (the console sends the next)"),
                format!("controller seq {reply}: sent again as seq {again} (question from w1)"),
                format!(
                    "controller seq {built}: skipped: from the build address builder-x1; run the build again"
                ),
                format!(
                    "w1 seq {assign}: sent again as seq {} (assign from controller)",
                    again + 1
                ),
                format!("w1 seq {ended}: skipped: demo#9 ended after it (seq 100)"),
                format!(
                    "w1 seq {screen}: sent again as seq {} (note from screen)",
                    again + 2
                ),
                format!(
                    "w1 seq {all}: skipped: a broadcast; send it to w1 with `hgl-ai note send`"
                ),
            ]
        );
        assert_eq!(
            fake.note(again + 1),
            fake.note(assign),
            "sent again as it was"
        );
        assert_eq!(fake.note(again + 2).subject(), "hgl.notes.screen.w1");
        assert_eq!(
            fake.notes.lock().unwrap()[again as usize].1.as_deref(),
            Some(format!("resend/w1/{assign}").as_str())
        );

        // Run again: nothing goes twice.
        let (_, out) = lines(&fake, &window).await;
        assert!(
            out.contains(&format!(
                "w1 seq {assign}: skipped: already sent again as seq {}",
                again + 1
            )),
            "{out:?}"
        );
        assert!(
            out.contains(&format!(
                "w1 seq {screen}: skipped: already sent again as seq {}",
                again + 2
            )),
            "{out:?}"
        );
        // Only one seat's dead letters, and one note named directly.
        let mut only = args(Some("w1"), &[], Some("20261204T190000Z"), None);
        only.dry_run = true;
        let (_, out) = lines(&fake, &only).await;
        assert!(out.iter().all(|l| l.starts_with("w1 ")), "{out:?}");
        assert!(
            out.contains(&format!(
                "w1 seq {earlier}: would send again (note from controller)"
            )),
            "{out:?}"
        );
        let (_, out) = lines(&fake, &args(Some("w1"), &[earlier, 999], None, None)).await;
        assert_eq!(
            out,
            [
                format!(
                    "w1 seq {earlier}: sent again as seq {} (note from controller)",
                    again + 3
                ),
                "w1 seq 999: not found: past the hub's 14 days, or not a note to the seat".into(),
            ]
        );
    }

    #[tokio::test]
    async fn resend_finds_and_explicitly_skips_protected_builder_and_recovery_notes() {
        let fake = Fake::default();
        let w1 = seat("w1");
        let builder_note = note("builder-lab1", "w1", Kind::Receipt, 10, "20261207T120000Z");
        let seq_builder = fake.push_on(
            w1.builder_subject(),
            builder_note,
            Some("build-receipt-1-w1"),
        );
        let recovery_note = note("coord", "w1", Kind::Receipt, 10, "20261207T120100Z");
        let seq_recovery = fake.push_on(
            w1.build_recovery_subject(),
            recovery_note,
            Some("build-recovery-1-w1"),
        );
        let before = fake.count();

        let (failed, out) = lines(
            &fake,
            &args(Some("w1"), &[seq_builder, seq_recovery], None, None),
        )
        .await;
        assert!(!failed);
        assert_eq!(
            fake.count(),
            before,
            "must never re-publish protected notes"
        );
        assert_eq!(
            out,
            [
                format!(
                    "w1 seq {seq_builder}: skipped: protected builder note on {}; broker redelivery or builder recovery retains authority",
                    w1.builder_subject()
                ),
                format!(
                    "w1 seq {seq_recovery}: skipped: protected build-recovery note on {}; broker redelivery or coordinator recovery retains authority",
                    w1.build_recovery_subject()
                ),
            ]
        );
    }
}
