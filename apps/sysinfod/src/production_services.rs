//! Live status probes for NyxOS production services.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    process::Command,
    time::Duration,
};
use zbus::{Connection, Proxy};

const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REPLY: u64 = 1 << 20;

struct LocalService(BufReader<UnixStream>);

impl LocalService {
    fn connect(relative: &str) -> Result<Self> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").context("Missing session runtime")?;
        let stream = UnixStream::connect(PathBuf::from(runtime).join(relative))?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        Ok(Self(BufReader::new(stream)))
    }

    fn send(&mut self, request: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&request)?;
        bytes.push(b'\n');
        self.0.get_mut().write_all(&bytes)?;
        Ok(())
    }

    fn receive(&mut self) -> Result<Value> {
        let mut line = Vec::new();
        (&mut self.0).take(MAX_REPLY).read_until(b'\n', &mut line)?;
        ensure!(line.last() == Some(&b'\n'), "Incomplete service response");
        Ok(serde_json::from_slice(&line)?)
    }
}

fn in_path(bin: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| {
            std::fs::metadata(dir.join(bin))
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
    })
}

fn unit_active(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["--user", "show", unit, "-p", "ActiveState", "--value"])
        .env("LC_ALL", "C")
        .output()
        .ok()
        .is_some_and(|o| matches!(String::from_utf8_lossy(&o.stdout).trim(), "active" | "activating"))
}

fn ai() -> Result<Value> {
    let mut service = LocalService::connect("nyx-ai/ai.sock")?;
    service.send(json!({"hello": {"api_version": 1, "client": "nyx-sysinfod"}}))?;
    ensure!(
        service.receive()?["hello"]["api_version"] == 1,
        "Unsupported AI Core protocol"
    );
    service.send(json!({"request": {"id": 1, "op": {"type": "worker_status"}}}))?;
    service.send(json!({"request": {"id": 2, "op": {"type": "list_models"}}}))?;
    service.send(json!({"request": {"id": 3, "op": {"type": "service_settings"}}}))?;
    service.send(json!({"request": {"id": 4, "op": {"type": "downloads"}}}))?;
    let mut downloads = None;
    let mut settings = None;
    let mut worker = None;
    let mut models = None;
    for _ in 0..8 {
        let reply = service.receive()?;
        ensure!(reply.get("error").is_none(), "AI Core request failed");
        let result = &reply["result"];
        match result["id"].as_u64() {
            Some(1) => worker = result["result"]["state"].as_str().map(str::to_owned),
            Some(2) => {
                models = result["result"]["models"].as_array().map(|models| {
                    models
                        .iter()
                        .map(|m| json!({"id": m["id"], "name": m["name"], "state": m["state"]}))
                        .collect::<Vec<_>>()
                });
            }
            Some(3) => {
                let values = &result["result"];
                settings = Some(json!({
                    "maxLoaded": values["max_loaded"],
                    "idle": values["idle_unload_seconds"],
                    "batterySaver": values["battery_saver"],
                    "updates": values["model_updates"],
                    "defaults": values["defaults"],
                }));
            }
            Some(4) => downloads = result["result"]["downloads"].as_array().cloned(),
            _ => (),
        }
        if let (Some(worker), Some(models), Some(settings), Some(downloads)) =
            (&worker, &models, &settings, &downloads)
        {
            return Ok(json!({
                "available": true,
                "worker": worker,
                "models": models,
                "settings": settings,
                "downloads": downloads,
            }));
        }
    }
    anyhow::bail!("Incomplete AI Core status")
}

pub fn download(action: &str, model: &str) -> Result<()> {
    let valid = |part: &str| {
        !part.is_empty()
            && part.len() <= 128
            && !part.starts_with(['.', '-'])
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    };
    let (repo, quant) = model
        .rsplit_once(':')
        .context("Enter a model as owner/repository:quantization")?;
    let (owner, name) = repo
        .split_once('/')
        .context("Enter a model as owner/repository:quantization")?;
    ensure!(
        valid(owner) && valid(name) && valid(quant),
        "Invalid model identifier"
    );
    let mut service = LocalService::connect("nyx-ai/ai.sock")?;
    service.send(json!({"hello": {"api_version": 1, "client": "nyx-sysinfod"}}))?;
    ensure!(
        service.receive()?["hello"]["api_version"] == 1,
        "Unsupported AI Core protocol"
    );
    let operation = if action == "ai-download" {
        "download_model"
    } else {
        "cancel_download"
    };
    service.send(json!({"request": {"id": 1, "op": {"type": operation, "model": model}}}))?;
    let reply = service.receive()?;
    if let Some(error) = reply.get("error") {
        anyhow::bail!(
            "{}",
            error["error"]["message"]
                .as_str()
                .unwrap_or("Model download request failed")
        );
    }
    ensure!(
        reply.get("event").is_some() || reply.get("result").is_some(),
        "AI Core returned no status"
    );
    Ok(())
}

