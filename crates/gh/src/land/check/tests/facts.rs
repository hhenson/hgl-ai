//! Item 2's fact records and refusals (hgl-ai#2588): the carried source with its
//! carry, every failed condition named, the line bounded, the JSON complete and
//! its recorded text redacted.
use super::*;
use hgl_ai_proto::review_facts::{self, Carry, Fact, MainFact, Proof, ProofFact};

fn record(r: &Review, carry: Carry) -> review_facts::Receipt {
    review_facts::Receipt {
        seq: r.seq,
        seat: r.reviewer.clone(),
        family: r.family.as_str().into(),
        model: r.model.clone(),
        effort: Fact::Unknown("not recorded".into()),
        runtime: Fact::Known("codex".into()),
        verdict: "clean".into(),
        proof: ProofFact::Proven {
            kind: Proof::Stamp,
            note: Some("no review registry configured".into()),
        },
        main: MainFact::Current,
        carry,
    }
}

// When item 2 holds by a carry, the JSON names the source that established
// it, with the carry proof that brought it to the head.
#[test]
fn a_carried_receipt_reports_its_source_with_its_carry() {
    let r = merge_cases();
    for c in &r.cases {
        let mut f = merge_only(&r, c);
        let parent = f.main_merge().unwrap().parent.clone();
        let source = f
            .evidence
            .reviews
            .iter()
            .find(|r| r.clean && r.head == parent)
            .unwrap()
            .clone();
        assert!(alone(&f).receipts.is_empty());
        f.carried = vec![record(&source, Carry::Exact)];
        let report = alone(&f);
        assert_eq!(report.outcome, Outcome::Ready, "{}", report.text());
        assert_eq!(report.receipts, [record(&source, Carry::Merge)]);
        // The same proof's same-patch form names that carry instead.
        let m = f.carry.as_mut().unwrap().take().unwrap();
        f.same_patch = Ok(Some(carry::SamePatch {
            head: m.head,
            main: m.main,
            ancestors: vec![parent],
            tree: "a".repeat(40),
            shared: "rule".into(),
        }));
        assert_eq!(
            reported_receipts(&f, Some(source.seq)),
            [record(&source, Carry::SamePatch)]
        );
    }
}

// Item 2 names each clean original it takes no credit from and the
// condition that failed: an excluded family, a delta base not on main.
#[test]
fn item_two_names_the_family_and_base_each_original_failed() {
    let r = merge_cases();
    let c = case(&r, "hgl_core", 430);
    let mut f = merge_only(&r, c);
    let head = f.head().unwrap().to_owned();
    let mut author = f.evidence.reviews.iter().find(|r| r.clean).unwrap().clone();
    author.head = head.clone();
    author.seq = 900;
    author.family = Family::Claude;
    let mut delta = author.clone();
    delta.seq = 901;
    delta.family = Family::Kimi;
    delta.review_base = Some(c.head.clone());
    f.evidence.reviews.extend([author, delta]);
    let report = alone(&f);
    let item = &line(&report, 2).record;
    for named in [
        "seq 900 (",
        "family claude is excluded (an author or signer family)",
        "seq 901 (",
        &format!("delta base {} is not on main", &c.head[..12]),
    ] {
        assert!(item.contains(named), "{named}: {}", report.text());
    }
    assert_eq!(
        report.refused.iter().map(|r| r.seq).collect::<Vec<_>>(),
        [900, 901]
    );
}

// A long refusal list stays within the bounded line; the JSON keeps every
// reason. Recorded text from notes is redacted in the report.
#[test]
fn refusals_stay_bounded_and_recorded_text_is_redacted() {
    let r = merge_cases();
    let c = case(&r, "hgl_core", 430);
    let mut f = merge_only(&r, c);
    let head = f.head().unwrap().to_owned();
    for seq in 1000..1040 {
        f.evidence.refused.push(Refused {
            seq,
            reviewer: format!("r{seq}"),
            family: Family::Kimi,
            model: "m".into(),
            head: head.clone(),
            clean: true,
            review_base: None,
            forwarded: false,
            why: "no live seat record of a reviewer of the receipt family and model",
        });
    }
    let mut leaked = record(&f.evidence.reviews[0], Carry::Exact);
    leaked.model = "/home/someone/.config/hub.creds".into();
    leaked.effort = Fact::Known("/home/someone/effort".into());
    f.receipts = vec![leaked.clone()];
    let report = alone(&f);
    let item = &line(&report, 2).record;
    assert!(item.len() <= 512, "{}", item.len());
    assert!(item.contains("seq 1000 (r1000)"), "{item}");
    assert!(item.ends_with("more refused in the JSON report"), "{item}");
    assert_eq!(report.refused.len(), 40);
    assert_eq!(
        f.receipts[0].model, leaked.model,
        "kept exact for comparison"
    );
    let shown = &report.receipts[0];
    assert!(!shown.model.contains("/home/someone"), "{}", shown.model);
    assert!(
        shown
            .effort
            .known()
            .is_ok_and(|e| !e.contains("/home/someone")),
        "{:?}",
        shown.effort
    );
}

// An unread proof gives a record from the original deliveries alone: a
// routing copy, kept or refused by the fold, never supplies or overrides
// one (r29 review 11732 item 4).
#[test]
fn an_unread_proof_records_the_original_delivery_never_a_copy() {
    let r = merge_cases();
    let c = case(&r, "hgl_core", 430);
    let f = merge_only(&r, c);
    let head = f.head().unwrap().to_owned();
    let refused = |seq: u64, reviewer: &str, forwarded: bool| Refused {
        seq,
        reviewer: reviewer.into(),
        family: Family::Gemini,
        model: "m".into(),
        head: head.clone(),
        clean: true,
        review_base: None,
        forwarded,
        why: "no live seat record of a reviewer of the receipt family and model",
    };
    let mut evidence = Evidence::default();
    // Seq 10: a refused original and an altered copy kept by the fold.
    evidence.refused.push(refused(10, "r3", false));
    let mut altered = refused(10, "r9", true).review();
    altered.clean = false;
    evidence.copies.push(altered);
    // Seq 11: an unbacked copy the fold refused.
    evidence.refused.push(refused(11, "r9", true));
    let (sources, all) = deliveries_at(&evidence, &head);
    assert_eq!(all.len(), 3);
    let unread = policy::Checked::unread(&sources, "main not read");
    let [fact] = unread.receipts.as_slice() else {
        panic!("{:?}", unread.receipts);
    };
    assert_eq!(
        (fact.seq, fact.seat.as_str(), fact.verdict.as_str()),
        (10, "r3", "clean")
    );
}
