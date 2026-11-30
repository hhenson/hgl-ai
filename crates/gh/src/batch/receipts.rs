use hgl_ai_bus::Bus;
use hgl_ai_proto::{BatchReviewReceipt, HostRecord, Seat, TreeRecord, Verdict};

use crate::{Result, Settings, exec::Gh, state};

use super::{Batch, DropSource, Member, MemberHead, Service, read, validate_repo};

pub(super) struct Receipt {
    pub seq: u64,
    pub value: BatchReviewReceipt,
}

impl Receipt {
    pub fn verdict(&self, member: &MemberHead) -> Option<Verdict> {
        member_verdict(&self.value, member)
    }
}

fn member_verdict(receipt: &BatchReviewReceipt, member: &MemberHead) -> Option<Verdict> {
    receipt
        .members
        .iter()
        .find(|m| m.pr == member.pr && m.head == member.head)
        .map(|m| m.verdict)
}

/// A review applicable to the current batch. A carried review exposes only the
/// original clean verdicts on retained member heads.
pub struct Review {
    receipt: BatchReviewReceipt,
    members: Vec<Member>,
    pub carried: bool,
}

impl Review {
    pub fn reviewer(&self) -> &Seat {
        &self.receipt.reviewer
    }

    pub fn verdict(&self, member: &MemberHead) -> Option<Verdict> {
        self.members.iter().find(|m| m.at == *member)?;
        member_verdict(&self.receipt, member)
    }
}

impl<G: Gh> Service<'_, G> {
    pub(super) async fn drop_receipt(
        &self,
        batch: &Batch,
        trees: &[TreeRecord],
    ) -> Result<Option<(Receipt, DropSource)>> {
        if let Some(receipt) = self.receipt(batch, trees, None).await? {
            let source = DropSource {
                tip: batch.tip.clone(),
                members: batch.members.clone(),
                receipt_seq: receipt.seq,
                paths_proven: true,
                overlaps: Default::default(),
                remaining_clean: false,
            };
            return Ok(Some((receipt, source)));
        }
        let Some(source) = &batch.drop_source else {
            return Ok(None);
        };
        Ok(self
            .receipt(batch, trees, Some(source))
            .await?
            .map(|r| (r, source.clone())))
    }

    pub(super) async fn receipt(
        &self,
        batch: &Batch,
        trees: &[TreeRecord],
        source: Option<&DropSource>,
    ) -> Result<Option<Receipt>> {
        let draft = batch.draft()?;
        let seats = [
            self.settings.controller.clone(),
            self.settings.coord_seat.clone(),
        ];
        let seats = if seats[0] == seats[1] || seats[1].is_reserved() {
            &seats[..1]
        } else {
            &seats[..]
        };
        let hosts = self.bus.hosts().await?;
        if source.is_some_and(|s| !batch.members.iter().all(|m| s.members.contains(m))) {
            return Ok(None);
        }
        let (tip, members, mut from) = source
            .map_or((batch.tip.as_str(), batch.members.as_slice(), 1), |c| {
                (c.tip.as_str(), c.members.as_slice(), c.receipt_seq)
            });
        let mut found = None;
        loop {
            let (notes, last) = self.bus.read_page(seats, from, 1000).await?;
            for note in notes {
                if source.is_some_and(|c| c.receipt_seq != note.seq) {
                    return Ok(found);
                }
                if let Some(value) =
                    state::routed_batch_receipt(&self.settings.owner, &note.note, draft)
                    && matches(&value, self.repo, batch, tip, members, trees, &hosts)
                {
                    found = Some(Receipt {
                        seq: note.seq,
                        value,
                    });
                }
            }
            let Some(last) = last else { return Ok(found) };
            if source.is_some() {
                return Ok(found);
            }
            from = last + 1;
        }
    }
}

fn matches(
    receipt: &BatchReviewReceipt,
    repo: &str,
    batch: &Batch,
    tip: &str,
    members: &[Member],
    trees: &[TreeRecord],
    hosts: &[HostRecord],
) -> bool {
    receipt.repo == repo
        && receipt.batch == batch.id
        && receipt.main == batch.main
        && receipt.tip == tip
        && receipt.members.len() == members.len()
        && state::reviewer_identity_matches(hosts, &receipt.reviewer, receipt.family) == Some(true)
        && members.iter().all(|m| {
            let families = state::author_families(trees, repo, m.task);
            !families.is_empty()
                && !families.contains(&receipt.family)
                && receipt
                    .members
                    .iter()
                    .any(|r| r.pr == m.pr && r.head == m.head)
        })
}

/// Resolve the current batch's independent receipt without changing GitHub or the hub.
/// A carry is eligible only once CI is green on the exact rebuilt tip.
pub async fn review<G: Gh>(
    gh: &G,
    settings: &Settings,
    bus: &Bus,
    repo: &str,
    id: u64,
    tip: &str,
) -> Result<Option<Review>> {
    validate_repo(settings, repo)?;
    let service = Service {
        gh,
        settings,
        bus,
        repo,
    };
    service.available().await?;
    let batch = read(bus, repo, id).await?;
    if batch.tip != tip || batch.pending.is_some() || batch.draft_pr.is_none() {
        return Ok(None);
    }
    let trees = bus.trees().await?;
    let (receipt, carried) = if let Some(r) = service.receipt(&batch, &trees, None).await? {
        (r, false)
    } else if batch.carry_candidate()
        && let Some(source) = &batch.drop_source
        && service.green(tip).await?
        && let Some(r) = service.receipt(&batch, &trees, Some(source)).await?
        && batch
            .members
            .iter()
            .all(|m| r.verdict(&m.at) == Some(Verdict::Clean))
    {
        (r, true)
    } else {
        return Ok(None);
    };
    service
        .verify_members(&batch.main, &batch.members, false)
        .await?;
    service.verify_batch_pull(&batch, &[tip]).await?;
    if read(bus, repo, id).await? != batch {
        return Ok(None);
    }
    Ok(Some(Review {
        receipt: receipt.value,
        members: batch.members,
        carried,
    }))
}
