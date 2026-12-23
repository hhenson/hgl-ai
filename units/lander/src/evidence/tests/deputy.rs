//! The deputy answers the owner and writes no change (hgl-ai#3957).
use super::*;

#[test]
fn a_deputys_turn_beside_complete_evidence_changes_nothing() {
    let evidence = [writer(), review(41, false, BASE), review(53, true, BASE)];
    let doc = policy(1, DEC19);
    let without = check(&evidence, true);
    let landing = judge(Ok(&doc), &without.change, &without.receipts);
    assert!(landing.holds(), "{landing}");
    // Between the reviews, and after the last one.
    for (first, last) in [(42, 43), (54, 55)] {
        for names_the_task in [false, true] {
            let mut turn = [
                evt!(
                    "bridge/evt.bridge.turn.v2.examples/ok/started-deputy",
                    first
                ),
                evt!("bridge/evt.bridge.turn.v2.examples/ok/ended-deputy", last),
            ];
            for m in &mut turn {
                assert!(crate::schema::accepts("evt.bridge.turn.v2", &m.body));
                if names_the_task {
                    m.env.about = writer().env.about;
                }
            }
            let events = [&evidence[..], &turn[..]].concat();
            let with = check(&events, true);
            assert_eq!(with.change, without.change);
            assert_eq!(with.receipts, without.receipts);
            let judged = judge(Ok(&doc), &with.change, &with.receipts);
            assert!(judged.holds(), "{judged}");
            assert_eq!(judged.to_string(), landing.to_string());
        }
    }
}

#[test]
fn a_chain_of_writers_that_names_the_deputy_is_refused() {
    let chain = |m: Message| Writers::chain(&target(), &[m], |s| s == BASE);
    assert!(chain(writer()).is_ok());
    for seat in [
        json!({"kind":"worker","role":"impl","repo":"demo","issue":12}),
        json!({"kind":"control","name":"deputy"}),
        json!({"kind":"topic","name":"deputy","repo":"demo","issue":12}),
    ] {
        let mut m = writer();
        m.body["seat"] = seat.clone();
        m.body["role"] = json!("deputy");
        // The contract has the role: the list of writers refuses it.
        assert!(crate::schema::accepts("evt.bridge.turn.v2", &m.body));
        assert_eq!(chain(m).unwrap_err(), HEAD, "{seat}");
    }
}
