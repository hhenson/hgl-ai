use super::*;
use hgl_ai_kit::key_token;
use proof::{Artifact, Closed, Places, Roll};
use prune::Fences;

const PREFIX: &str = "doc.deploy.plan.";

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UnitPlan {
    #[serde(flatten)]
    pub release: Release,
    pub landed: Map<String, Vec<String>>,
    pub wanted: Option<String>,
    pub main_version: Option<String>,
    pub builds: Map<String, Artifact>,
    pub runs: Map<String, String>,
    pub places: Places,
    pub fences: Fences,
    pub requests: Map<String, Roll>,
    pub closed: Vec<Closed>,
    pub stalled: Option<String>,
    pub way: Option<String>,
}

fn name(unit: &str) -> Result<String> {
    Ok(format!(
        "{PREFIX}{}",
        key_token(unit).map_err(anyhow::Error::msg)?
    ))
}

impl UnitPlan {
    pub async fn load(h: &dyn Hub, unit: &str) -> Result<(Self, Revision)> {
        match h.doc_get(&name(unit)?).await? {
            Some(doc) => Ok((serde_json::from_value(doc.value)?, doc.revision)),
            None => Ok((Self::default(), Revision(0))),
        }
    }

    pub async fn save(&self, h: &dyn Hub, unit: &str, at: Revision) -> Result<Revision> {
        put(h, &name(unit)?, serde_json::to_value(self)?, at).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;

    #[tokio::test(start_paused = true)]
    async fn a_unit_document_round_trips_under_an_escaped_key() {
        let (memory, _) = MemoryHub::scripted();
        let hub = memory.connect("deploy");
        let plan = UnitPlan {
            wanted: Some("a".repeat(40)),
            stalled: Some("waiting for a build".into()),
            ..UnitPlan::default()
        };
        let revision = plan.save(&hub, "unit/a", Revision(0)).await.unwrap();
        assert!(
            hub.doc_get("doc.deploy.plan.unit_2fa")
                .await
                .unwrap()
                .is_some()
        );

        let (loaded, loaded_revision) = UnitPlan::load(&hub, "unit/a").await.unwrap();
        assert_eq!(loaded_revision, revision);
        assert_eq!(json!(loaded), json!(plan));
        let revision = loaded.save(&hub, "unit/a", revision).await.unwrap();
        assert!(revision > loaded_revision);

        let (empty, revision) = UnitPlan::load(&hub, "missing").await.unwrap();
        assert_eq!(revision, Revision(0));
        assert_eq!(json!(empty), json!(UnitPlan::default()));
    }
}
