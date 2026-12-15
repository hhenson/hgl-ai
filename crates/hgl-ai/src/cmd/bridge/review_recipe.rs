//! Publish a review revision using a bridge-only credential after verifying the task
//! handoff and resolving the recipe at the exact current Forge PR head.

use std::sync::Arc;

use anyhow::{Context as _, ensure};
use hgl_ai_bridge::note_send::{ImportedRecipe, ReviewRecipe};
use hgl_ai_bus::Bus;
use hgl_ai_config::Config;
use hgl_ai_roles::ReviewImporter;
use hgl_ai_tree::TaskFile;

use super::Settings;

pub(super) struct Publisher {
    notes: Bus,
    writer: Bus,
    settings: Settings,
    assigners: Vec<String>,
}

impl Publisher {
    pub(super) async fn connect(
        cfg: &Config,
        notes: &Bus,
    ) -> anyhow::Result<Option<Arc<dyn ReviewImporter>>> {
        let Some(path) = &cfg.bridge.review_recipe_credential else {
            return Ok(None);
        };
        ensure!(
            cfg!(target_os = "macos"),
            "bridge review imports require macOS Seatbelt"
        );
        let path = hgl_ai_config::expand(path)?
            .canonicalize()
            .context("opening the bridge's review recipe credential")?;
        let work_root = hgl_ai_config::provider::canonical_or_missing(&cfg.work_root()?)
            .map_err(anyhow::Error::msg)?;
        ensure!(
            !path.starts_with(work_root),
            "the bridge's review recipe credential must be outside the work root"
        );
        ensure!(
            notes.uses_role_account()
                && notes.credential_role() == Some("seat")
                && notes
                    .nkey_public()
                    .is_some_and(|key| !cfg.bridge.review_recipe_assigners.contains(&key)),
            "bridge review imports require a seat credential separate from the trusted assigner keys"
        );
        let cred = hgl_ai_bus::read_credential(&path)?;
        ensure!(
            cred.as_ref().and_then(hgl_ai_bus::Credential::role) == Some("review-recipe"),
            "bridge review imports require a review-recipe hub credential"
        );
        let writer = Bus::connect_with(&cfg.hub.url, cred).await?;
        ensure!(
            writer.uses_role_account() && writer.nkey_public() != notes.nkey_public(),
            "bridge review imports require a separate review-recipe role account"
        );
        Ok(Some(Arc::new(Self {
            notes: Bus::connect(cfg).await?,
            writer,
            settings: Settings::for_task_reads(cfg)?,
            assigners: cfg.bridge.review_recipe_assigners.clone(),
        })))
    }
}

impl ReviewImporter for Publisher {
    fn import<'a>(
        &'a self,
        task: &'a TaskFile,
        draft: ReviewRecipe,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<ImportedRecipe, String>> + Send + 'a>> {
        Box::pin(async move {
            hgl_ai_gh::review_recipe::import(
                &self.notes,
                &self.writer,
                &self.settings,
                &self.assigners,
                task,
                draft,
            )
            .await
        })
    }
}
