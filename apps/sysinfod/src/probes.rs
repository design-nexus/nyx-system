//! Asynchronous command and IPC probes (Hyprland, pactl, journalctl, nyx-update).

use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};
use std::{env, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    process::Command,
};

const MAX_PROBE_BYTES: usize = 4 * 1024 * 1024;

async fn command_output(program: &str, args: &[&str]) -> Result<Vec<u8>> {
    let mut child = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Could not start {program}"))?;

    let stdout = child.stdout.take().context("Missing stdout pipe")?;
    let result = tokio::time::timeout(Duration::from_secs(4), async {
        let mut buf = Vec::new();
        stdout
            .take((MAX_PROBE_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .await?;
        ensure!(
            buf.len() <= MAX_PROBE_BYTES,
            "{program} output exceeded 4 MiB"
        );
        let status = child.wait().await?;
        Ok::<_, anyhow::Error>((status, buf))
    })
    .await;

    match result {
        Ok(Ok((status, buf))) => {
            ensure!(status.success(), "{program} exited with {status}");
            Ok(buf)
        }
        Ok(Err(e)) => Err(e),
        Err(_) => {
            let _ = child.kill().await;
            anyhow::bail!("{program} timed out");
        }
    }
}

pub async fn hypr_query(cmd: &str) -> Result<Value> {
    let runtime = env::var_os("XDG_RUNTIME_DIR").context("Missing XDG_RUNTIME_DIR")?;
    let sig = env::var_os("HYPRLAND_INSTANCE_SIGNATURE")
        .context("Missing HYPRLAND_INSTANCE_SIGNATURE")?;
    let sock_path = PathBuf::from(runtime)
        .join("hypr")
        .join(sig)
        .join(".socket.sock");
    let buf = tokio::time::timeout(Duration::from_secs(4), async {
        let mut stream = UnixStream::connect(&sock_path)
            .await
            .with_context(|| format!("Failed to connect to {}", sock_path.display()))?;
        stream.write_all(cmd.as_bytes()).await?;
        let mut buf = Vec::new();
        stream
            .take((MAX_PROBE_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .await?;
        ensure!(
            buf.len() <= MAX_PROBE_BYTES,
            "Hyprland IPC reply exceeded 4 MiB"
        );
        Ok::<_, anyhow::Error>(buf)
    })
    .await
    .context("Hyprland IPC timed out")??;
    Ok(serde_json::from_slice(&buf)?)
}

pub async fn hyprland_version() -> Option<String> {
    let val = hypr_query("j/version").await.ok()?;
    val["version"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub async fn displays() -> Result<Map<String, Value>> {
    let raw = hypr_query("j/monitors all").await?;
    let mut monitors = Vec::new();
    for screen in raw
        .as_array()
        .context("Hyprland did not return monitor data")?
    {
        let Some(name) = screen["name"].as_str() else {
            continue;
        };
        if name.starts_with("HEADLESS-") {
            continue;
        }
        let mut item = Map::new();
        item.insert("name".into(), json!(name));
        for (key, dst) in [
            ("width", "width"),
            ("height", "height"),
            ("transform", "transform"),
        ] {
            if let Some(v) = screen[key].as_u64() {
                item.insert(dst.into(), json!(v));
            }
        }
        for (key, dst) in [("refreshRate", "refreshHz"), ("scale", "scale")] {
            if let Some(v) = screen[key].as_f64() {
                item.insert(dst.into(), json!(v));
            }
        }
        item.insert(
            "enabled".into(),
            json!(screen["disabled"].as_bool() != Some(true)),
        );
        item.insert(
            "focused".into(),
            json!(screen["focused"].as_bool() == Some(true)),
        );
        item.insert(
            "internal".into(),
            json!(["eDP-", "LVDS-", "DSI-"].iter().any(|p| name.starts_with(p))),
        );
        monitors.push(Value::Object(item));
    }
    let mut out = Map::new();
    out.insert("monitors".into(), Value::Array(monitors));
    Ok(out)
}

async fn audio_devices(kind: &str) -> Result<Vec<Value>> {
    let bytes = command_output("pactl", &["--format=json", "list", kind]).await?;
    let devices: Vec<Value> = serde_json::from_slice(&bytes)?;
    Ok(devices
        .into_iter()
        .filter_map(|raw| {
            let name = raw["name"].as_str()?;
            if name.ends_with(".monitor") {
                return None;
            }
            let mut device = Map::new();
            device.insert("name".into(), json!(name));
            device.insert(
                "description".into(),
                json!(raw["description"].as_str().unwrap_or(name)),
            );
            if let Some(muted) = raw["mute"].as_bool() {
                device.insert("muted".into(), json!(muted));
            }
            if let Some(state) = raw["state"].as_str() {
                device.insert("state".into(), json!(state));
            }
            if let Some(channels) = raw["volume"].as_object() {
                let pcts: Vec<f64> = channels
                    .values()
                    .filter_map(|ch| {
                        ch["value_percent"]
                            .as_str()?
                            .strip_suffix('%')?
                            .trim()
                            .parse()
                            .ok()
                    })
                    .collect();
                if !pcts.is_empty() {
                    device.insert(
                        "volumePercent".into(),
                        json!(pcts.iter().sum::<f64>() / pcts.len() as f64),
                    );
                }
            }
            Some(Value::Object(device))
        })
        .collect())
}

pub async fn audio() -> Result<Map<String, Value>> {
    let (outputs, inputs, info) = futures_util::future::join3(
        audio_devices("sinks"),
        audio_devices("sources"),
        command_output("pactl", &["--format=json", "info"]),
    )
    .await;
    let mut values = Map::new();
    values.insert("outputs".into(), Value::Array(outputs?));
    values.insert("inputs".into(), Value::Array(inputs?));
    if let Ok(bytes) = info
        && let Ok(info) = serde_json::from_slice::<Value>(&bytes)
    {
        for (key, dst) in [
            ("default_sink_name", "defaultOutput"),
            ("default_source_name", "defaultInput"),
        ] {
            if let Some(v) = info[key].as_str() {
                values.insert(dst.into(), json!(v));
            }
        }
    }
    Ok(values)
}

pub fn valid_unit_filter(unit: &str) -> bool {
    unit.len() <= 128
        && unit
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-@".contains(&byte))
}

pub async fn journal(unit: &str, crashes: bool, lines: u32) -> Result<Map<String, Value>> {
    ensure!(valid_unit_filter(unit), "Invalid unit name");
    let lines = lines.clamp(1, 200);
    let lines_arg = format!("--lines={lines}");
    let mut args = vec![
        "--no-pager",
        "--quiet",
        "--boot",
        &lines_arg,
        "--output=json",
        "--output-fields=PRIORITY,__REALTIME_TIMESTAMP,_SYSTEMD_UNIT,_SYSTEMD_USER_UNIT,COREDUMP_COMM,COREDUMP_SIGNAL,MESSAGE_ID,MESSAGE",
    ];
    if crashes {
        args.push("MESSAGE_ID=fc2e22bc6ee647b6b90729ab34a250b1");
    } else {
        args.push("--priority=warning");
    }
    let unit_filter = format!("--unit={unit}");
    if !unit.is_empty() {
        args.push(&unit_filter);
    }
    let bytes = command_output("journalctl", &args).await?;
    let entries: Vec<Value> = bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .map(|entry| {
            let mut record = Map::new();
            for (key, dst) in [
                ("_SYSTEMD_UNIT", "unit"),
                ("_SYSTEMD_USER_UNIT", "userUnit"),
                ("COREDUMP_COMM", "process"),
                ("MESSAGE_ID", "messageId"),
                ("MESSAGE", "message"),
            ] {
                if let Some(v) = entry[key].as_str() {
                    record.insert(dst.into(), json!(v));
                }
            }
            for (key, dst) in [
                ("PRIORITY", "priority"),
                ("__REALTIME_TIMESTAMP", "timestampUsec"),
                ("COREDUMP_SIGNAL", "signal"),
            ] {
                if let Some(v) = entry[key].as_str().and_then(|v| v.parse::<u64>().ok()) {
                    record.insert(dst.into(), json!(v));
                }
            }
            Value::Object(record)
        })
        .collect();
    let mut out = Map::new();
    out.insert("entries".into(), Value::Array(entries));
    Ok(out)
}

pub async fn updates() -> Result<Map<String, Value>> {
    if let Some(checked) = nyx_update::cache::load() {
        let mut out = Map::new();
        out.insert("checkedAt".into(), json!(checked.time));
        out.insert("status".into(), serde_json::to_value(&checked.status)?);
        out.insert("targets".into(), serde_json::to_value(&checked.targets)?);
        out.insert("firmware".into(), serde_json::to_value(&checked.firmware)?);
        return Ok(out);
    }
    if let Ok(bytes) = command_output("nyx-system", &["update", "status", "--json"]).await
        && let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes)
    {
        return Ok(map);
    }
    let mut out = Map::new();
    out.insert("available".into(), json!(false));
    out.insert("targets".into(), json!([]));
    Ok(out)
}
