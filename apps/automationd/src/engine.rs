use crate::model::{
    Condition, FieldValue, HISTORY_LIMIT, Record, Snapshot, Step, WORKFLOW_LIMIT, Workflow,
    evaluate_conditions, update_latch, valid_id, validate_step, validate_workflow,
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;
use zbus::{Connection, Proxy, zvariant::Value};

const UPOWER: &str = "org.freedesktop.UPower";
const UPOWER_PATH: &str = "/org/freedesktop/UPower";
const DISPLAY_DEVICE: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
const UPOWER_DEVICE: &str = "org.freedesktop.UPower.Device";
const NM: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const PPD: &str = "net.hadess.PowerProfiles";
const PPD_PATH: &str = "/net/hadess/PowerProfiles";

fn atomic(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().context("Missing file parent")?;
    fs::create_dir_all(parent)?;
    let mut file = NamedTempFile::new_in(parent)?;
    file.write_all(data)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn read_or_default<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> Result<T> {
    match fs::read(path) {
        Ok(data) => Ok(serde_json::from_slice(&data)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error.into()),
    }
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn systemctl(args: &[&str]) -> Result<()> {
    let bin = std::env::var("NYX_SYSTEMCTL_BIN").unwrap_or_else(|_| "systemctl".into());
    let result = Command::new(bin)
        .arg("--user")
        .args(args)
        .output()
        .context("Could not run systemctl")?;
    ensure!(
        result.status.success(),
        "systemd could not {} the workflow timer: {}",
        args[0],
        String::from_utf8_lossy(&result.stderr).trim()
    );
    Ok(())
}

#[derive(Clone)]
pub struct AutomationEngine {
    config: PathBuf,
    history: PathBuf,
    units: PathBuf,
    control: Arc<Mutex<()>>,
    running: Arc<Mutex<HashSet<String>>>,
    latches: Arc<Mutex<HashSet<String>>>,
}

impl AutomationEngine {
    pub fn standard() -> Result<Self> {
        let home = PathBuf::from(std::env::var_os("HOME").context("HOME is unavailable")?);
        let config_root = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        let state_root = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".local/state"));
        Ok(Self {
            config: config_root.join("nyx/automation/workflows.json"),
            history: state_root.join("nyx/automation/history.json"),
            units: config_root.join("systemd/user"),
            control: Arc::default(),
            running: Arc::default(),
            latches: Arc::default(),
        })
    }

    pub fn workflows(&self) -> Result<BTreeMap<String, Workflow>> {
        read_or_default(&self.config)
    }

    pub fn history(&self) -> Result<Vec<Record>> {
        read_or_default(&self.history)
    }

    fn timer(&self, id: &str, workflow: Option<&Workflow>) -> Result<()> {
        let name = format!("nyx-automation-{id}.timer");
        let path = self.units.join(&name);
        if let Some(workflow) =
            workflow.filter(|workflow| workflow.enabled && workflow.trigger.kind == "calendar")
        {
            atomic(
                &path,
                format!(
                    "[Unit]\nDescription=NyxOS workflow {id}\n\n[Timer]\nOnCalendar={}\nAccuracySec=1s\nPersistent=true\nUnit=nyx-automation@{id}.service\n\n[Install]\nWantedBy=timers.target\n",
                    workflow.trigger.value
                )
                .as_bytes(),
            )?;
            systemctl(&["daemon-reload"])?;
            systemctl(&["enable", &name])?;
            systemctl(&["restart", &name])?;
        } else if path.exists() {
            let _ = systemctl(&["disable", "--now", &name]);
            remove_file(&path)?;
            systemctl(&["daemon-reload"])?;
        }
        Ok(())
    }

    pub fn put(&self, workflow: Workflow) -> Result<()> {
        validate_workflow(&workflow)?;
        self.edit(&workflow.id.clone(), Some(workflow))
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        self.edit(id, None)
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        ensure!(valid_id(id), "Invalid workflow ID");
        let _guard = self.control.lock().unwrap();
        let mut workflows = self.workflows()?;
        let mut workflow = workflows.remove(id).context("Unknown workflow")?;
        workflow.enabled = enabled;
        self.edit_locked(id, Some(workflow))
    }

    fn edit(&self, id: &str, workflow: Option<Workflow>) -> Result<()> {
        ensure!(valid_id(id), "Invalid workflow ID");
        let _guard = self.control.lock().unwrap();
        self.edit_locked(id, workflow)
    }

    fn edit_locked(&self, id: &str, workflow: Option<Workflow>) -> Result<()> {
        let mut workflows = self.workflows()?;
        let before = workflows.remove(id);
        match workflow {
            Some(workflow) => {
                ensure!(workflows.len() < WORKFLOW_LIMIT, "Workflow limit reached");
                workflows.insert(id.into(), workflow);
            }
            None => ensure!(before.is_some(), "Unknown workflow"),
        }
        let previous_data = fs::read(&self.config).ok();
        atomic(&self.config, &serde_json::to_vec_pretty(&workflows)?)?;
        if let Err(error) = self.timer(id, workflows.get(id)) {
            let restore = match previous_data {
                Some(data) => atomic(&self.config, &data),
                None => remove_file(&self.config),
            };
            let timer = self.timer(id, before.as_ref());
            restore.context("Could not restore workflow definitions after a timer error")?;
            timer.context("Could not restore the previous timer after a timer error")?;
            return Err(error);
        }
        self.latches.lock().unwrap().remove(id);
        Ok(())
    }

    fn record(&self, record: &Record) -> Result<()> {
        let _guard = self.control.lock().unwrap();
        let mut records: Vec<Record> = read_or_default(&self.history)?;
        records.push(record.clone());
        let start = records.len().saturating_sub(HISTORY_LIMIT);
        atomic(&self.history, &serde_json::to_vec(&records[start..])?)
    }

    pub async fn execute(&self, workflow: &Workflow, trigger: &str, system: &Connection) -> Result<Record> {
        {
            let _guard = self.control.lock().unwrap();
            ensure!(
                self.workflows()?.get(&workflow.id) == Some(workflow) && workflow.enabled,
                "Workflow changed or was disabled before execution"
            );
        }
        if !self.running.lock().unwrap().insert(workflow.id.clone()) {
            bail!("Workflow is already running");
        }
        struct RunningGuard {
            set: Arc<Mutex<HashSet<String>>>,
            id: String,
        }
        impl Drop for RunningGuard {
            fn drop(&mut self) {
                self.set.lock().unwrap().remove(&self.id);
            }
        }
        let _running_guard = RunningGuard {
            set: Arc::clone(&self.running),
            id: workflow.id.clone(),
        };
        let mut record = Record {
            id: workflow.id.clone(),
            trigger: trigger.into(),
            timestamp: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            status: "completed".into(),
            completed_steps: 0,
            message: String::new(),
        };

        let outcome = async {
            if !workflow.conditions.is_empty() {
                let topics: HashSet<&str> = workflow
                    .conditions
                    .iter()
                    .map(|c| c.topic.as_str())
                    .collect();
                let snap = read_snapshot(system, &topics).await;
                if !evaluate_conditions(&snap, &workflow.conditions)? {
                    record.status = "skipped".into();
                    return Ok(());
                }
            }
            for step in &workflow.steps {
                run_step(step, system).await?;
                record.completed_steps += 1;
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;

        drop(_running_guard);
        if let Err(error) = outcome {
            record.status = "failed".into();
            record.message = error.to_string();
        }
        self.record(&record)?;
        Ok(record)
    }

    pub async fn run_manual_or_calendar(&self, id: &str, trigger: &str, system: &Connection) -> Result<Record> {
        ensure!(
            matches!(trigger, "manual" | "calendar"),
            "Trigger must be manual or calendar"
        );
        let workflow = self.workflows()?.remove(id).context("Unknown workflow")?;
        ensure!(workflow.enabled, "Workflow is disabled");
        ensure!(
            trigger != "calendar" || workflow.trigger.kind == "calendar",
            "Workflow has no calendar trigger"
        );
        self.execute(&workflow, trigger, system).await
    }

    pub async fn watch_system_triggers(self, system: Connection) {
        let upower = Proxy::new(&system, UPOWER, UPOWER_PATH, UPOWER).await.ok();
        let display = Proxy::new(&system, UPOWER, DISPLAY_DEVICE, UPOWER_DEVICE)
            .await
            .ok();
        let nm = Proxy::new(&system, NM, NM_PATH, NM).await.ok();
        let ppd = Proxy::new(&system, PPD, PPD_PATH, PPD).await.ok();

        let mut streams: Vec<std::pin::Pin<Box<dyn futures_util::Stream<Item = &'static str> + Send>>> =
            Vec::new();
        if let Some(ref p) = upower {
            let s1 = p.receive_property_changed::<bool>("OnBattery").await.map(|_| "battery");
            let s2 = p.receive_property_changed::<bool>("LidIsClosed").await.map(|_| "battery");
            streams.push(Box::pin(s1));
            streams.push(Box::pin(s2));
        }
        if let Some(ref p) = display {
            let s = p.receive_property_changed::<f64>("Percentage").await.map(|_| "battery");
            streams.push(Box::pin(s));
        }
        if let Some(ref p) = nm {
            let s1 = p.receive_property_changed::<u32>("Connectivity").await.map(|_| "network");
            let s2 = p.receive_property_changed::<bool>("WirelessEnabled").await.map(|_| "network");
            streams.push(Box::pin(s1));
            streams.push(Box::pin(s2));
        }
        if let Some(ref p) = ppd {
            let s = p.receive_property_changed::<String>("ActiveProfile").await.map(|_| "power");
            streams.push(Box::pin(s));
        }
        if streams.is_empty() {
            return;
        }
        let mut combined = futures_util::stream::select_all(streams);

        while let Some(topic) = combined.next().await {
            let Ok(workflows) = self.workflows() else {
                continue;
            };
            let matching: Vec<Workflow> = workflows
                .into_values()
                .filter(|w| w.enabled && w.trigger.kind == "system" && w.trigger.value == topic)
                .collect();
            if matching.is_empty() {
                continue;
            }
            let mut topics = HashSet::from([topic]);
            for w in &matching {
                for cond in &w.conditions {
                    topics.insert(cond.topic.as_str());
                }
            }
            let snap = read_snapshot(&system, &topics).await;
            for workflow in matching {
                let Ok(matched) = evaluate_conditions(&snap, &workflow.conditions) else {
                    continue;
                };
                let should_fire = {
                    let mut latches = self.latches.lock().unwrap();
                    update_latch(&mut latches, &workflow.id, matched)
                };
                if should_fire && let Err(e) = self.execute(&workflow, "system", &system).await {
                    eprintln!("Automation workflow {}: {e}", workflow.id);
                }
            }
        }
    }
}

async fn read_snapshot(system: &Connection, topics: &HashSet<&str>) -> Snapshot {
    let mut snap = Snapshot::new();
    if topics.contains("battery") {
        let mut bat = HashMap::new();
        if let Ok(upower) = Proxy::new(system, UPOWER, UPOWER_PATH, UPOWER).await {
            if let Ok(v) = upower.get_property::<bool>("OnBattery").await {
                bat.insert("onBattery".into(), FieldValue::Bool(v));
            }
            if let Ok(v) = upower.get_property::<bool>("LidIsClosed").await {
                bat.insert("lidClosed".into(), FieldValue::Bool(v));
            }
        }
        if let Ok(display) = Proxy::new(system, UPOWER, DISPLAY_DEVICE, UPOWER_DEVICE).await {
            if let Ok(v) = display.get_property::<bool>("IsPresent").await {
                bat.insert("present".into(), FieldValue::Bool(v));
            }
            if let Ok(v) = display.get_property::<f64>("Percentage").await {
                bat.insert("percent".into(), FieldValue::Number(v));
            }
        }
        snap.insert("battery".into(), bat);
    }
    if topics.contains("network") {
        let mut net = HashMap::new();
        if let Ok(nm) = Proxy::new(system, NM, NM_PATH, NM).await {
            if let Ok(v) = nm.get_property::<bool>("NetworkingEnabled").await {
                net.insert("enabled".into(), FieldValue::Bool(v));
            }
            if let Ok(v) = nm.get_property::<bool>("WirelessEnabled").await {
                net.insert("wifiEnabled".into(), FieldValue::Bool(v));
            }
            if let Ok(v) = nm.get_property::<u32>("Connectivity").await {
                net.insert("connectivity".into(), FieldValue::Number(f64::from(v)));
            }
            if let Ok(v) = nm.get_property::<String>("PrimaryConnectionType").await {
                net.insert("primaryType".into(), FieldValue::String(v));
            }
        }
        snap.insert("network".into(), net);
    }
    if topics.contains("power") {
        let mut pwr = HashMap::new();
        if let Ok(ppd) = Proxy::new(system, PPD, PPD_PATH, PPD).await
            && let Ok(v) = ppd.get_property::<String>("ActiveProfile").await
        {
            pwr.insert("profile".into(), FieldValue::String(v));
        }
        snap.insert("power".into(), pwr);
    }
    snap
}

async fn run_step(step: &Step, system: &Connection) -> Result<()> {
    validate_step(step)?;
    if step.action == "power.set-profile" {
        let profile = step.parameters.get("profile").context("Missing profile")?;
        let props = Proxy::new(system, PPD, PPD_PATH, "org.freedesktop.DBus.Properties").await?;
        props
            .call::<_, _, ()>("Set", &(PPD, "ActiveProfile", Value::from(profile.as_str())))
            .await
            .context("Could not set power profile")?;
        return Ok(());
    }

    let shellctl = std::env::var("NYX_SHELLCTL_BIN").unwrap_or_else(|_| "nyx-shellctl".into());
    let mut cmd = tokio::process::Command::new(&shellctl);
    cmd.arg("invoke").arg(&step.action);
    if !step.parameters.is_empty() {
        let mut args = serde_json::Map::new();
        for (k, v) in &step.parameters {
            if k == "workspace" {
                args.insert(k.clone(), serde_json::json!(v.parse::<i64>()?));
            } else {
                args.insert(k.clone(), serde_json::json!(v));
            }
        }
        cmd.arg(serde_json::Value::Object(args).to_string());
    }
    let output = cmd
        .stdin(Stdio::null())
        .output()
        .await
        .with_context(|| format!("Could not run {shellctl}"))?;
    ensure!(
        output.status.success(),
        "{} failed: {}",
        step.action,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

// Keep unused import check clean when Condition is referenced in tests/re-exports.
#[allow(dead_code)]
fn _condition_ref(_: &Condition) {}
