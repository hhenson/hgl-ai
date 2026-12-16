use super::*;

#[test]
fn ordinary_neon_keeps_legacy_independent_review_compatibility() {
    let mut r = crate::state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
    r.family = Family::Gemini;
    r.model = "gemini-4-neon".into();
    let mut note = Note::new(
        r.reviewer.clone(),
        Seat::new("controller").unwrap(),
        Kind::Receipt,
        serde_json::to_string(&r).unwrap(),
    );
    note.head = Some(r.head.clone());
    let mut live = Seats::default();
    let history = evidence(
        [StreamNote::new(1, note.clone())],
        "org",
        &note.recipient,
        &live,
    );
    let authors = [Family::Claude];
    let clean = clean_at(
        &history[&(r.repo.clone(), r.pr)],
        &r.head,
        &policy::exclusions(&authors),
        &BTreeSet::new(),
        policy::Rule::for_authors(&authors, false),
        None,
    );
    assert_eq!(clean.unwrap().reviewer, r.reviewer.as_str());
    note.receipt_identity = Some((Role::Reviewer, "gemini".into(), r.model.clone()));
    assert!(!live.review_identity(&note, &r, false));
    assert!(live.review_identity(&note, &r, true));
    assert!(!live.live_reviewer(&r));
    live.insert("r1", Role::Reviewer, Family::Gemini);
    live.models.insert("r1".into(), vec![r.model.clone()]);
    assert!(live.live_reviewer(&r));
    live.models
        .insert("r1".into(), vec!["gemini-4-carbon".into()]);
    assert!(!live.live_reviewer(&r));
    assert!(!live.review_identity(&note, &r, false));
    note.receipt_identity = Some((Role::Implementor, "gemini".into(), r.model.clone()));
    assert!(!live.review_identity(&note, &r, true));
}
