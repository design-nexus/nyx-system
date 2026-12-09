//! Portable user-layer configuration export, selective apply, and compare-and-swap updates.

use crate::{
    Layer, Layers, SCHEMA_KEY,
    history::{Journal, Values},
    key_path, lookup,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const BUNDLE_VERSION: u32 = 2;
pub const MAX_BUNDLE_BYTES: usize = 256 * 1024;

/// User-layer domains that may be exported or synchronized between machines.
/// Machine-scoped `/etc/nyxos/overrides/system.json` is never part of portable export.
pub const PORTABLE_DOMAINS: &[&str] = &[
    "appearance",
    "apps",
    "bar",
    "capture",
    "control-center",
    "desktop",
    "dock",
    "hyprland",
    "idle",
    "input",
    "lock",
    "notifications",
    "power",
    "proxy",
    "security",
    "shell",
    "switcher",
    "updates",
];

const SENSITIVE_FRAGMENTS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "credential",
    "cookie",
    "private-key",
    "private_key",
    "api-key",
    "api_key",
    "auth",
];

const BLOCKED_SEGMENTS: &[&str] = &[
    "exec",
    "on_click",
    "on-click",
    "on_right_click",
    "on-right-click",
    "on_middle_click",
    "on-middle-click",
    "source",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    pub version: u32,
    pub values: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ApplyReport {
    pub status: &'static str,
    pub changed: Vec<String>,
    pub unchanged: Vec<String>,
    pub skipped: Vec<String>,
}

/// Split `<domain>.<key>` and validate that it is portable and non-sensitive.
pub fn split_id(id: &str) -> Result<(&str, &str)> {
    ensure!(!id.is_empty() && id.len() <= 256, "Invalid setting ID");
    let (domain, key) = id
        .split_once('.')
        .with_context(|| format!("Setting ID must be <domain>.<key>: {id}"))?;
    ensure!(
        PORTABLE_DOMAINS.contains(&domain),
        "Setting domain {domain} is not portable"
    );
    key_path(key)?;
    ensure!(
        key != SCHEMA_KEY && !key.starts_with(&format!("{SCHEMA_KEY}.")),
        "Schema version is not portable"
    );
    ensure!(
        !(domain == "bar" && (key == "custom" || key.starts_with("custom."))),
        "Custom bar module {id} cannot be exported or synchronized"
    );
    let lower = key.to_ascii_lowercase();
    ensure!(
        !SENSITIVE_FRAGMENTS.iter().any(|frag| lower.contains(frag))
            && !lower.split('.').any(|seg| BLOCKED_SEGMENTS.contains(&seg)),
        "Sensitive or command-execution setting {id} cannot be exported or synchronized"
    );
    Ok((domain, key))
}

pub fn is_portable_id(id: &str) -> bool {
    split_id(id).is_ok()
}

pub fn toml_to_json(value: &toml::Value) -> Result<Value> {
    Ok(match value {
        toml::Value::String(s) => Value::String(s.clone()),
        toml::Value::Integer(i) => Value::Number((*i).into()),
        toml::Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(Value::Number)
            .context("Non-finite float in TOML")?,
        toml::Value::Boolean(b) => Value::Bool(*b),
        toml::Value::Datetime(dt) => Value::String(dt.to_string()),
        toml::Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(toml_to_json(item)?);
            }
            Value::Array(out)
        }
        toml::Value::Table(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(k.clone(), toml_to_json(v)?);
            }
            Value::Object(out)
        }
    })
}

pub fn json_to_toml(value: &Value) -> Result<toml::Value> {
    Ok(match value {
        Value::Null => bail!("Null cannot be stored as a TOML value"),
        Value::Bool(b) => toml::Value::Boolean(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                toml::Value::Integer(i)
            } else if let Some(u) = n.as_u64() {
                toml::Value::Integer(i64::try_from(u).context("Integer out of TOML range")?)
            } else if let Some(f) = n.as_f64() {
                ensure!(f.is_finite(), "Float must be finite");
                toml::Value::Float(f)
            } else {
                bail!("Unsupported JSON number")
            }
        }
        Value::String(s) => toml::Value::String(s.clone()),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(json_to_toml(item)?);
            }
            toml::Value::Array(out)
        }
        Value::Object(map) => {
            let mut out = toml::Table::new();
            for (k, v) in map {
                out.insert(k.clone(), json_to_toml(v)?);
            }
            toml::Value::Table(out)
        }
    })
}

pub(crate) fn read_user_value(layers: &Layers, id: &str) -> Result<Option<Value>> {
    let (domain, key) = split_id(id)?;
    let table = layers.read(Layer::User, domain)?;
    let path = key_path(key)?;
    match lookup(&table, &path) {
        Some(v) => Ok(Some(toml_to_json(v)?)),
        None => Ok(None),
    }
}

