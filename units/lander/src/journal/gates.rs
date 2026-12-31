use super::*;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GateUnit {
    pub unit: String,
    pub platforms: Vec<String>,
}

/// A gate request, saved before it leaves (hgl-ai#5798). It stays when its entry leaves: the
/// builder can still be admitting it, and then only this names the build that a new head
/// or a failed sibling has to stop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SentGate {
    pub build: String,
    /// The ID of the gate request, not of the ask.
    pub request: String,
    pub pr: u64,
    pub head: String,
    /// The main or the staged merge that it names.
    pub base: String,
    /// The life that it names, as its ID binds that too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub life: Option<u64>,
}

impl Journal {
    /// The main that each gate of an open ask was last asked for on.
    pub fn gates(&self) -> &[AskedOn] {
        &self.kept.gates
    }

    pub(crate) fn sent(&self) -> &[SentGate] {
        &self.kept.sent
    }

    pub(crate) fn ahead(&self) -> &crate::ahead::Book {
        &self.kept.ahead
    }

    pub(crate) fn restacking(&self, request: &str) -> bool {
        self.kept
            .train_red
            .as_ref()
            .is_some_and(|red| red.restack.contains(request))
    }

    /// Charge once, in the same revision as the first durable send intent.
    pub(crate) async fn pin_ahead(
        &mut self,
        book: &crate::ahead::Book,
        gate: &TrainGate,
        extra: usize,
    ) -> Result<()> {
        if extra == 0 {
            return self.save_ahead(book).await;
        }
        ensure!(self.train_gate() == Some(gate), "compile gate changed");
        let mut kept = self.kept.clone();
        kept.red(gate).builds += extra;
        kept.ahead = book.clone();
        self.save(kept).await
    }

    pub(crate) async fn refuse_compile(
        &mut self,
        ask: &LandAsk,
        body: Value,
        aside: SetAside,
    ) -> Result<()> {
        ensure!(
            self.kept.refusal.is_none() && !self.outstanding(),
            "another decision is pending"
        );
        self.queue().refusable(ask)?;
        let mut kept = self.kept.clone();
        if let Some(gate) = self.train_gate() {
            let red = kept.red(gate);
            if gate.members.iter().any(|m| m.request == ask.request) {
                red.back = Some(ask.request.clone());
            }
            let above = self
                .ahead()
                .rows
                .iter()
                .skip_while(|p| p.member.request != ask.request)
                .skip(1);
            red.restack.extend(
                above
                    .filter(|p| !p.jobs.is_empty())
                    .map(|p| p.member.request.clone()),
            );
        }
        kept.refusal = Some(Refusal {
            ask: ask.clone(),
            body,
            aside: Some(aside),
        });
        self.save(kept).await?;
        self.state_refusal().await
    }

    pub(crate) async fn save_ahead(&mut self, book: &crate::ahead::Book) -> Result<()> {
        if self.ahead() == book {
            return Ok(());
        }
        let mut kept = self.kept.clone();
        kept.ahead = book.clone();
        self.save(kept).await
    }

    /// Save these before their requests leave. Each replaces the earlier one of its gate,
    /// and a changed one goes last: they are in the order asked for.
    pub async fn ask_gates(&mut self, gates: Vec<AskedOn>) -> Result<()> {
        let mut kept = self.kept.clone();
        for new in gates {
            let of = |old: &AskedOn| old.is_of(&new.request, &new.unit, &new.platform);
            // More than one can be saved, where the document was edited.
            if !kept.gates.iter().filter(|old| of(old)).eq([&new]) {
                kept.gates.retain(|old| !of(old));
                kept.gates.push(new);
            }
        }
        if kept.gates == self.kept.gates {
            return Ok(());
        }
        self.save(kept).await
    }

    /// Like [Self::ask_gates], promoting any matching `pending` row on the same `main` to
    /// live in place so a request claimed before a timeout keeps its original dispatch order.
    pub async fn promote_gates(&mut self, gates: Vec<AskedOn>) -> Result<()> {
        self.send_gates(gates, Vec::new(), &BTreeSet::new()).await
    }

    /// [Self::promote_gates], with the requests that are to leave now. `over`: the builds of
    /// earlier ones that need no row any more. That alone is worth no write.
    pub(crate) async fn send_gates(
        &mut self,
        gates: Vec<AskedOn>,
        sent: Vec<SentGate>,
        over: &BTreeSet<String>,
    ) -> Result<()> {
        let mut kept = self.kept.clone();
        for new in gates {
            let of = |old: &AskedOn| old.is_of(&new.request, &new.unit, &new.platform);
            if kept.gates.iter().filter(|old| of(old)).eq([&new]) {
                continue;
            }
            if new.pending
                && kept
                    .gates
                    .iter()
                    .any(|old| of(old) && !old.pending && old.main == new.main)
            {
                continue;
            }
            let pos = kept
                .gates
                .iter()
                .position(|old| of(old) && old.pending && old.main == new.main && !new.pending);
            kept.gates.retain(|old| !of(old));
            match pos {
                Some(at) => kept.gates.insert(at.min(kept.gates.len()), new),
                None => kept.gates.push(new),
            }
        }
        for new in sent {
            if !kept.sent.contains(&new) {
                kept.sent.push(new);
            }
        }
        if kept.gates == self.kept.gates && kept.sent == self.kept.sent {
            return Ok(());
        }
        kept.sent.retain(|row| !over.contains(&row.build));
        self.save(kept).await
    }
}
