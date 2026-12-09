use crate::state::{MAX_PEERS, Packet, Pending, State, VERSION, Values, merge, unique};
use anyhow::{Context, Result, ensure};
use nyx_config::{
    Layers,
    history::Journal,
    portable::{apply_if_unchanged_with_journal, export_user, split_id},
};
use nyx_openpgp::{self as openpgp, MAX_SYNC_PACKET};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Serialize)]
pub struct Report {
    pub status: &'static str,
    pub changed: Vec<String>,
    pub conflicts: Values,
    pub unavailable: Vec<String>,
}

#[derive(Serialize)]
pub struct ExchangeReport {
    pub status: &'static str,
    pub received_files: Vec<String>,
    pub published_files: Vec<String>,
    pub reports: Vec<Report>,
}

fn key(input: &str) -> Result<String> {
    openpgp::fingerprint(input).context("Supply the full primary OpenPGP device fingerprint")
}

fn selected(ids: Vec<String>) -> Result<BTreeSet<String>> {
    ensure!(ids.len() <= 256, "Too many selected settings");
    for id in &ids {
        split_id(id)?;
    }
    Ok(ids.into_iter().collect())
}

fn conflicts(state: &State) -> Values {
    state
        .settings
        .iter()
        .filter(|(id, _)| state.active(id))
        .filter_map(|(id, versions)| {
            let distinct = unique(versions);
            (distinct.len() > 1).then(|| (id.clone(), json!(distinct)))
        })
        .collect()
}

fn plan(state: &State, live: &Values) -> (Pending, Vec<String>) {
    let mut pending = Pending {
        before: Values::new(),
        after: Values::new(),
    };
    let mut unavailable = Vec::new();
    for (id, versions) in &state.settings {
        if !state.active(id) {
            continue;
        }
        let distinct = unique(versions);
        let [value] = distinct.as_slice() else {
            continue;
        };
        if split_id(id).is_err() {
            unavailable.push(id.clone());
            continue;
        }
        let current = live.get(id).cloned().unwrap_or(Value::Null);
        if &current != *value {
            pending.before.insert(id.clone(), current);
            pending.after.insert(id.clone(), (*value).clone());
        }
    }
    (pending, unavailable)
}

#[derive(Clone)]
pub struct SyncEngine {
    state_path: PathBuf,
    layers: Layers,
    journal: Journal,
    use_config_dbus: bool,
    lock: Arc<Mutex<()>>,
}

impl SyncEngine {
    pub fn standard() -> Result<Self> {
        let layers = Layers::standard();
        let journal = Journal::standard()?;
        let state_path = layers.user.join("settings-sync.json");
        Ok(Self {
            state_path,
            layers,
            journal,
            use_config_dbus: true,
            lock: Arc::default(),
        })
    }

    #[cfg(test)]
    pub fn with_paths(state_path: PathBuf, layers: Layers, journal: Journal) -> Self {
        Self {
            state_path,
            layers,
            journal,
            use_config_dbus: false,
            lock: Arc::default(),
        }
    }

    fn load_optional(&self) -> Result<Option<State>> {
        let input = match fs::File::open(&self.state_path) {
            Ok(input) => input,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut data = Vec::new();
        input
            .take(4 * MAX_SYNC_PACKET as u64 + 1)
            .read_to_end(&mut data)?;
        ensure!(
            data.len() <= 4 * MAX_SYNC_PACKET,
            "Settings Sync state is too large"
        );
        let state: State = serde_json::from_slice(&data)?;
        ensure!(state.version == VERSION, "Unsupported Settings Sync state");
        Ok(Some(state))
    }

    fn load(&self) -> Result<State> {
        self.load_optional()?
            .context("Initialize Settings Sync with this device's GnuPG fingerprint")
    }

    fn save(&self, state: &State) -> Result<()> {
        let directory = self
            .state_path
            .parent()
            .context("Missing Settings Sync directory")?;
        fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut file, state)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(&self.state_path)?;
        fs::File::open(directory)?.sync_all()?;
        Ok(())
    }

    fn update(
        &self,
        require_ready: bool,
        operation: impl FnOnce(&mut State) -> Result<()>,
    ) -> Result<()> {
        let _guard = self.lock.lock().unwrap();
        let mut state = self.load()?;
        ensure!(
            !require_ready || state.pending.is_none(),
            "Complete or keep the pending local settings first"
        );
        operation(&mut state)?;
        self.save(&state)
    }