fn flatten_table(domain: &str, prefix: &str, table: &toml::Table, out: &mut Values) {
    for (k, v) in table {
        if prefix.is_empty() && k == SCHEMA_KEY {
            continue;
        }
        let next_key = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match v {
            toml::Value::Table(sub) => flatten_table(domain, &next_key, sub, out),
            leaf => {
                let id = format!("{domain}.{next_key}");
                if is_portable_id(&id)
                    && let Ok(json_val) = toml_to_json(leaf)
                {
                    out.insert(id, json_val);
                }
            }
        }
    }
}

/// Export all portable user-layer settings across NyxOS domains as a v2 bundle.
pub fn export_user(layers: &Layers) -> Result<Bundle> {
    let mut values = Values::new();
    for domain in PORTABLE_DOMAINS {
        let table = layers.read(Layer::User, domain)?;
        flatten_table(domain, "", &table, &mut values);
    }
    Ok(Bundle {
        version: BUNDLE_VERSION,
        values,
    })
}

/// Parse and validate a portable v2 configuration bundle.
pub fn parse_bundle(raw: &str) -> Result<Bundle> {
    ensure!(
        raw.len() <= MAX_BUNDLE_BYTES,
        "Configuration bundle exceeds maximum size"
    );
    let bundle: Bundle = serde_json::from_str(raw).context("Invalid configuration bundle JSON")?;
    ensure!(
        bundle.version == BUNDLE_VERSION,
        "Unsupported configuration bundle version"
    );
    for id in bundle.values.keys() {
        split_id(id)?;
    }
    Ok(bundle)
}

/// Apply a bundle (optionally filtered to `only` IDs), recording a tracked revision in `journal`.
pub fn apply_bundle_with_journal(
    layers: &Layers,
    journal: &Journal,
    bundle: &Bundle,
    only: Option<&[String]>,
    dry_run: bool,
    source: &str,
) -> Result<ApplyReport> {
    let mut selected = Vec::new();
    let mut skipped = Vec::new();

    if let Some(only_ids) = only {
        ensure!(!only_ids.is_empty(), "Supply at least one setting ID with --only");
        for id in only_ids {
            split_id(id)?;
            ensure!(
                bundle.values.contains_key(id),
                "Setting {id} is not present in the bundle"
            );
            selected.push(id.clone());
        }
        for id in bundle.values.keys() {
            if !only_ids.contains(id) {
                skipped.push(id.clone());
            }
        }
    } else {
        for id in bundle.values.keys() {
            if is_portable_id(id) {
                selected.push(id.clone());
            } else {
                skipped.push(id.clone());
            }
        }
    }

    let mut changed = Vec::new();
    let mut unchanged = Vec::new();
    for id in &selected {
        let target = &bundle.values[id];
        let current = read_user_value(layers, id)?.unwrap_or(Value::Null);
        if &current == target {
            unchanged.push(id.clone());
        } else {
            // Validate TOML conversion upfront even in dry-run.
            if !target.is_null() {
                json_to_toml(target)?;
            }
            changed.push(id.clone());
        }
    }

    if dry_run || changed.is_empty() {
        return Ok(ApplyReport {
            status: if dry_run { "preview" } else { "applied" },
            changed,
            unchanged,
            skipped,
        });
    }

    let before = Journal::snapshot_ids(layers, &changed)?;
    let rev = journal.begin(source, before, None)?;
    let result = (|| -> Result<()> {
        let mut by_domain: BTreeMap<&str, Vec<(&str, Option<toml::Value>)>> = BTreeMap::new();
        for id in &changed {
            let (domain, key) = split_id(id)?;
            let target = &bundle.values[id];
            let next = if target.is_null() {
                None
            } else {
                Some(json_to_toml(target)?)
            };
            by_domain.entry(domain).or_default().push((key, next));
        }
        for (domain, ops) in by_domain {
            layers.apply_batch(Layer::User, domain, &ops)?;
        }
        Ok(())
    })();
    let after = Journal::snapshot_ids(layers, &changed).unwrap_or_default();
    journal.finish(rev, after, result.is_ok())?;
    result?;

    Ok(ApplyReport {
        status: "applied",
        changed,
        unchanged,
        skipped,
    })
}

/// Apply a bundle using the standard user history journal.
pub fn apply_bundle(
    layers: &Layers,
    bundle: &Bundle,
    only: Option<&[String]>,
    dry_run: bool,
    source: &str,
) -> Result<ApplyReport> {
    let journal = Journal::standard()?;
    apply_bundle_with_journal(layers, &journal, bundle, only, dry_run, source)
}

