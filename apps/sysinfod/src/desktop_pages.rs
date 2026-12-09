//! Desktop settings page snapshots and CUPS test page runner.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeMap, env, fs, path::{Path, PathBuf}, process::Command};
use zbus::{Connection, Proxy, zvariant::OwnedValue};

pub fn in_path(bin: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    env::var_os("PATH").is_some_and(|path| {
        env::split_paths(&path).any(|dir| {
            fs::metadata(dir.join(bin))
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
    })
}

pub fn run_cmd(program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .with_context(|| format!("{program} is unavailable"))?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn local_users() -> Result<Value> {
    let uid = unsafe { libc::geteuid() };
    let passwd = fs::read_to_string("/etc/passwd")?;
    let users: Vec<_> = passwd
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split(':').collect();
            let [name, _, id, group, display, home, shell] = fields.as_slice() else {
                return None;
            };
            let id = id.parse::<u32>().ok()?;
            if id != uid
                && (!(1000..60000).contains(&id)
                    || shell.ends_with("nologin")
                    || shell.ends_with("false"))
            {
                return None;
            }
            let groups: Vec<_> = run_cmd("id", &["-Gn", name])
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            Some(json!({
                "name": name,
                "display": display.split(',').next().filter(|s| !s.is_empty()).unwrap_or(name),
                "home": home,
                "shell": shell,
                "group": group,
                "groups": groups,
                "administrator": groups.iter().any(|g| g == "wheel"),
                "current": id == uid,
            }))
        })
        .collect();
    Ok(json!({
        "users": users,
        "current": users.iter().find(|u| u["current"] == true),
    }))
}

fn printers() -> Value {
    let Ok(value) = run_cmd("lpstat", &["-r"]) else {
        return json!({ "running": false, "queues": [] });
    };
    if value.trim() != "scheduler is running" {
        return json!({ "running": false, "queues": [] });
    }
    let output = run_cmd("lpstat", &["-p"]).unwrap_or_default();
    let queues: Vec<_> = output
        .lines()
        .filter_map(|line| {
            let (name, state) = line.strip_prefix("printer ")?.split_once(' ')?;
            Some(json!({ "name": name, "enabled": !state.starts_with("disabled") }))
        })
        .collect();
    let default = run_cmd("lpstat", &["-d"]).ok().and_then(|out| {
        out.trim()
            .strip_prefix("system default destination: ")
            .map(str::to_owned)
    });
    json!({ "running": true, "queues": queues, "default": default })
}

pub fn devices() -> Result<Value> {
    let output = run_cmd(
        "lsblk",
        &[
            "--json",
            "--list",
            "--paths",
            "--output",
            "PATH,TYPE,SIZE,FSTYPE,LABEL,MOUNTPOINTS,RM,HOTPLUG",
        ],
    )?;
    let data: Value = serde_json::from_str(&output)?;
    let devices = data["blockdevices"]
        .as_array()
        .context("No block inventory")?;
    let records: Vec<_> = devices
        .iter()
        .filter(|entry| {
            entry["fstype"]
                .as_str()
                .is_some_and(|fs| !matches!(fs, "" | "swap" | "crypto_LUKS"))
                && matches!(entry["type"].as_str(), Some("disk" | "part" | "crypt"))
        })
        .map(|entry| {
            let points: Vec<_> = entry["mountpoints"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let removable = entry["rm"] == true || entry["hotplug"] == true;
            let user_mount =
                !points.is_empty() && points.iter().all(|p| p.starts_with("/run/media/"));
            json!({
                "id": entry["path"],
                "name": entry["label"],
                "size": entry["size"],
                "type": entry["fstype"],
                "mounted": !points.is_empty(),
                "manageable": (removable && points.is_empty()) || user_mount,
            })
        })
        .collect();
    Ok(json!(records))
}

pub fn shares() -> Vec<Value> {
    let Ok(output) = run_cmd(
        "findmnt",
        &[
            "--json",
            "--list",
            "--output",
            "TARGET,SOURCE,FSTYPE",
            "--types",
            "smb3,cifs,nfs,nfs4,fuse.sshfs",
        ],
    ) else {
        return Vec::new();
    };
    let Ok(data) = serde_json::from_str::<Value>(&output) else {
        return Vec::new();
    };
    data["filesystems"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|fs| {
            let target = fs["target"].as_str()?;
            let source = fs["source"].as_str()?;
            Some(json!({ "id": target, "name": source }))
        })
        .collect()
}

fn mounts() -> Result<Value> {
    let output = run_cmd(
        "findmnt",
        &[
            "--json",
            "--list",
            "--output",
            "TARGET,SOURCE,FSTYPE,SIZE,AVAIL",
            "--real",
        ],
    )?;
    let data: Value = serde_json::from_str(&output)?;
    Ok(json!({
        "mounts": data["filesystems"],
        "devices": devices().unwrap_or_else(|_| json!([])),
    }))
}

async fn sign_in() -> Value {
    let fingerprint = async {
        let system = Connection::system().await.ok()?;
        let manager = Proxy::new(
            &system,
            "net.reactivated.Fprint",
            "/net/reactivated/Fprint/Manager",
            "net.reactivated.Fprint.Manager",
        )
        .await
        .ok()?;
        let devices: Vec<zbus::zvariant::OwnedObjectPath> =
            manager.call("GetDevices", &()).await.ok()?;
        Some(!devices.is_empty())
    }
    .await
    .unwrap_or(false);
    let camera = (0..64).any(|id| Path::new(&format!("/dev/video{id}")).exists());
    let capabilities = ["login", "sudo", "nyx-lock-password"]
        .into_iter()
        .map(|service| (service, Path::new("/etc/pam.d").join(service).exists()))
        .collect::<BTreeMap<_, _>>();
    let locker_methods = fs::read_to_string("/etc/nyx-locker/config.toml")
        .ok()
        .and_then(|s| s.parse::<toml::Table>().ok())
        .and_then(|t| t.get("methods")?.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    json!({
        "fingerprint": fingerprint,
        "camera": camera,
        "pam": capabilities,
        "lockerMethods": locker_methods,
        "irlume": in_path("irlume"),
        "securityKey": in_path("pamu2fcfg"),
    })
}

fn scan_terminals() -> Vec<Value> {
    let mut dirs = Vec::new();
    if let Some(home) = env::var_os("XDG_DATA_HOME").map(PathBuf::from).or_else(|| {
        env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share"))
    }) {
        dirs.push(home.join("applications"));
    }
    let data_dirs = env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| "/run/current-system/sw/share:/usr/local/share:/usr/share".into());
    for dir in data_dirs.split(':').filter(|s| !s.is_empty()) {
        dirs.push(Path::new(dir).join("applications"));
    }
    let mut seen = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "desktop") {
                continue;
            }
            let Some(id) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
                continue;
            };
            if seen.contains_key(&id) {
                continue;
            }
            let Ok(content) = fs::read_to_string(&path) else {
                continue;
            };
            let mut in_entry = false;
            let mut name = None;
            let mut categories = String::new();
            let mut hidden = false;
            for line in content.lines() {
                let line = line.trim();
                if line.starts_with('[') {
                    in_entry = line == "[Desktop Entry]";
                    continue;
                }
                if !in_entry {
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    match k.trim() {
                        "Name" if name.is_none() => name = Some(v.trim().to_owned()),
                        "Categories" => categories = v.trim().to_owned(),
                        "NoDisplay" | "Hidden" if v.trim() == "true" => hidden = true,
                        _ => {}
                    }
                }
            }
            if !hidden && categories.split(';').any(|c| c == "TerminalEmulator") {
                seen.insert(
                    id.clone(),
                    json!({ "id": id, "label": name.unwrap_or_else(|| id.clone()) }),
                );
            }
        }
    }
    seen.into_values().collect()
}

