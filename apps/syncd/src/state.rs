use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub const VERSION: u32 = 1;
pub const MAX_PEERS: usize = 16;
pub type Values = BTreeMap<String, Value>;
type Clock = BTreeMap<String, u64>;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Revision {
    pub value: Value,
    pub writer: String,
    pub clock: Clock,
}

pub type Revisions = BTreeMap<String, Vec<Revision>>;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Packet {
    pub version: u32,
    pub sender: String,
    pub recipient: String,
    pub sequence: u64,
    pub settings: Revisions,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pending {
    pub before: Values,
    pub after: Values,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub version: u32,
    pub identity: String,
    pub peers: BTreeSet<String>,
    pub selected: BTreeSet<String>,
    pub overrides: BTreeSet<String>,
    pub sequence: u64,
    pub received: BTreeMap<String, u64>,
    pub settings: Revisions,
    pub observed: Values,
    pub pending: Option<Pending>,
}

impl State {
    pub fn new(identity: String) -> Self {
        Self {
            version: VERSION,
            identity,
            peers: BTreeSet::new(),
            selected: BTreeSet::new(),
            overrides: BTreeSet::new(),
            sequence: 0,
            received: BTreeMap::new(),
            settings: BTreeMap::new(),
            observed: BTreeMap::new(),
            pending: None,
        }
    }

    pub fn active(&self, id: &str) -> bool {
        self.selected.contains(id) && !self.overrides.contains(id)
    }

    pub fn tick(&mut self) -> Result<u64> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .context("Settings Sync revision counter is full")?;
        Ok(self.sequence)
    }

    pub fn revise(&mut self, id: &str, value: Value, resolve: bool) -> Result<()> {
        let sequence = self.tick()?;
        let versions = self.settings.entry(id.into()).or_default();
        let mut clock = Clock::new();
        for known in versions.iter() {
            // While a conflict is open, a new local edit supersedes only the
            // local branch. An explicit resolution can supersede every branch.
            if resolve || known.writer == self.identity {
                for (device, sequence) in &known.clock {
                    let entry = clock.entry(device.clone()).or_default();
                    *entry = (*entry).max(*sequence);
                }
            }
        }
        clock.insert(self.identity.clone(), sequence);
        merge(
            versions,
            Revision {
                value,
                writer: self.identity.clone(),
                clock,
            },
        )
    }

    pub fn capture(&mut self, values: &Values) -> Result<()> {
        for (id, value) in values {
            if self.active(id) && self.observed.get(id) != Some(value) {
                let conflict = self
                    .settings
                    .get(id)
                    .is_some_and(|versions| unique(versions).len() > 1);
                self.revise(id, value.clone(), !conflict)?;
                self.observed.insert(id.clone(), value.clone());
            }
        }
        Ok(())
    }
}

fn follows(left: &Clock, right: &Clock) -> bool {
    right
        .iter()
        .all(|(device, counter)| left.get(device).is_some_and(|value| value >= counter))
}

pub fn merge(versions: &mut Vec<Revision>, candidate: Revision) -> Result<()> {
    for old in versions.iter() {
        if old.clock == candidate.clock {
            ensure!(
                old.value == candidate.value && old.writer == candidate.writer,
                "Conflicting data for a Settings Sync revision"
            );
            return Ok(());
        }
        if follows(&old.clock, &candidate.clock) {
            return Ok(());
        }
    }
    versions.retain(|old| !follows(&candidate.clock, &old.clock));
    ensure!(
        versions.len() < MAX_PEERS,
        "Too many concurrent revisions for one setting"
    );
    versions.push(candidate);
    versions.sort_by(|a, b| a.clock.cmp(&b.clock));
    Ok(())
}

pub fn unique(versions: &[Revision]) -> Vec<&Value> {
    let mut found = Vec::new();
    for revision in versions {
        if !found.contains(&&revision.value) {
            found.push(&revision.value);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn revision(value: u32, writer: &str, clock: &[(&str, u64)]) -> Revision {
        Revision {
            value: json!(value),
            writer: writer.into(),
            clock: clock
                .iter()
                .map(|(device, sequence)| ((*device).into(), *sequence))
                .collect(),
        }
    }

    #[test]
    fn concurrent_values_survive_and_resolution_dominates() {
        let mut versions = Vec::new();
        merge(&mut versions, revision(14, "a", &[("a", 2)])).unwrap();
        merge(&mut versions, revision(16, "b", &[("b", 2)])).unwrap();
        assert_eq!(unique(&versions).len(), 2);
        merge(&mut versions, revision(16, "a", &[("a", 3), ("b", 2)])).unwrap();
        merge(&mut versions, revision(14, "a", &[("a", 2)])).unwrap();
        assert_eq!(unique(&versions), vec![&json!(16)]);
    }

    #[test]
    fn matching_branches_never_manufacture_causality() {
        let mut versions = Vec::new();
        merge(&mut versions, revision(12, "a", &[("a", 2)])).unwrap();
        merge(&mut versions, revision(12, "b", &[("b", 2)])).unwrap();
        merge(
            &mut versions,
            revision(15, "c", &[("a", 1), ("b", 1), ("c", 1)]),
        )
        .unwrap();
        assert_eq!(unique(&versions).len(), 2);
    }
}