fn agents() -> Result<Value> {
    let mut service = LocalService::connect("nyx-agents/agents.sock")?;
    service.send(json!({"id": 1, "method": "hello", "params": {"client": "nyx-sysinfod", "version": 1}}))?;
    ensure!(
        service.receive()?["result"]["version"] == 1,
        "Unsupported Agents protocol"
    );
    service.send(json!({"id": 2, "method": "harnesses.list", "params": {"refresh": false}}))?;
    let response = service.receive()?;
    let harnesses = response["result"]
        .as_array()
        .context("Agent discovery failed")?;
    let home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    let settings = home
        .and_then(|h| std::fs::read_to_string(h.join("nyx-agents/config.toml")).ok())
        .and_then(|text| text.parse::<toml::Table>().ok())
        .unwrap_or_default();
    let default = settings
        .get("sessions")
        .and_then(|s| s.get("default_harness"))
        .and_then(toml::Value::as_str);
    let notifications = settings
        .get("notifications")
        .and_then(|s| s.get("enabled"))
        .and_then(toml::Value::as_bool);
    let quotas: Vec<_> = settings
        .get("usage")
        .and_then(|t| t.get("quotas"))
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .collect();
    Ok(json!({
        "available": true,
        "default": default,
        "notifications": notifications,
        "quotas": quotas,
        "agents": harnesses.iter().map(|h| json!({
            "id": h["id"],
            "name": h["name"],
            "installed": h["path"].is_string(),
            "version": h["version"],
            "auth": h["auth"],
        })).collect::<Vec<_>>(),
    }))
}

fn assistant() -> Result<Value> {
    let installed = in_path("nyx-assistantd") || in_path("nyx-assistant");
    let running = unit_active("nyx-assistantd.service");
    let wake_word = installed
        .then(|| {
            Command::new("nyx-assistant")
                .args(["config", "get", "wake_word.enabled", "--json"])
                .env("LC_ALL", "C")
                .output()
                .ok()
                .and_then(|o| serde_json::from_slice::<bool>(&o.stdout).ok())
        })
        .flatten();
    Ok(json!({
        "installed": installed,
        "running": running,
        "wakeWord": wake_word,
    }))
}

pub async fn online(connection: &Connection) -> Result<Value> {
    for (bus_name, path, iface) in [
        (
            "io.github.design_nexus.nyx.Accounts.Preview",
            "/io/github/design_nexus/nyx/Accounts",
            "io.github.design_nexus.nyx.Accounts1",
        ),
        (
            "io.github.design_nexus.nyx.Accounts1",
            "/io/github/design_nexus/nyx/Accounts1",
            "io.github.design_nexus.nyx.Accounts1",
        ),
    ] {
        if let Ok(service) = Proxy::new(connection, bus_name, path, iface).await
            && let Ok(accounts) = service.call::<_, _, String>("ListAccounts", &()).await
            && let Ok(parsed) = serde_json::from_str::<Vec<Value>>(&accounts)
        {
            return Ok(json!({ "available": true, "accounts": parsed }));
        }
    }
    Ok(json!({ "available": false, "accounts": [] }))
}

pub async fn all(connection: &Connection) -> Value {
    let accounts = online(connection)
        .await
        .unwrap_or_else(|_| json!({ "available": false, "accounts": [] }));
    let (core, agents_res, assistant_res) = tokio::task::spawn_blocking(|| {
        (
            ai().unwrap_or_else(|e| json!({ "available": false, "error": e.to_string() })),
            agents().unwrap_or_else(|e| json!({ "available": false, "error": e.to_string() })),
            assistant().unwrap_or_else(|e| json!({ "installed": false, "error": e.to_string() })),
        )
    })
    .await
    .unwrap_or_else(|_| (json!({}), json!({}), json!({})));

    json!({
        "accounts": accounts,
        "ai": core,
        "agents": agents_res,
        "assistant": assistant_res,
        "backup": { "installed": in_path("nyx-backup"), "active": unit_active("nyx-backupd.service") },
        "share": { "installed": in_path("nyx-share"), "active": unit_active("nyx-shared.service") },
        "themed": { "installed": in_path("nyx-themed"), "active": unit_active("nyx-themed.service") },
    })
}

pub async fn snapshot(section: &str) -> Result<Value> {
    let section = section.to_owned();
    let res = tokio::task::spawn_blocking(move || match section.as_str() {
        "core" => ai(),
        "agents" => agents(),
        "assistant" => assistant(),
        _ => anyhow::bail!("Unknown service"),
    })
    .await??;
    Ok(res)
}