    fn observe(&self) -> Result<Values> {
        if self.use_config_dbus
            && let Ok(handle) = tokio::runtime::Handle::try_current()
            && let Ok(raw) = handle.block_on(async {
                let conn = zbus::Connection::session().await?;
                let proxy = zbus::Proxy::new(
                    &conn,
                    "io.github.design_nexus.nyx.Config1",
                    "/io/github/design_nexus/nyx/Config1",
                    "io.github.design_nexus.nyx.Config1",
                )
                .await?;
                proxy.call::<_, _, String>("Export", &()).await
            })
            && let Ok(bundle) = nyx_config::portable::parse_bundle(&raw)
        {
            return Ok(bundle.values);
        }
        Ok(export_user(&self.layers)?.values)
    }

    fn apply_pending(&self, state: &mut State, current: &Values) -> Result<Vec<String>> {
        let Some(pending) = state.pending.as_ref() else {
            return Ok(Vec::new());
        };
        let mut expected = Values::new();
        let mut apply = Values::new();
        for (id, after) in &pending.after {
            let actual = current.get(id).cloned().unwrap_or(Value::Null);
            if &actual == after {
                continue;
            }
            let recorded_before = pending.before.get(id).cloned().unwrap_or(Value::Null);
            ensure!(
                recorded_before == actual,
                "Pending setting {id} changed locally. Use sync recover to keep the local edit"
            );
            expected.insert(id.clone(), actual);
            apply.insert(id.clone(), after.clone());
        }
        if !apply.is_empty() {
            let mut applied_via_dbus = false;
            if self.use_config_dbus
                && let Ok(handle) = tokio::runtime::Handle::try_current()
            {
                let doc = serde_json::to_string(&json!({ "version": 2, "values": apply }))?;
                let exp = serde_json::to_string(&expected)?;
                let res = handle.block_on(async {
                    let conn = zbus::Connection::session().await?;
                    let proxy = zbus::Proxy::new(
                        &conn,
                        "io.github.design_nexus.nyx.Config1",
                        "/io/github/design_nexus/nyx/Config1",
                        "io.github.design_nexus.nyx.Config1",
                    )
                    .await?;
                    proxy.call::<_, _, String>("ApplyIfUnchanged", &(doc, exp)).await
                });
                match res {
                    Ok(_) => applied_via_dbus = true,
                    Err(zbus::Error::MethodError(name, msg, _))
                        if name.as_str() == "org.freedesktop.DBus.Error.Failed" =>
                    {
                        anyhow::bail!("{}", msg.unwrap_or_else(|| "Config1 apply failed".into()));
                    }
                    Err(_) => {}
                }
            }
            if !applied_via_dbus {
                apply_if_unchanged_with_journal(
                    &self.layers,
                    &self.journal,
                    &apply,
                    &expected,
                    "sync",
                )?;
            }
        }
        let pending = state.pending.take().unwrap();
        let changed = pending.after.keys().cloned().collect();
        for (id, val) in pending.after {
            if val.is_null() {
                state.observed.remove(&id);
            } else {
                state.observed.insert(id, val);
            }
        }
        self.save(state)?;
        Ok(changed)
    }

    fn synchronize(&self, state: &mut State, live: &Values, preview: bool) -> Result<Report> {
        let (pending, unavailable) = plan(state, live);
        let mut changed: Vec<String> = pending.after.keys().cloned().collect();
        if !preview {
            state.pending = (!pending.after.is_empty()).then_some(pending);
            self.save(state)?;
            changed = self.apply_pending(state, live)?;
        }
        Ok(Report {
            status: if preview { "preview" } else { "synchronized" },
            changed,
            conflicts: conflicts(state),
            unavailable,
        })
    }

