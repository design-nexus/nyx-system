//! Transactional configuration change journal and guarded rollback for user settings.

use crate::{Layer, Layers, portable};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;

const LIMIT: usize = 100;

pub type Values = BTreeMap<String, Value>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Applied,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Revision {
    pub revision: u64,
    pub timestamp: u64,
    pub source: String,
    pub rollback_of: Option<u64>,
    pub status: Status,
    pub before: Values,
    pub after: Values,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalData {
    version: u32,
    next_revision: u64,
    entries: Vec<Revision>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RollbackReport {
    pub status: &'static str,
    pub revision: u64,
    pub rollback_of: u64,
    pub restored: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Journal {
    path: PathBuf,
}

impl Journal {
    /// The standard user-scoped history path (`$XDG_STATE_HOME/nyx/config/history.json`).
    pub fn standard() -> Result<Self> {
        let dir = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .map(|p| p.join(".local/state"))
            })
            .context("No user state directory is available")?;
        Ok(Self {
            path: dir.join("nyx/config/history.json"),
        })
    }

    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_data(&self) -> Result<JournalData> {
        let file = match fs::File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(JournalData {
                    version: 1,
                    next_revision: 1,
                    entries: Vec::new(),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let data: JournalData = serde_json::from_reader(file).context("Invalid Config history")?;
        ensure!(data.version == 1, "Unsupported Config history version");
        Ok(data)
    }

    fn write_data(&self, data: &JournalData) -> Result<()> {
        let dir = self.path.parent().context("Invalid Config history path")?;
        fs::create_dir_all(dir)?;
        let mut file = NamedTempFile::new_in(dir)?;
        serde_json::to_writer(file.as_file_mut(), data)?;
        file.as_file().sync_all()?;
        file.persist(&self.path)?;
        fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<Revision>> {
        let mut entries = self.read_data()?.entries;
        entries.reverse();
        Ok(entries)
    }

    pub fn begin(&self, source: &str, before: Values, rollback_of: Option<u64>) -> Result<u64> {
        let mut data = self.read_data()?;
        let revision = data.next_revision;
        data.next_revision = revision
            .checked_add(1)
            .context("Config history revision counter overflow")?;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        data.entries.push(Revision {
            revision,
            timestamp,
            source: source.to_owned(),
            rollback_of,
            status: Status::Pending,
            before,
            after: Values::new(),
        });
        if data.entries.len() > LIMIT {
            let overflow = data.entries.len() - LIMIT;
            data.entries.drain(0..overflow);
        }
        self.write_data(&data)?;
        Ok(revision)
    }

    pub fn finish(&self, revision: u64, after: Values, ok: bool) -> Result<()> {
        let mut data = self.read_data()?;
        let entry = data
            .entries
            .iter_mut()
            .find(|entry| entry.revision == revision)
            .context("Config history revision disappeared")?;
        entry.status = if ok { Status::Applied } else { Status::Failed };
        entry.after = after;
        self.write_data(&data)
    }

    /// Capture current user-layer values for the given portable IDs (`Value::Null` when unset in user layer).
    pub fn snapshot_ids(layers: &Layers, ids: &[String]) -> Result<Values> {
        let mut values = Values::new();
        for id in ids {
            let value = match portable::read_user_value(layers, id)? {
                Some(v) => v,
                None => Value::Null,
            };
            values.insert(id.clone(), value);
        }
        Ok(values)
    }

    /// Roll back a previously applied revision if live user-layer values still match its recorded `after` state.
    pub fn rollback(&self, layers: &Layers, revision_id: u64, dry_run: bool) -> Result<RollbackReport> {
        let data = self.read_data()?;
        let target = data
            .entries
            .iter()
            .find(|entry| entry.revision == revision_id)
            .with_context(|| format!("Config revision {revision_id} not found"))?;
        ensure!(
            target.status == Status::Applied,
            "Only applied config revisions can be rolled back"
        );
        ensure!(
            !target.after.is_empty(),
            "Config revision {revision_id} recorded no changes"
        );

        let ids: Vec<String> = target.before.keys().cloned().collect();
        let live = Self::snapshot_ids(layers, &ids)?;
        for (id, recorded_after) in &target.after {
            let current = live.get(id).unwrap_or(&Value::Null);
            ensure!(
                current == recorded_after,
                "Setting {id} changed since revision {revision_id}; refusing silent overwrite"
            );
        }

        if dry_run {
            return Ok(RollbackReport {
                status: "preview",
                revision: revision_id,
                rollback_of: revision_id,
                restored: ids,
            });
        }

        let new_rev = self.begin("rollback", live, Some(revision_id))?;
        let apply_result = (|| -> Result<()> {
            for (id, before_val) in &target.before {
                let (domain, key) = portable::split_id(id)?;
                if before_val.is_null() {
                    layers.reset(Layer::User, domain, key)?;
                } else {
                    let toml_val = portable::json_to_toml(before_val)?;
                    layers.set(Layer::User, domain, key, toml_val)?;
                }
            }
            Ok(())
        })();

        let after_snapshot = Self::snapshot_ids(layers, &ids).unwrap_or_default();
        self.finish(new_rev, after_snapshot, apply_result.is_ok())?;
        apply_result?;

        Ok(RollbackReport {
            status: "rolled_back",
            revision: new_rev,
            rollback_of: revision_id,
            restored: ids,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_layers(dir: &Path) -> Layers {
        Layers {
            defaults: dir.join("defaults"),
            system: dir.join("system"),
            user: dir.join("user"),
        }
    }

    #[test]
    fn journal_caps_at_limit_and_rolls_back_with_drift_guard() {
        let dir = tempfile::tempdir().unwrap();
        let layers = test_layers(dir.path());
        let journal = Journal::at(dir.path().join("state/history.json"));

        layers
            .set(Layer::User, "appearance", "theme", toml::Value::String("nord".into()))
            .unwrap();
        let ids = vec!["appearance.theme".to_string()];
        let before = Journal::snapshot_ids(&layers, &ids).unwrap();
        let rev = journal.begin("set", before, None).unwrap();
        layers
            .set(Layer::User, "appearance", "theme", toml::Value::String("dracula".into()))
            .unwrap();
        let after = Journal::snapshot_ids(&layers, &ids).unwrap();
        journal.finish(rev, after, true).unwrap();

        // Dry run succeeds
        let preview = journal.rollback(&layers, rev, true).unwrap();
        assert_eq!(preview.status, "preview");
        assert_eq!(
            layers.get("appearance", "theme").unwrap().unwrap().0.as_str(),
            Some("dracula")
        );

        // Actual rollback restores nord
        let done = journal.rollback(&layers, rev, false).unwrap();
        assert_eq!(done.status, "rolled_back");
        assert_eq!(
            layers.get("appearance", "theme").unwrap().unwrap().0.as_str(),
            Some("nord")
        );

        // Drift after revision causes rollback to refuse
        layers
            .set(Layer::User, "appearance", "theme", toml::Value::String("gruvbox".into()))
            .unwrap();
        assert!(journal.rollback(&layers, rev, false).is_err());

        // Cap at 100 entries
        for i in 0..110 {
            let r = journal.begin("bulk", Values::new(), None).unwrap();
            let mut m = Values::new();
            m.insert("appearance.theme".into(), serde_json::json!(format!("t-{i}")));
            journal.finish(r, m, true).unwrap();
        }
        assert_eq!(journal.list().unwrap().len(), LIMIT);
    }
}