fn themes() -> Value {
    let mut themes = Vec::new();
    if let Ok(output) = run_cmd("nyx-themed", &["list"])
        && let Ok(parsed) = serde_json::from_str::<Value>(&output)
    {
        return parsed;
    }
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .map(|p| p.join("nyx/theme/system.json"));
    if let Some(Ok(text)) = runtime.map(fs::read_to_string)
        && let Ok(val) = serde_json::from_str::<Value>(&text)
    {
        themes.push(val);
    }
    json!({ "themes": themes })
}

async fn vpn_profiles() -> Result<Value> {
    let bus = Connection::system().await?;
    let settings = Proxy::new(
        &bus,
        "org.freedesktop.NetworkManager",
        "/org/freedesktop/NetworkManager/Settings",
        "org.freedesktop.NetworkManager.Settings",
    )
    .await?;
    let paths: Vec<zbus::zvariant::OwnedObjectPath> = settings.call("ListConnections", &()).await?;
    let mut profiles = Vec::new();
    for path in paths.into_iter().take(128) {
        let proxy = Proxy::new(
            &bus,
            "org.freedesktop.NetworkManager",
            path,
            "org.freedesktop.NetworkManager.Settings.Connection",
        )
        .await?;
        if let Ok(props) = proxy
            .call::<_, _, BTreeMap<String, BTreeMap<String, OwnedValue>>>("GetSettings", &())
            .await
            && let Some(conn) = props.get("connection")
            && let Some(kind) = conn
                .get("type")
                .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
                .filter(|k| matches!(k.as_str(), "vpn" | "wireguard"))
            && let Some(name) = conn
                .get("id")
                .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
            && let Some(uuid) = conn
                .get("uuid")
                .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
        {
            profiles.push(json!({ "name": name, "kind": kind, "uuid": uuid }));
        }
    }
    Ok(json!({ "profiles": profiles }))
}

