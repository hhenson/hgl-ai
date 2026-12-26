//! An observational deadline beside a turn. It owns no stop or signal handle.
use std::time::Duration;

use hgl_ai_bridge::{
    bus::NoteBus,
    children::operator,
    proc::{TreeSlot, children},
};
use hgl_ai_proto::{Kind, Note, Role, Seat};
use tokio::sync::watch;
use tokio::time::Instant;

pub(crate) fn monitored(role: Role) -> bool {
    matches!(role, Role::Controller | Role::Triage)
}

/// One notice per uninterrupted quiet period. Reloading changes the deadline
/// relative to the last agent event, without manufacturing another event.
pub(crate) async fn observe(
    bus: &impl NoteBus,
    seat: &Seat,
    turn: &str,
    slot: &TreeSlot,
    mut activity: watch::Receiver<Instant>,
    mut minutes: watch::Receiver<u32>,
    retry: Duration,
) {
    let mut alert = 0_u64;
    'watch: loop {
        let limit = *minutes.borrow_and_update();
        let at = activity
            .borrow_and_update()
            .checked_add(Duration::from_secs(u64::from(limit) * 60));
        tokio::select! {
            biased;
            changed = activity.changed() => if changed.is_err() { return } else { continue },
            changed = minutes.changed() => if changed.is_err() { return } else { continue },
            _ = tokio::time::sleep_until(at.unwrap_or_else(Instant::now)), if at.is_some() => {}
        }
        let info = children::describe(slot, turn).await;
        if activity.has_changed().unwrap_or(true) || minutes.has_changed().unwrap_or(true) {
            continue;
        }
        // The hub deduplicates by content. Distinguish new quiet periods even
        // when the same children remain, but reuse the note on a lost reply.
        alert += 1;
        let note = Note::new(
            seat.clone(),
            operator(),
            Kind::Note,
            format!(
                "No agent event for {limit} minutes (limits.silent_turn_minutes={limit}) on {seat}, turn {turn}, alert {alert}. The turn continues.\n{info}"
            ),
        );
        while let Err(error) = bus.send(&note).await {
            tracing::warn!(%seat, %turn, %error, "sending silent turn alert");
            tokio::select! {
                biased;
                changed = activity.changed() => {
                    if changed.is_err() { return }
                    continue 'watch;
                }
                _ = tokio::time::sleep(retry) => continue,
            }
        }
        if activity.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeBus;
    use tokio::time::advance;

    #[test]
    fn only_controller_and_triage() {
        assert!(monitored(Role::Controller));
        assert!(monitored(Role::Triage));
        assert!(!monitored(Role::Implementor));
        assert!(!monitored(Role::Reviewer));
        assert!(!monitored(Role::Architect));
    }

    #[tokio::test(start_paused = true)]
    async fn an_event_cancels_a_pending_retry_without_stopping_the_turn() {
        let bus = FakeBus::default();
        bus.fail_sends(Kind::Note, 1);
        let seat = Seat::new("controller").unwrap();
        let slot = TreeSlot::default();
        let (events, activity) = watch::channel(Instant::now());
        let (_settings, minutes) = watch::channel(2);
        let minute = Duration::from_secs(60);
        tokio::select! {
            biased;
            _ = observe(&bus, &seat, "turn-1", &slot, activity, minutes, minute) => panic!("observer stopped"),
            _ = async {
                advance(2 * minute).await;
                events.send_replace(Instant::now());
                advance(minute).await;
                assert!(bus.sent().is_empty());
                advance(minute).await;
                assert_eq!(bus.sent().len(), 1);
            } => {}
        }
    }

    #[tokio::test(start_paused = true)]
    async fn activity_rearms_and_a_live_reload_keeps_the_last_event_time() {
        let bus = FakeBus::default();
        let seat = Seat::new("triage").unwrap();
        let slot = TreeSlot::default();
        let (events, activity) = watch::channel(Instant::now());
        let (settings, minutes) = watch::channel(15);
        let minute = Duration::from_secs(60);
        let observer = observe(&bus, &seat, "turn-1", &slot, activity, minutes, minute);
        tokio::select! {
            biased;
            _ = observer => panic!("observer stopped"),
            _ = async {
                advance(14 * minute).await;
                events.send_replace(Instant::now());
                advance(2 * minute).await;
                assert!(bus.sent().is_empty());
                settings.send_replace(1);
                advance(Duration::ZERO).await;
                let sent = bus.sent();
                assert_eq!(sent.len(), 1);
                assert_eq!(sent[0].recipient, operator());
                assert_eq!(sent[0].sender, seat);
                assert!(sent[0].body.contains("silent_turn_minutes=1"));
                assert!(sent[0].body.contains("turn-1"));
                settings.send_replace(2);
                advance(30 * minute).await;
                assert_eq!(bus.sent().len(), 1);
                events.send_replace(Instant::now());
                advance(minute).await;
                assert_eq!(bus.sent().len(), 1);
                advance(minute).await;
                assert_eq!(bus.sent().len(), 2);
                events.send_replace(Instant::now());
                advance(2 * minute).await;
                let sent = bus.sent();
                assert_eq!(sent.len(), 3);
                assert_ne!(sent[1].msg_id(), sent[2].msg_id());
            } => {}
        }
    }
}
