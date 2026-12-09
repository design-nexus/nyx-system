//! Named portable configuration profiles and workspace range profiles.

use crate::registry::parse_bundle;
use anyhow::{Context, Result, ensure};
use nyx_config::{Layer, Layers, portable::Bundle};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
};
use tempfile::NamedTempFile;

pub const WORKSPACE_MAX: u32 = 32;
const MAX_PROFILE_BYTES: u64 = 262_144;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct WorkspaceRange {
    pub first: u32,
    pub last: u32,
}

pub fn valid_profile_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn profile_path(base_dir: &Path, name: &str) -> Result<PathBuf> {
    ensure!(
        valid_profile_name(name),
        "Profile name must be 1-64 characters (letters, digits, '-' or '_')"
    );
    Ok(base_dir.join("profiles").join(format!("{name}.json")))
}

pub fn save_profile(base_dir: &Path, name: &str, document: &str) -> Result<()> {
    let bundle: Bundle = parse_bundle(document)?;
    let path = profile_path(base_dir, name)?;
    let directory = path.parent().context("Invalid profile directory")?;
    fs::create_dir_all(directory)?;
    let mut staged = NamedTempFile::new_in(directory)?;
    serde_json::to_writer_pretty(staged.as_file_mut(), &bundle)?;
    staged.as_file().sync_all()?;
    staged.persist(path)?;
    Ok(())
}

pub fn load_profile(base_dir: &Path, name: &str) -> Result<String> {
    let path = profile_path(base_dir, name)?;
    let mut text = String::new();
    fs::File::open(path)?
        .take(MAX_PROFILE_BYTES + 1)
        .read_to_string(&mut text)?;
    let bundle = parse_bundle(&text)?;
    Ok(serde_json::to_string(&bundle)?)
}

pub fn workspace_profiles(layers: &Layers) -> Result<Value> {
    let table = layers.merged("workspaces")?;
    let active = table
        .get("active")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let mut profiles = Vec::new();
    if let Some(toml::Value::Table(map)) = table.get("profiles") {
        for (name, val) in map {
            if let Some(sub) = val.as_table()
                && let (Some(first), Some(last)) = (
                    sub.get("first").and_then(|v| v.as_integer()),
                    sub.get("last").and_then(|v| v.as_integer()),
                )
            {
                profiles.push(json!({ "name": name, "first": first, "last": last }));
            }
        }
    }
    Ok(json!({ "profiles": profiles, "active": active }))
}

pub fn save_workspace_profile(layers: &Layers, name: &str, first: u32, last: u32) -> Result<()> {
    let name = name.trim();
    ensure!(
        valid_profile_name(name),
        "Invalid workspace profile name"
    );
    ensure!(
        first >= 1 && first <= last && last <= WORKSPACE_MAX,
        "Invalid workspace range"
    );
    let current = layers.read(Layer::User, "workspaces")?;
    let existing_count = current
        .get("profiles")
        .and_then(|v| v.as_table())
        .map_or(0, |t| t.len());
    let already = current
        .get("profiles")
        .and_then(|v| v.as_table())
        .is_some_and(|t| t.contains_key(name));
    ensure!(existing_count < 32 || already, "Too many workspace profiles");

    let mut range = toml::Table::new();
    range.insert("first".into(), toml::Value::Integer(i64::from(first)));
    range.insert("last".into(), toml::Value::Integer(i64::from(last)));
    layers.set(
        Layer::User,
        "workspaces",
        &format!("profiles.{name}"),
        toml::Value::Table(range),
    )
}

pub fn select_workspace_profile(layers: &Layers, name: &str) -> Result<()> {
    if !name.is_empty() {
        let table = layers.merged("workspaces")?;
        let profiles: BTreeMap<String, WorkspaceRange> = table
            .get("profiles")
            .cloned()
            .and_then(|v| v.try_into().ok())
            .unwrap_or_default();
        let range = profiles
            .get(name)
            .context("Workspace profile unavailable")?;
        let shellctl = std::env::var("NYX_SHELLCTL_BIN").unwrap_or_else(|_| "nyx-shellctl".into());
        let status = std::process::Command::new(shellctl)
            .args([
                "invoke",
                "workspace.focus",
                &json!({ "workspace": range.first }).to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("Could not focus workspace")?;
        ensure!(status.success(), "Could not focus the workspace");
    }
    layers.set(
        Layer::User,
        "workspaces",
        "active",
        toml::Value::String(name.to_owned()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_loads_named_profiles_safely() {
        let dir = tempfile::tempdir().unwrap();
        let doc = r#"{"version":2,"values":{"appearance.theme":"nord"}}"#;
        save_profile(dir.path(), "work", doc).unwrap();
        let loaded = load_profile(dir.path(), "work").unwrap();
        let parsed: Bundle = serde_json::from_str(&loaded).unwrap();
        assert_eq!(parsed.values.get("appearance.theme"), Some(&json!("nord")));

        assert!(save_profile(dir.path(), "../evil", doc).is_err());
        assert!(save_profile(dir.path(), "bad", r#"{"version":1,"values":{}}"#).is_err());
    }
}