    fn decode_inner(&self, local: &mut State, encrypted: &[u8], preview: bool) -> Result<Report> {
        ensure!(
            local.pending.is_none(),
            "Complete or keep the pending local settings first"
        );
        let (signer, plaintext) = openpgp::open(encrypted)?;
        ensure!(
            local.peers.contains(&signer),
            "The packet signer is not a registered device"
        );
        let packet: Packet = serde_json::from_slice(&plaintext)?;
        ensure!(
            packet.version == VERSION
                && packet.sender == signer
                && packet.recipient == local.identity
                && packet.sequence > 0,
            "The Settings Sync packet has an invalid version, sender or recipient"
        );
        let last = local.received.get(&signer).copied().unwrap_or_default();
        if packet.sequence <= last {
            return Ok(Report {
                status: "already-received",
                changed: Vec::new(),
                conflicts: conflicts(local),
                unavailable: Vec::new(),
            });
        }

        let live = self.observe()?;
        local.capture(&live)?;
        for (id, versions) in packet.settings {
            if !local.active(&id) {
                continue;
            }
            ensure!(
                (1..=MAX_PEERS).contains(&versions.len()),
                "Invalid Settings Sync revision count"
            );
            for revision in versions {
                if revision.writer != local.identity && !local.peers.contains(&revision.writer) {
                    continue;
                }
                ensure!(
                    revision.clock.contains_key(&revision.writer)
                        && revision.clock.len() <= MAX_PEERS
                        && revision.clock.iter().all(|(device, counter)| {
                            key(device).is_ok_and(|canonical| canonical == *device)
                                && *counter > 0
                                && (*device != local.identity || *counter <= local.sequence)
                                && (*device != signer || *counter <= packet.sequence)
                        }),
                    "Invalid Settings Sync revision clock"
                );
                split_id(&id)?;
                if !revision.value.is_null() {
                    nyx_config::portable::json_to_toml(&revision.value)?;
                }
                merge(local.settings.entry(id.clone()).or_default(), revision)?;
            }
        }
        local.received.insert(signer, packet.sequence);
        self.synchronize(local, &live, preview)
    }

    fn encode_inner(&self, state: &mut State, peer: &str) -> Result<Vec<u8>> {
        ensure!(
            state.pending.is_none(),
            "Complete or keep the pending local settings first"
        );
        let peer = key(peer)?;
        ensure!(
            state.peers.contains(&peer),
            "The destination is not a registered device"
        );
        state.capture(&self.observe()?)?;
        let packet = Packet {
            version: VERSION,
            sender: state.identity.clone(),
            recipient: peer,
            sequence: state.tick()?,
            settings: state
                .settings
                .iter()
                .filter(|(id, _)| state.active(id))
                .map(|(id, versions)| (id.clone(), versions.clone()))
                .collect(),
        };
        let encrypted = openpgp::seal(
            &packet.sender,
            &packet.recipient,
            &serde_json::to_vec(&packet)?,
        )?;
        self.save(state)?;
        Ok(encrypted)
    }

    pub fn status(&self) -> Result<String> {
        let _guard = self.lock.lock().unwrap();
        Ok(match self.load_optional()? {
            Some(state) => json!({
                "enabled": true,
                "identity": state.identity,
                "peers": state.peers,
                "selected": state.selected,
                "overrides": state.overrides,
                "received": state.received,
                "conflicts": conflicts(&state),
                "pending": state.pending.as_ref().map(|p| p.after.keys().collect::<Vec<_>>()),
            }),
            None => json!({ "enabled": false }),
        }
        .to_string())
    }

    pub fn init(&self, identity: &str) -> Result<()> {
        let _guard = self.lock.lock().unwrap();
        ensure!(
            self.load_optional()?.is_none(),
            "Settings Sync is already initialized"
        );
        let identity = key(identity)?;
        openpgp::check_key(&identity, true)?;
        self.save(&State::new(identity))
    }

    pub fn trust(&self, fingerprint: &str) -> Result<()> {
        let fingerprint = key(fingerprint)?;
        self.update(true, |state| {
            ensure!(
                fingerprint != state.identity,
                "A device cannot register itself as a peer"
            );
            ensure!(
                state.peers.contains(&fingerprint) || state.peers.len() < MAX_PEERS - 1,
                "Too many registered devices"
            );
            openpgp::check_key(&fingerprint, false)?;
            state.peers.insert(fingerprint);
            Ok(())
        })
    }

    pub fn revoke(&self, fingerprint: &str) -> Result<()> {
        let fingerprint = key(fingerprint)?;
        self.update(false, |state| {
            ensure!(
                fingerprint != state.identity,
                "Cannot revoke own device identity"
            );
            state.peers.remove(&fingerprint);
            Ok(())
        })
    }

    pub fn select(&self, ids: Vec<String>) -> Result<()> {
        let ids = selected(ids)?;
        self.update(true, |state| {
            state.overrides.retain(|id| ids.contains(id));
            state.selected = ids;
            Ok(())
        })
    }

    pub fn set_override(&self, id: &str, enabled: bool) -> Result<()> {
        self.update(true, |state| {
            ensure!(
                state.selected.contains(id),
                "Select the setting before configuring an override"
            );
            if enabled {
                state.overrides.insert(id.to_owned());
            } else {
                state.overrides.remove(id);
            }
            Ok(())
        })
    }

    pub fn publish(&self, peer: &str) -> Result<Vec<u8>> {
        let _guard = self.lock.lock().unwrap();
        let mut state = self.load()?;
        self.encode_inner(&mut state, peer)
    }

