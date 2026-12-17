//! Interim controller-to-operator handoff (#2335). It can attest completion
//! only for an already authenticated, assigned clean receipt. Neither the
//! review sequence nor the author of the verdict comes from prose.
use super::*;
use hgl_ai_proto::{Role, Runtime};
use std::sync::LazyLock;

fn confirms(body: &str, request: u64, seq: u64, r: &ReviewReceipt) -> bool {
    static HEADER: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"^\[([a-z]+)\] (?:Retained landing handoff for owner interim rule [0-9]+ and request [0-9]+\. )?",
            r"I confirm these completed assigned independent reviews at the exact live revisions\.$"
        )).expect("handoff header")
    });
    let mut lines = body.lines();
    if !lines
        .next()
        .and_then(|line| HEADER.captures(line))
        .is_some_and(|header| header[1].parse::<Runtime>().is_ok())
    {
        return false;
    }
    // The handoff covers several repos. Never join a revision on one
    // line with an attribution or verdict on another.
    let member = format!("- {} #{} ", r.repo, r.pr);
    let mut entries = lines.filter_map(|line| line.strip_prefix(&member));
    let revision = format!("head {}, main {}, tree ", r.head, r.main);
    let Some((tree, review)) = entries
        .next()
        .and_then(|line| line.strip_prefix(&revision))
        .and_then(|line| line.split_once(". "))
    else {
        return false;
    };
    if entries.next().is_some() || check_head(tree).is_err() {
        return false;
    }
    let assigned = format!("Assigned {} clean {seq}, Forge ", r.reviewer);
    let typed = format!(
        "{} typed {request} completed clean {seq}, Forge ",
        r.reviewer
    );
    review
        .strip_prefix(&assigned)
        .or_else(|| review.strip_prefix(&typed))
        .and_then(|rest| rest.split_once([',', '.']))
        .is_some_and(|(id, _)| id.parse::<u64>().is_ok_and(|id| id > 0))
}

pub(super) async fn read(
    bus: &Bus,
    s: &Settings,
    hosts: &[HostRecord],
    request: &StreamNote,
    seq: u64,
    r: &ReviewReceipt,
    main: &str,
) -> Result<Option<u64>> {
    if request.note.sender != s.controller
        || request.msg_id.as_ref() != Some(&request.note.msg_id())
        || r.main != main
        || r.review_base.is_some()
    {
        return Ok(None);
    }
    let operator = Seat::new("operator").expect("valid operator seat");
    let mut from = seq + 1;
    while let (notes, Some(last)) = bus
        .read_page(std::slice::from_ref(&operator), from, 512)
        .await?
    {
        for item in notes {
            let n = &item.note;
            if n.kind == Kind::Note
                && n.sender == s.controller
                && n.recipient == operator
                && item.msg_id.as_ref() == Some(&n.msg_id())
                && confirms(&n.body, request.seq, seq, r)
                && Box::pin(authenticated(bus, s, hosts, request, &item)).await?
            {
                return Ok(Some(item.seq));
            }
        }
        from = last + 1;
    }
    Ok(None)
}

