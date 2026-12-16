use super::*;

#[test]
fn neon_clean_needs_a_verified_reviewer_identity() {
    let mut r = crate::state::parse_receipt(&crate::testutil::fixture("receipt.json")).unwrap();
    r.family = Family::Gemini;
    r.model = "gemini-4-neon".into();
    let mut note = Note::new(
        r.reviewer.clone(),
        Seat::new("controller").unwrap(),
        Kind::Receipt,
        "",
    );
    let mut live = Seats::default();
    assert!(!live.review_identity(&note, &r, false));
    note.receipt_identity = Some((Role::Reviewer, "gemini".into(), r.model.clone()));
    assert!(!live.review_identity(&note, &r, false));
    assert!(live.review_identity(&note, &r, true));
    live.insert("r1", Role::Reviewer, Family::Gemini);
    live.models
        .insert("r1".into(), vec!["gemini-4-carbon".into()]);
    assert!(!live.review_identity(&note, &r, false));
    note.receipt_identity = Some((Role::Implementor, "gemini".into(), r.model.clone()));
    assert!(!live.review_identity(&note, &r, true));
}
