//! Ready only wakes the normal routing pass. The scheduled round catches up
//! after restarts and failed attempts using the shared routing checkpoint.

use super::*;

/// Follow new notes independently of the seats' inbox deliveries. While a
/// mirror is missing, retry the same pass even if no new Ready arrives.
pub(crate) async fn next(
    s: &Settings,
    bus: &Bus,
    after: &mut Option<u64>,
    retry: bool,
) -> Result<()> {
    let mut seats = vec![s.controller.clone()];
    if s.controller != s.coord_seat {
        seats.push(s.coord_seat.clone());
    }
    let after = match after {
        Some(seq) => seq,
        None => after.insert(bus.notes_tail().await?.1),
    };
    let wait = if retry {
        std::time::Duration::from_secs(10)
    } else {
        crate::coord::MIN_INTERVAL
    };
    loop {
        let notes = bus
            .read_notes(&seats, *after + 1, ROUND_NOTES, wait)
            .await?;
        if let Some(last) = notes.last() {
            *after = last.seq;
        }
        if retry
            || notes.iter().any(|item| {
                item.note.kind == Kind::Ready
                    && forwarded_from(item.msg_id.as_deref()).is_none()
                    && !hgl_ai_proto::is_protected_build_subject(&item.subject)
                    && item
                        .note
                        .repo
                        .as_ref()
                        .is_some_and(|repo| s.repos.contains(repo))
            })
        {
            return Ok(());
        }
    }
}