    pub fn receive(&self, encrypted: &[u8], preview: bool) -> Result<String> {
        let _guard = self.lock.lock().unwrap();
        let mut state = self.load()?;
        let report = self.decode_inner(&mut state, encrypted, preview)?;
        Ok(serde_json::to_string(&report)?)
    }

    pub fn exchange(&self, directory: &Path, preview: bool) -> Result<String> {
        let _guard = self.lock.lock().unwrap();
        ensure!(directory.is_dir(), "Shared directory does not exist");
        let mut state = self.load()?;
        let suffix = format!("-to-{}-", state.identity);

        let mut incoming: Vec<(u64, String, PathBuf)> = Vec::new();
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("sync-") || !name.ends_with(".gpg") || !name.contains(&suffix) {
                continue;
            }
            let seq = name
                .trim_end_matches(".gpg")
                .rsplit('-')
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            incoming.push((seq, name.to_owned(), path));
        }
        incoming.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        const MAX_PACKET_BYTES: usize = 256 * 1024;
        let mut received_files = Vec::new();
        let mut reports = Vec::new();
        for (_, name, path) in incoming {
            let mut bytes = Vec::new();
            let Ok(file) = fs::File::open(&path) else {
                continue;
            };
            if file
                .take((MAX_PACKET_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .is_err()
                || bytes.len() > MAX_PACKET_BYTES
            {
                eprintln!("Skipping oversized or unreadable sync packet {name}");
                continue;
            }
            let mut working = state.clone();
            let report = match self.decode_inner(&mut working, &bytes, preview) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("Skipping corrupt or untrusted sync packet {name}: {e}");
                    continue;
                }
            };
            if !preview {
                state = working;
            }
            received_files.push(name);
            reports.push(report);
        }