async fn authenticated(
    bus: &Bus,
    s: &Settings,
    hosts: &[HostRecord],
    request: &StreamNote,
    handoff: &StreamNote,
) -> Result<bool> {
    if let Some(permitted) = bus.permits_note_sender(
        request.note.repo.as_deref().unwrap_or_default(),
        &s.controller,
    ) {
        return Ok(permitted && request.signed_sender() && handoff.signed_sender());
    }
    // On shared intake only Ready and Receipt originals carry public key
    // hints. Neither author nor reviewer need run on the controller's bridge.
    // A hint grants no credit. Both scoped controller records must verify
    // under that same key, independently of the PR that supplied the hint.
    let mut bridges = hosts.iter().filter(|host| {
        host.seats
            .iter()
            .any(|seat| seat.seat == s.controller && seat.role == Role::Controller)
    });
    let Some(bridge) = bridges.next() else {
        return Ok(false);
    };
    if bridges.next().is_some() {
        return Ok(false);
    }
    let mut tried = std::collections::BTreeSet::new();
    let mut from = 1;
    while let (notes, Some(last)) = bus.read_page(&s.review_inboxes(), from, 512).await? {
        for item in notes {
            if item.seq >= handoff.seq {
                return Ok(false);
            }
            let role = match item.note.kind {
                Kind::Ready => Role::Implementor,
                Kind::Receipt => Role::Reviewer,
                _ => continue,
            };
            if !bridge
                .seats
                .iter()
                .any(|seat| seat.seat == item.note.sender && seat.role == role)
                || item.msg_id.as_ref() != Some(&item.note.msg_id())
            {
                continue;
            }
            if let Some(key) = bus.original_signer(&item).await?
                && tried.insert(key.clone())
            {
                let keys = [key];
                if bus.signed_note(request.seq, &keys).await?.as_ref() == Some(&request.note) {
                    return Ok(
                        bus.signed_note(handoff.seq, &keys).await?.as_ref() == Some(&handoff.note)
                    );
                }
            }
        }
        from = last + 1;
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_handoff_109596_binds_each_entry_to_its_own_original() {
        let body = "[codex] Retained landing handoff for owner interim rule 109576 and request 109581. I confirm these completed assigned independent reviews at the exact live revisions.

- hgl-ai #2325 head de4fe8f075b2328b8851b9fa5af6304f133cefdb, main 2b121dbc69b407596471773918da8f7428f0c624, tree f31d99024fb09dc2876c65122421f179a90399bd. r22 typed 109566 completed clean 109580, Forge 10506, with r2 Forge 10501 also exact.
- hgraph #2200 head ffa4f4de528d790d6c5fe61f06463f2cabb73cb9, main fae704f9a422cc2365caa315de129305724d4c7a, tree 37a5d342d3360c27210fa48f7339e539b232a11c. Assigned r22 clean 109233, Forge 10500.
- hgraph #2192 has later exact-head r23 findings 109590, including a P2 missed aggregate publication.";
        let mut r = crate::state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
        r.reviewer = Seat::new("r22").unwrap();
        r.repo = "hgl-ai".into();
        r.pr = 2325;
        r.head = "de4fe8f075b2328b8851b9fa5af6304f133cefdb".into();
        r.main = "2b121dbc69b407596471773918da8f7428f0c624".into();
        assert!(confirms(body, 109566, 109580, &r));
        for runtime in Runtime::ALL {
            assert!(confirms(
                &body.replace("[codex]", &format!("[{runtime}]")),
                109566,
                109580,
                &r
            ));
        }
        assert!(!confirms(
            &body.replace("[codex]", "[unknown]"),
            109566,
            109580,
            &r
        ));
        assert!(!confirms(body, 109228, 109580, &r));
        assert!(!confirms(body, 109566, 109233, &r));
        for (field, wrong) in [
            ("hgl-ai", "hgraph"),
            ("2325", "2326"),
            (&r.head, &r.main),
            (&r.main, &r.head),
            ("clean", "findings"),
            ("r22", "r23"),
            ("109580", "1095800"),
            ("I confirm", "Do not confirm"),
        ] {
            assert!(!confirms(&body.replace(field, wrong), 109566, 109580, &r));
        }
        r.repo = "hgraph".into();
        r.pr = 2200;
        r.head = "ffa4f4de528d790d6c5fe61f06463f2cabb73cb9".into();
        r.main = "fae704f9a422cc2365caa315de129305724d4c7a".into();
        assert!(confirms(body, 109228, 109233, &r));
        r.reviewer = Seat::new("r23").unwrap();
        assert!(!confirms(body, 109228, 109233, &r));
        r.pr = 2192;
        assert!(!confirms(body, 109228, 109590, &r));
    }
}
