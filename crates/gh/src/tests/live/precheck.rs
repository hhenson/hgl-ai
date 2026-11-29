use super::*;
use crate::precheck::Rules;

#[tokio::test]
async fn rules_are_read_at_the_hub_revision_and_scoped() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    assert!(Rules::read(&b).await.is_err());
    let value = serde_json::json!({"reason":"test", "rules":[
        {"id":"PC-1","status":"active","kind":"mechanical","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["x"],"repos":["alpha"]},
        {"id":"PC-2","status":"retired","kind":"mechanical","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["x"]},
        {"id":"PC-3","status":"trial","kind":"judgement","catches":"x","check":"x","applies":["*"],"ask":"x","example":"x","sources":["x"]}
    ]}).to_string();
    let rev = b.precheck_rules_set(&value, 0).await.unwrap();
    let rules = Rules::read(&b).await.unwrap();
    assert_eq!(rules.revision, rev);
    assert!(rules.enabled("PC-1", "alpha", "owner/alpha"));
    assert!(!rules.enabled("PC-1", "beta", "owner/beta"));
    assert!(!rules.enabled("PC-2", "alpha", "owner/alpha"));
    assert!(!rules.enabled("PC-3", "alpha", "owner/alpha"));
    assert!(!rules.enabled("PC-4", "alpha", "owner/alpha"));
}
