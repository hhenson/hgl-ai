//! Replay an accepted flow decision from the mark alone. In particular, today's
//! rules and clock have no bearing on a waiver accepted before a restart.
use super::*;
use serde_json::json;
use std::collections::BTreeSet;

impl Member {
    fn needs(&self) -> impl Iterator<Item = &Value> {
        self.judged
            .as_ref()
            .and_then(|j| j["needs"].as_array())
            .into_iter()
            .flatten()
    }

    fn proves(&self, name: &str) -> bool {
        self.needs()
            .any(|n| n["name"] == name && n.get("proof").is_some())
    }

    /// Preserve the order of the row's list, including waived needs.
    pub(crate) fn audit(&self) -> Result<Option<Value>> {
        let Some(j) = &self.judged else {
            return Ok(None);
        };
        let mut audit = json!({});
        let mut seen = BTreeSet::new();
        let mut exceptions = Vec::new();
        if let Some(row) = j.get("row") {
            let names: Vec<_> = self.needs().map(|n| &n["name"]).collect();
            audit["rule"] = json!({"id":row["id"],"rev":row["rev"],"needs":names});
        }
        let omissions = j["omitted"].as_array().context("missing omissions")?;
        for omitted in omissions {
            let name = omitted["name"].as_str().context("missing omission name")?;
            ensure!(seen.insert(name), "duplicate omission");
            let row = j.get("row").context("omission without row")?;
            ensure!(
                omitted.get("set") == omissions[0].get("set"),
                "different setters for omissions from one row"
            );
            let mut entry = json!({"proof":name,"kind":"omitted"});
            if let Some(set) = omitted.get("set") {
                ensure!(set["rev"] == row["rev"], "different omission revision");
                entry["by"] = set["by"].clone();
                entry["reason"] = set["reason"].clone();
            } else {
                ensure!(row["rev"] == 0, "missing omission setter");
            }
            exceptions.push(entry);
        }
        let mut waive = |name: &str, waiver: &Value| -> Result<()> {
            let w = &waiver["value"];
            ensure!(
                w["proof"] == name && w["head"] == self.head && w["issue"].as_u64() == self.issue,
                "waiver differs from member or need"
            );
            exceptions.push(json!({"kind":"waived","proof":name,"by":w["set"]["by"],
                "reason":w["set"]["reason"],"until":w["until"]}));
            Ok(())
        };
        for need in self.needs() {
            let name = need["name"].as_str().context("missing need name")?;
            ensure!(seen.insert(name), "duplicate need");
            if let Some(w) = need.get("waiver") {
                waive(name, w)?;
            }
        }
        ensure!(seen.len() == 7, "incomplete flow decision");
        if let Some(w) = j.get("tested_waiver") {
            waive("tested", w)?;
        }
        audit["exceptions"] = json!(exceptions);
        Ok(Some(audit))
    }
}

impl Train {
    pub(crate) fn check_repo(&self, repo: &str) -> Result<()> {
        ensure!(
            self.land
                .repo
                .as_deref()
                .is_none_or(|r| r.eq_ignore_ascii_case(repo)),
            "wrong train repository"
        );
        Ok(())
    }

    pub(crate) fn needs_gate(&self) -> bool {
        self.v != 5 || self.land.members.iter().any(|m| m.proves("tested"))
    }

    pub(super) fn check_flow(&self) -> Result<()> {
        let land = &self.land;
        let repo = land.repo.as_deref().context("missing train repository")?;
        let token = crate::queue::token(repo)?;
        self.visit_bound()?;
        let bound = |stream: &str, subject: &str| -> Result<u64> {
            let mut rows = land
                .evidence
                .hub
                .iter()
                .filter(|b| b.stream == stream && b.subject == subject);
            let b = rows.next().context("missing flow bound")?;
            ensure!(rows.next().is_none() && b.after > 0, "invalid flow bound");
            Ok(b.after)
        };
        ensure!(
            Some(bound("KV_doc_rules", "$KV.doc_rules.rules")?) == land.rules_rev,
            "different rules revision"
        );
        let waived = land.members.iter().any(|m| {
            m.needs()
                .any(|n| n["name"] == "tested" && n.get("waiver").is_some())
        });
        ensure!(self.needs_gate() || land.gate.is_none(), "unexpected gate");
        for m in &land.members {
            bound(
                "KV_doc_forge",
                &format!("$KV.doc_forge.risk.{token}.{}", m.pr),
            )?;
            m.audit()?.context("missing member decision")?;
            if m.proves("no-hold") {
                ensure!(
                    land.hold_labels
                        .as_ref()
                        .is_some_and(|labels| !labels.is_empty()
                            && labels.iter().all(|label| !label.trim().is_empty())),
                    "missing hold labels"
                );
            }
            let support = m.judged.as_ref().and_then(|j| j.get("tested_waiver"));
            let tested = m.needs().find(|n| n["name"] == "tested");
            ensure!(
                support.is_some() == (waived && tested.is_none())
                    && !(waived && m.proves("tested")),
                "incomplete train waiver"
            );
            for w in m.needs().filter_map(|n| n.get("waiver")).chain(support) {
                ensure!(w["value"]["repo"] == repo, "waiver for another repository");
            }
        }
        Ok(())
    }
}