pub async fn snapshot(section: &str, bus: &Connection) -> Result<Value> {
    match section {
        "accounts" => tokio::task::spawn_blocking(local_users).await?,
        "apps" => Ok(tokio::task::spawn_blocking(|| {
            json!({ "flatpakAvailable": in_path("flatpak"), "terminals": scan_terminals() })
        })
        .await?),
        "vpn" => vpn_profiles().await,
        "theme" => Ok(tokio::task::spawn_blocking(themes).await?),
        "printers" => Ok(tokio::task::spawn_blocking(printers).await?),
        "mounts" => {
            let mut state = tokio::task::spawn_blocking(mounts).await??;
            let s = tokio::task::spawn_blocking(shares).await?;
            state["shares"] = json!(s);
            Ok(state)
        }
        "signin" => Ok(sign_in().await),
        "boot" => {
            let efi = Path::new("/sys/firmware/efi").is_dir();
            let hibernation = super::desktop_actions::login("status")
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let loader = tokio::task::spawn_blocking(super::desktop_actions::boot_product).await?;
            let systemd_boot = loader
                .as_ref()
                .is_some_and(|p| p.starts_with("systemd-boot"));
            Ok(json!({
                "efi": efi,
                "loader": loader,
                "hibernation": hibernation,
                "systemdBoot": systemd_boot,
            }))
        }
        "services" => Ok(super::production_services::all(bus).await),
        _ => anyhow::bail!("Unknown desktop settings section"),
    }
}

pub fn valid_printer_name(printer: &str) -> bool {
    !printer.is_empty()
        && printer.len() <= 127
        && printer
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

pub async fn test_page(printer: &str) -> Result<()> {
    ensure!(valid_printer_name(printer), "Invalid printer");
    let printer = printer.to_owned();
    tokio::task::spawn_blocking(move || {
        let data = printers();
        ensure!(
            data["queues"]
                .as_array()
                .is_some_and(|queues| queues.iter().any(|q| q["name"] == printer && q["enabled"] == true)),
            "Printer unavailable"
        );
        let page = [
            "/run/current-system/sw/share/cups/data/testprint",
            "/run/current-system/sw/share/cups/data/testprint.pdf",
            "/usr/share/cups/data/testprint",
            "/usr/share/cups/data/testprint.pdf",
        ]
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .context("The CUPS test page is missing")?;
        run_cmd("lp", &["-d", &printer, "--", page])?;
        Ok(())
    })
    .await?
}
