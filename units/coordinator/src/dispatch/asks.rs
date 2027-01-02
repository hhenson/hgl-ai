use super::*;

impl Handling<'_> {
    pub(super) async fn reserve_ask(
        &self,
        hub: &dyn Hub,
        worker: &Worker,
        ask: &str,
    ) -> Result<Binding> {
        ensure!(
            worker.helper() && hgl_ai_kit::hub::is_id(ask),
            "invalid helper ask"
        );
        let (mut journal, revision) = Journal::load(
            hub,
            &self.reading,
            &worker.task,
            None,
            self.tuning.get().history_reads,
        )
        .await?;
        ensure!(
            !journal
                .row
                .ended_asks
                .get(&worker.role)
                .is_some_and(|ids| ids.contains(ask)),
            "ask already ended"
        );
        if let Some(r) = journal
            .reserved_asks
            .iter()
            .find(|r| &r.worker == worker && r.ask == ask)
        {
            return Ok(r.binding.clone());
        }
        // Before anything that a later event can change, such as a full account.
        let class = journal.row.work.class;
        if let Some(why) = self
            .reading
            .rules(hub)
            .await?
            .rules
            .not_in_mix(worker, class)
        {
            return Err(why.into());
        }
        let mut s = journal.snapshot(hub).await?;
        let work = &journal.row.work;
        let class = class.context("missing task class")?;
        s.tasks.insert(worker.task.clone(), work.clone());
        // Refused automatic offers belong to implementor admission. A helper
        // reservation verifies the binding already in force for that helper.
        let (choice, _) = self
            .recommend(hub, worker, class, &mut s, &mut Vec::new())
            .await?;
        let pick = choice.map_err(anyhow::Error::msg)?;
        ensure!(
            s.workers.get(worker).and_then(|h| h.current.as_ref()) == Some(&pick.binding),
            "ask requires a bind"
        );
        ensure!(journal.fresh(), "a pick by an old reading");
        journal.reserved_asks.push(ReservedAsk {
            worker: worker.clone(),
            binding: pick.binding.clone(),
            ask: ask.into(),
        });
        journal.save(hub, revision).await?;
        Ok(pick.binding)
    }

    pub(super) async fn open_ask(&self, hub: &dyn Hub, worker: &Worker, ask: &str) -> Result<()> {
        let (mut journal, revision) = Journal::load(
            hub,
            &self.reading,
            &worker.task,
            None,
            self.tuning.get().history_reads,
        )
        .await?;
        let reserved = journal.release_ask(worker, ask);
        let open = journal
            .row
            .work
            .asks
            .entry(worker.role.clone())
            .or_default();
        if reserved {
            open.insert(ask.into());
            journal.save(hub, revision).await?;
        } else {
            ensure!(open.contains(ask), "ask not reserved");
        }
        Ok(())
    }

    pub(super) async fn cancel_ask(&self, hub: &dyn Hub, worker: &Worker, ask: &str) -> Result<()> {
        let (mut journal, revision) = Journal::load(
            hub,
            &self.reading,
            &worker.task,
            None,
            self.tuning.get().history_reads,
        )
        .await?;
        journal.end_ask(worker, ask);
        journal.save(hub, revision).await?;
        Ok(())
    }
}