/// Compare-and-swap apply: succeeds only if every key in `expected` matches live user-layer state.
pub fn apply_if_unchanged_with_journal(
    layers: &Layers,
    journal: &Journal,
    apply: &Values,
    expected: &Values,
    source: &str,
) -> Result<ApplyReport> {
    for (id, want_before) in expected {
        split_id(id)?;
        let actual = read_user_value(layers, id)?.unwrap_or(Value::Null);
        ensure!(
            &actual == want_before,
            "Setting {id} changed locally while applying synchronized settings"
        );
    }
    let mut values = Values::new();
    for (id, val) in apply {
        split_id(id)?;
        if !val.is_null() {
            json_to_toml(val)?;
        }
        values.insert(id.clone(), val.clone());
    }
    let bundle = Bundle {
        version: BUNDLE_VERSION,
        values,
    };
    apply_bundle_with_journal(layers, journal, &bundle, None, false, source)
}

pub fn apply_if_unchanged(
    layers: &Layers,
    apply: &Values,
    expected: &Values,
    source: &str,
) -> Result<ApplyReport> {
    let journal = Journal::standard()?;
    apply_if_unchanged_with_journal(layers, &journal, apply, expected, source)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn test_layers(dir: &Path) -> Layers {
        Layers {
            defaults: dir.join("defaults"),
            system: dir.join("system"),
            user: dir.join("user"),
        }
    }

    #[test]
    fn export_and_selective_apply_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let layers = test_layers(dir.path());
        let journal = Journal::at(dir.path().join("state/history.json"));

        layers
            .set(Layer::User, "appearance", "theme", toml::Value::String("nord".into()))
            .unwrap();
        layers
            .set(Layer::User, "idle", "lock", toml::Value::Integer(300))
            .unwrap();

        let bundle = export_user(&layers).unwrap();
        assert_eq!(bundle.values.get("appearance.theme"), Some(&serde_json::json!("nord")));
        assert_eq!(bundle.values.get("idle.lock"), Some(&serde_json::json!(300)));

        // Reset target layers and apply only appearance.theme
        let target_layers = test_layers(&dir.path().join("target"));
        let only = vec!["appearance.theme".to_string()];
        let preview = apply_bundle_with_journal(&target_layers, &journal, &bundle, Some(&only), true, "test").unwrap();
        assert_eq!(preview.status, "preview");
        assert_eq!(preview.changed, vec!["appearance.theme"]);
        assert!(read_user_value(&target_layers, "appearance.theme").unwrap().is_none());

        let applied = apply_bundle_with_journal(&target_layers, &journal, &bundle, Some(&only), false, "test").unwrap();
        assert_eq!(applied.status, "applied");
        assert_eq!(
            read_user_value(&target_layers, "appearance.theme").unwrap(),
            Some(serde_json::json!("nord"))
        );
        assert!(read_user_value(&target_layers, "idle.lock").unwrap().is_none());
    }

    #[test]
    fn rejects_non_portable_and_sensitive_keys() {
        assert!(!is_portable_id("system.hostname"));
        assert!(!is_portable_id("shell.api_token"));
        assert!(!is_portable_id("appearance.schema"));
        assert!(!is_portable_id("bar.custom.weather.exec"));
        assert!(!is_portable_id("bar.custom.weather.interval"));
        assert!(!is_portable_id("bar.items.foo.on_click"));
        assert!(!is_portable_id("bar.items.foo.on-right-click"));
        assert!(!is_portable_id("shell.launcher.exec"));
        assert!(!is_portable_id("bar.module.source"));
        assert!(is_portable_id("shell.bar.height"));
        assert!(parse_bundle(r#"{"version":1,"values":{}}"#).is_err());
        assert!(parse_bundle(r#"{"version":2,"values":{"system.hostname":"x"}}"#).is_err());
        assert!(parse_bundle(r#"{"version":2,"values":{"bar.custom.x":"y"}}"#).is_err());
    }

    #[test]
    fn cas_apply_rejects_local_drift() {
        let dir = tempfile::tempdir().unwrap();
        let layers = test_layers(dir.path());
        let journal = Journal::at(dir.path().join("state/history.json"));

        layers
            .set(Layer::User, "appearance", "theme", toml::Value::String("nord".into()))
            .unwrap();
        let mut expected = Values::new();
        expected.insert("appearance.theme".into(), serde_json::json!("dracula"));
        let mut apply = Values::new();
        apply.insert("appearance.theme".into(), serde_json::json!("tokyo-night"));

        assert!(apply_if_unchanged_with_journal(&layers, &journal, &apply, &expected, "sync").is_err());

        expected.insert("appearance.theme".into(), serde_json::json!("nord"));
        let report = apply_if_unchanged_with_journal(&layers, &journal, &apply, &expected, "sync").unwrap();
        assert_eq!(report.changed, vec!["appearance.theme"]);
        assert_eq!(
            read_user_value(&layers, "appearance.theme").unwrap(),
            Some(serde_json::json!("tokyo-night"))
        );
    }
}
