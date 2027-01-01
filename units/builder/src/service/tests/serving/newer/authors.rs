//! hgl-ai#8303: an author's own build that finds no place, or that the operator ends, is
//! answered and not made again.
use super::*;
use crate::service::authors::no_place;
use hgl_ai_kit::{Level, clock::Clock as _};

const WAIT: std::time::Duration = std::time::Duration::from_secs(1200);

fn minutes(n: i64) -> chrono::Duration {
    chrono::Duration::minutes(n)
}

impl Site {
    /// `wait`: `waits.author_wait`. No author has a TEST slot.
    async fn answering(wait: std::time::Duration) -> Self {
        let waits = json!({"author_wait":wait.as_secs()});
        let site = Self::of_authors(0).await;
        let live = &site.worker.lane.cfg.waits;
        live.apply_rules(waits, || Ok(())).unwrap();
        site
    }

    /// The notes to the author of the build `id`.
    fn notes(&self, id: &str) -> Vec<Message> {
        let sent = self.memory.stored().into_iter();
        sent.map(|m| m.decode().unwrap())
            .filter(|m| m.env.kind == "note.build" && m.body["id"] == id)
            .collect()
    }

    fn check_note(&self, id: &str, reason: &str) {
        let notes = self.notes(id);
        assert_eq!(notes.len(), 1);
        let note = &notes[0];
        let errors = Contracts::built()
            .unwrap()
            .check("note.build.v2", &note.to_json());
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(note.env.v, 2);
        assert_eq!(note.body["reason"], reason);
        assert!(note.body["note_owed"].is_null());
        let ask = note.env.about.as_ref().unwrap().ask.as_deref();
        assert_eq!(ask, Some(format!("ask-{id}").as_str()));
    }

    /// The coordinator gets no second build, and the operator can still have one.
    async fn is_final(&self, id: &str, reason: &str) {
        let refused = self
            .worker
            .request(self.h.clone(), &again(id, "coordinator"))
            .await;
        assert_eq!(refused.unwrap_err().to_string(), reason);
        assert_eq!(records(self.h.as_ref()).await.unwrap().len(), 1);
        self.take(&again(id, "operator")).await;
        assert_eq!(records(self.h.as_ref()).await.unwrap().len(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn a_build_without_a_place_ends_with_an_answer() {
    for drained in [false, true] {
        let site = Site::answering(WAIT).await;
        if drained {
            let draining = json!({"state":"draining"});
            let control = "doc.builder.control.host-a";
            site.h.doc_create(control, draining).await.unwrap();
        }
        site.take(&ask(OLD, HEAD, |_| {})).await;
        if !drained {
            site.worker.slots.asked().await;
        }
        site.clock.advance(minutes(19));
        tokio::task::yield_now().await;
        assert_eq!(site.saved(OLD).await["status"], "queued");
        site.clock.advance(minutes(1));
        let row = site.ended(OLD).await;
        let reason = no_place("host-a", WAIT);
        assert_eq!(row["status"], "not-run", "{row}");
        assert_eq!(row["reason"], reason, "{row}");
        assert_eq!(row["not_run_cause"], "ended", "{row}");
        assert_eq!(row["note_owed"], true, "{row}");
        site.worker.drained().await;
        site.check_note(OLD, &reason);
        assert_eq!(site.worker.oldest_author(), None);
        site.is_final(OLD, &reason).await;
        site.worker.quiesce();
        site.worker.drained().await;
    }
}

#[tokio::test(start_paused = true)]
async fn only_an_authors_build_ends_for_want_of_a_place_and_only_with_the_setting() {
    for (wait, set) in [
        (std::time::Duration::ZERO, (|_| {}) as fn(&mut Value)),
        (WAIT, debugger),
    ] {
        let site = Site::answering(wait).await;
        let control = "doc.builder.control.host-a";
        let draining = json!({"state":"draining"});
        site.h.doc_create(control, draining).await.unwrap();
        site.take(&ask(OLD, HEAD, set)).await;
        site.clock.advance(minutes(600));
        tokio::task::yield_now().await;
        assert_eq!(site.saved(OLD).await["status"], "queued");
        assert!(site.notes(OLD).is_empty());
        site.worker.quiesce();
        site.worker.drained().await;
    }
}

#[tokio::test(start_paused = true)]
async fn the_operators_end_is_an_answer_and_the_last_word() {
    let site = Site::answering(WAIT).await;
    site.take(&ask(OLD, HEAD, |_| {})).await;
    site.worker.slots.asked().await;
    let end = json!({"way":"end","item":{"id":OLD},"reason":"hand in"});
    site.over(OLD, end).await.unwrap();
    let reason = "ended by the operator: hand in";
    let row = site.saved(OLD).await;
    assert_eq!(row["reason"], reason, "{row}");
    site.worker.drained().await;
    site.check_note(OLD, reason);
    let wish = format!("doc.builder.author-end.{OLD}");
    assert!(site.h.doc_get(&wish).await.unwrap().is_none());
    site.is_final(OLD, reason).await;
    site.worker.quiesce();
    site.worker.drained().await;
}

/// Until the readers know the note, the coordinator goes on asking again.
#[tokio::test(start_paused = true)]
async fn without_the_setting_an_end_stays_as_it_was() {
    let site = Site::answering(std::time::Duration::ZERO).await;
    site.take(&ask(OLD, HEAD, |_| {})).await;
    site.worker.slots.asked().await;
    let end = json!({"way":"end","item":{"id":OLD},"reason":"hand in"});
    site.over(OLD, end).await.unwrap();
    let row = site.saved(OLD).await;
    assert_eq!(row["reason"], "ended", "{row}");
    assert!(row["note_owed"].is_null(), "{row}");
    assert!(site.notes(OLD).is_empty());
    site.take(&again(OLD, "coordinator")).await;
    site.worker.quiesce();
    site.worker.drained().await;
}

/// The newer build answers the author, so the older one owes no note.
#[tokio::test(start_paused = true)]
async fn a_replaced_build_owes_no_note() {
    let site = Site::answering(WAIT).await;
    site.take(&ask(OLD, &other_head(), |_| {})).await;
    site.worker.slots.asked().await;
    site.take(&ask(NEW, HEAD, |_| {})).await;
    site.replaced(OLD).await;
    assert!(site.saved(OLD).await["note_owed"].is_null());
    assert!(site.notes(OLD).is_empty());
    site.worker.quiesce();
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn health_shows_the_age_of_the_oldest_and_warns_when_it_is_late() {
    let site = Site::answering(std::time::Duration::ZERO).await;
    let check = || site.worker.authors_check(site.clock.now());
    assert_eq!(check().level, Level::Ok);
    site.take(&ask(OLD, HEAD, |_| {})).await;
    site.worker.slots.asked().await;
    site.clock.advance(minutes(30));
    assert_eq!(check().level, Level::Ok);
    assert!(check().detail.contains("1800s"), "{:?}", check());
    site.clock.advance(minutes(1));
    assert_eq!(check().level, Level::Warn);
    assert!(check().detail.contains(OLD), "{:?}", check());
    site.test_slots(1);
    site.ended(OLD).await;
    assert_eq!(check().level, Level::Ok);
    site.worker.drained().await;
}
