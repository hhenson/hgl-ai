use serde_json::json;

use super::*;
use crate::review_record::timeline;

/// hgl-ai#1740: the controller posts a day's table once, so a table missing a pull request
/// whose read failed is refused, and the next report gets the whole one.
#[tokio::test]
async fn a_partial_read_gives_the_status_report_no_table_and_the_next_one_the_whole_one() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let now = chrono::Utc::now();
    let merged = now - chrono::Duration::days(1);
    let stamp = hgl_ai_proto::utc_stamp(merged);
    let log = [1, 2]
        .map(|pr| state::landed_line(&stamp, "alpha", pr, &"a".repeat(40)))
        .join("\n");
    store::put_latest(&bus, state::KEY_LANDED, &log)
        .await
        .unwrap();

    let path = format!("repos/{}/pulls", s.full("alpha"));
    let pull = |number: u64| {
        json!({"number": number, "merged": true, "additions": 1, "deletions": 0,
            "created_at": merged.to_rfc3339(), "merged_at": merged.to_rfc3339(),
            "head": {"sha": "1".repeat(40), "ref": "side"}, "body": null})
        .to_string()
    };
    let answers = || FakeGh::default().on(&format!("{path}/1"), &pull(1));
    let zone = hgl_ai_config::OwnerTimeZone::default();
    let section = async |gh: &FakeGh| {
        let forge_for = |repo: &str| crate::forge::for_repo(gh, &s, repo).map_err(Box::new);
        timeline::status_section(&bus, forge_for, &s, zone, now).await
    };

    let failing = answers().fail(&format!("{path}/2"), "gh: HTTP 502");
    let error = section(&failing).await.unwrap_err().to_string();
    assert_eq!(error, "not readable: alpha#2");

    let recovered = answers().on(&format!("{path}/2"), &pull(2));
    let table = section(&recovered).await.unwrap().unwrap();
    assert!(table.contains("2 of 40 changed lines or fewer"), "{table}");
    assert!(!table.contains("rates unavailable"), "{table}");

    // Step metrics are optional. A bad slot must not lose the merged pulls.
    store::put_latest(&bus, "build.flakes.0", "bad slot")
        .await
        .unwrap();
    let again = answers().on(&format!("{path}/2"), &pull(2));
    let with_notice = section(&again).await.unwrap().unwrap();
    assert!(
        with_notice.contains("2 of 40 changed lines or fewer"),
        "{with_notice}"
    );
    assert!(
        with_notice.contains("Step flake rates unavailable"),
        "{with_notice}"
    );

    // Once a report has it, nothing is read again.
    hgl_ai_owner::status_post(&bus, &s.controller, &table)
        .await
        .unwrap();
    let unread = FakeGh::default();
    assert_eq!(section(&unread).await.unwrap(), None);
    assert!(unread.calls().is_empty());
}
