//! Positive evidence of EVT history. An acknowledgement floor cannot give
//! it: a place can be passed by without a delivery, by a filter, an expiry
//! or an operator. Read the places themselves.
use anyhow::Result;
use futures::StreamExt;
use hgl_ai_kit::{Hub, Message, Place, hub::EVENTS};

// Places asked for ahead of the one being read.
const AHEAD: usize = 64;

/// Read every EVT place after `after` through `through`, in order. Gives
/// the first place that holds no readable event, where the read stops.
pub async fn read_history(
    hub: &dyn Hub,
    after: u64,
    through: u64,
    mut each: impl FnMut(Message),
) -> Result<Option<u64>> {
    let mut places = futures::stream::iter(after..through)
        .map(|before| async move {
            let place = Place::new(EVENTS, before + 1);
            (place.seq, hub.read_at(&place).await)
        })
        .buffered(AHEAD);
    while let Some((seq, read)) = places.next().await {
        match read? {
            Some(m) => each(m),
            None => return Ok(Some(seq)),
        }
    }
    Ok(None)
}
