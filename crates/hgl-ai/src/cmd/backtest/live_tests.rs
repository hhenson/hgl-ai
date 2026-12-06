//! Integration tier: `archive` against a local test hub (hgl-ai#305, hgl-ai#1212).

use hgl_ai_bus::Bus;
use hgl_ai_proto::{Kind, Note, Seat};

use super::archive;

struct Hub {
    _inner: hgl_ai_test_hub::TestHub,
    url: String,
}

fn hub() -> Option<Hub> {
    let inner = hgl_ai_test_hub::HubOptions::flags()
        .require(cfg!(feature = "integration-tests"))
        .try_start()?;
    let url = inner.url().to_string();
    Some(Hub { _inner: inner, url })
}

fn note(from: Seat, to: &str, body: &str) -> Note {
    let mut n = Note::new(from, Seat::new(to).unwrap(), Kind::Note, body);
    if n.sender.is_owner() {
        n.by = Some("someone".into());
    }
    n
}

/// Seat, owner and screen notes all sit in the notes stream; the archive keeps each one,
/// on its own subject, and a rerun adds only what came after.
#[tokio::test]
async fn archive_keeps_seat_owner_and_screen_notes() {
    let Some(hub) = hub() else { return };
    let bus = Bus::connect_url(&hub.url, None).await.unwrap();
    bus.provision().await.unwrap();
    let sent = [
        note(Seat::new("w1").unwrap(), "w2", "seat note"),
        note(Seat::owner(), "w2", "owner note"),
        note(Seat::screen(), "w2", "screen note"),
    ];
    for n in &sent {
        bus.send(n).await.unwrap();
    }
    let subjects: Vec<_> = sent.iter().map(Note::subject).collect();
    assert_eq!(
        subjects,
        ["hgl.notes.w2", "hgl.notes.owner.w2", "hgl.notes.screen.w2"]
    );

    let dir = tempfile::tempdir().unwrap();
    let counts = archive::update(&bus, dir.path()).await.unwrap();
    assert_eq!((counts.notes, counts.notes_new), (3, 3));
    let bodies: Vec<_> = archive::load_notes(dir.path())
        .unwrap()
        .into_iter()
        .map(|n| (n.note.sender.to_string(), n.note.body))
        .collect();
    assert_eq!(
        bodies,
        [
            ("w1".to_string(), "seat note\n".to_string()),
            ("owner".to_string(), "owner note\n".to_string()),
            ("screen".to_string(), "screen note\n".to_string()),
        ]
    );

    bus.send(&note(Seat::owner(), "w3", "later")).await.unwrap();
    let counts = archive::update(&bus, dir.path()).await.unwrap();
    assert_eq!((counts.notes, counts.notes_new), (4, 1));
}