        let mut published_files = Vec::new();
        if !preview {
            let peers: Vec<String> = state.peers.iter().cloned().collect();
            for peer in peers {
                let bytes = self.encode_inner(&mut state, &peer)?;
                let filename = format!("sync-{}-to-{peer}-{}.gpg", state.identity, state.sequence);
                let mut file = tempfile::NamedTempFile::new_in(directory)?;
                file.write_all(&bytes)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    file.as_file().set_permissions(fs::Permissions::from_mode(0o640))?;
                }
                file.as_file().sync_all()?;
                file.persist(directory.join(&filename))?;
                published_files.push(filename);
            }
        }

        Ok(serde_json::to_string(&ExchangeReport {
            status: if preview { "preview" } else { "exchanged" },
            received_files,
            published_files,
            reports,
        })?)
    }

    pub fn resolve(&self, id: &str, mode: &str, value_json: &str) -> Result<String> {
        let _guard = self.lock.lock().unwrap();
        let mut state = self.load()?;
        ensure!(
            state.pending.is_none() && state.active(id),
            "The setting is unavailable for resolution"
        );
        let live = self.observe()?;
        state.capture(&live)?;
        let variants = unique(state.settings.get(id).context("No synchronized setting")?);
        ensure!(variants.len() > 1, "The setting has no conflict");
        let value = if mode == "local" {
            live.get(id)
                .context("The local setting is unavailable")?
                .clone()
        } else {
            let value: Value = serde_json::from_str(value_json)?;
            ensure!(
                variants.contains(&&value),
                "The value is no longer among the conflicting revisions"
            );
            value
        };
        state.revise(id, value, true)?;
        let report = self.synchronize(&mut state, &live, false)?;
        Ok(serde_json::to_string(&report)?)
    }

    pub fn recover(&self, keep_local: bool) -> Result<String> {
        let _guard = self.lock.lock().unwrap();
        let mut state = self.load()?;
        let Some(pending) = state.pending.clone() else {
            return Ok(json!({"status":"nothing-pending"}).to_string());
        };
        let live = self.observe()?;
        if keep_local {
            for id in pending.after.keys() {
                let value = live.get(id).cloned().unwrap_or(Value::Null);
                state.revise(id, value.clone(), true)?;
                if value.is_null() {
                    state.observed.remove(id);
                } else {
                    state.observed.insert(id.clone(), value);
                }
            }
            state.pending = None;
            self.save(&state)?;
            Ok(json!({"status":"kept-local"}).to_string())
        } else {
            let changed = self.apply_pending(&mut state, &live)?;
            Ok(json!({"status":"recovered","changed":changed}).to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nyx_config::Layer;
    use std::process::Command;

    fn gpg_available() -> bool {
        Command::new("gpg")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn gen_key(gnupg_home: &Path, name: &str) -> String {
        let batch = format!(
            "%no-protection\nKey-Type: RSA\nKey-Length: 2048\nName-Real: {name}\nName-Email: {name}@nyxos.test\nExpire-Date: 0\n%commit\n"
        );
        let mut child = Command::new("gpg")
            .env("GNUPGHOME", gnupg_home)
            .args(["--batch", "--gen-key"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(batch.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());

        let out = Command::new("gpg")
            .env("GNUPGHOME", gnupg_home)
            .args(["--with-colons", "--list-secret-keys", &format!("{name}@nyxos.test")])
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let mut primary = false;
        for line in text.lines() {
            let mut fields = line.split(':');
            match fields.next() {
                Some("sec") => primary = true,
                Some("ssb") => primary = false,
                Some("fpr") if primary => return fields.nth(8).unwrap().to_string(),
                _ => {}
            }
        }
        panic!("missing fingerprint");
    }

    #[test]
    fn two_device_exchange_conflict_and_revoke_with_gpg() {
        if !gpg_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let gnupg = dir.path().join("gnupg");
        fs::create_dir_all(&gnupg).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&gnupg, fs::Permissions::from_mode(0o700)).unwrap();
        }
        // Serialize env mutation within this test.
        unsafe {
            std::env::set_var("GNUPGHOME", &gnupg);
        }

        let fp_a = gen_key(&gnupg, "device-a");
        let fp_b = gen_key(&gnupg, "device-b");

        let layers_a = Layers {
            defaults: dir.path().join("a/defaults"),
            system: dir.path().join("a/system"),
            user: dir.path().join("a/user"),
        };
        let layers_b = Layers {
            defaults: dir.path().join("b/defaults"),
            system: dir.path().join("b/system"),
            user: dir.path().join("b/user"),
        };
        let dev_a = SyncEngine::with_paths(
            dir.path().join("a/sync.json"),
            layers_a.clone(),
            Journal::at(dir.path().join("a/history.json")),
        );
        let dev_b = SyncEngine::with_paths(
            dir.path().join("b/sync.json"),
            layers_b.clone(),
            Journal::at(dir.path().join("b/history.json")),
        );

        dev_a.init(&fp_a).unwrap();
        dev_b.init(&fp_b).unwrap();
        dev_a.trust(&fp_b).unwrap();
        dev_b.trust(&fp_a).unwrap();

        let sel = vec!["appearance.theme".to_string(), "idle.lock".to_string()];
        dev_a.select(sel.clone()).unwrap();
        dev_b.select(sel).unwrap();

        layers_a
            .set(Layer::User, "appearance", "theme", toml::Value::String("nord".into()))
            .unwrap();
        layers_a
            .set(Layer::User, "idle", "lock", toml::Value::Integer(300))
            .unwrap();

        let shared = dir.path().join("shared");
        fs::create_dir_all(&shared).unwrap();

        // A publishes, B exchanges and receives A's settings.
        dev_a.exchange(&shared, false).unwrap();
        dev_b.exchange(&shared, false).unwrap();
        assert_eq!(
            layers_b.get("appearance", "theme").unwrap().unwrap().0.as_str(),
            Some("nord")
        );

        // Concurrent offline edits on A and B cause a conflict.
        layers_a
            .set(Layer::User, "appearance", "theme", toml::Value::String("dracula".into()))
            .unwrap();
        layers_b
            .set(Layer::User, "appearance", "theme", toml::Value::String("gruvbox".into()))
            .unwrap();

        dev_a.exchange(&shared, false).unwrap();
        let b_rep: Value = serde_json::from_str(&dev_b.exchange(&shared, false).unwrap()).unwrap();
        assert!(
            b_rep["reports"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["conflicts"].get("appearance.theme").is_some())
        );
        // Live value preserved on conflict.
        assert_eq!(
            layers_b.get("appearance", "theme").unwrap().unwrap().0.as_str(),
            Some("gruvbox")
        );

        // B resolves to dracula, A receives resolution.
        dev_b.resolve("appearance.theme", "value", r#""dracula""#).unwrap();
        assert_eq!(
            layers_b.get("appearance", "theme").unwrap().unwrap().0.as_str(),
            Some("dracula")
        );

        // Tampered packet is rejected.
        let mut packet = dev_a.publish(&fp_b).unwrap();
        let len = packet.len();
        packet[len / 2] ^= 0xff;
        assert!(dev_b.receive(&packet, false).is_err());

        // Revocation rejects subsequent packets from A.
        let valid_packet = dev_a.publish(&fp_b).unwrap();
        dev_b.revoke(&fp_a).unwrap();
        assert!(dev_b.receive(&valid_packet, false).is_err());
    }
}
