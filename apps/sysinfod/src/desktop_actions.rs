//! Validated desktop settings actions (VPN, CUPS, mounts, boot, AI, agents).

use super::desktop_pages::{devices, in_path, run_cmd};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::path::Path;
use zbus::{Connection, Proxy, proxy::MethodFlags, zvariant::OwnedObjectPath};

fn token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 127
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

fn text(value: &str, limit: usize) -> bool {
    !value.trim().is_empty() && value.len() <= limit && !value.chars().any(char::is_control)
}

pub fn validate_ipp_uri(uri: &str) -> Result<()> {
    let trimmed = uri.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= 500 && !trimmed.chars().any(char::is_control),
        "Invalid printer URI"
    );
    let rest = trimmed
        .strip_prefix("ipp://")
        .or_else(|| trimmed.strip_prefix("ipps://"))
        .context("Enter an IPP or IPPS printer address")?;
    ensure!(
        !rest.is_empty() && !rest.contains('@') && !rest.contains('?') && !rest.contains('#'),
        "Enter an IPP or IPPS printer address without credentials"
    );
    let host = rest.split('/').next().unwrap_or("");
    ensure!(!host.is_empty() && !host.starts_with(':'), "Missing printer host");
    Ok(())
}

pub fn boot_product() -> Option<String> {
    let output = std::process::Command::new("bootctl")
        .args(["--no-pager", "status"])
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    let status = String::from_utf8(output.stdout).ok()?;
    let (_, current) = status.split_once("Current Boot Loader:")?;
    current
        .lines()
        .find_map(|line| line.trim().strip_prefix("Product: ").map(str::to_owned))
}

pub async fn accounts_action(action: &str, args: &[String]) -> Result<()> {
    let bus = Connection::system().await?;
    let service = "org.freedesktop.Accounts";
    let manager = Proxy::new(&bus, service, "/org/freedesktop/Accounts", service).await?;
    match (action, args) {
        ("user-create", [name, display]) => {
            ensure!(
                token(name) && name.len() <= 32 && text(display, 128),
                "Invalid user details"
            );
            manager
                .call_with_flags::<_, _, OwnedObjectPath>(
                    "CreateUser",
                    MethodFlags::AllowInteractiveAuth.into(),
                    &(name, display, 0i32),
                )
                .await?;
        }
        ("user-picture", [image]) => {
            ensure!(
                Path::new(image).is_absolute() && Path::new(image).is_file(),
                "Choose a local image"
            );
            let uid = unsafe { libc::geteuid() } as i64;
            let path: OwnedObjectPath = manager.call("FindUserById", &(uid,)).await?;
            let user = Proxy::new(&bus, service, path, "org.freedesktop.Accounts.User").await?;
            user.call_with_flags::<_, _, ()>(
                "SetIconFile",
                MethodFlags::AllowInteractiveAuth.into(),
                &(image,),
            )
            .await?;
        }
        _ => anyhow::bail!("Invalid account action"),
    }
    Ok(())
}

pub async fn login(action: &str) -> Result<Value> {
    let bus = Connection::system().await?;
    let service = "org.freedesktop.login1";
    let manager = Proxy::new(
        &bus,
        service,
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await?;
    match action {
        "hibernate" => {
            let available: String = manager.call("CanHibernate", &()).await?;
            ensure!(
                matches!(available.as_str(), "yes" | "challenge"),
                "Hibernation is unavailable"
            );
            manager.call::<_, _, ()>("Hibernate", &(true,)).await?;
            Ok(Value::Null)
        }
        "status" => {
            let available: String = manager.call("CanHibernate", &()).await?;
            Ok(json!(matches!(available.as_str(), "yes" | "challenge")))
        }
        _ => anyhow::bail!("Invalid power action"),
    }
}

fn file_type(path: &str, suffix: &str) -> bool {
    let path = Path::new(path);
    path.is_absolute()
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(suffix))
        && path.is_file()
}

fn block_device(id: &str, mounted: bool) -> Result<()> {
    let devs = devices()?;
    ensure!(
        devs.as_array().is_some_and(|devs| devs
            .iter()
            .any(|dev| dev["id"] == id && dev["manageable"] == true && dev["mounted"] == mounted)),
        "The selected filesystem is unavailable for this action"
    );
    Ok(())
}

fn ensure_vpn(uuid: &str) -> Result<()> {
    ensure!(
        !uuid.is_empty()
            && uuid.len() <= 64
            && !uuid.starts_with('-')
            && uuid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'),
        "Invalid VPN connection UUID"
    );
    let profile = run_cmd(
        "nmcli",
        &["-g", "connection.type", "connection", "show", "uuid", uuid],
    )?;
    ensure!(
        matches!(profile.trim(), "wireguard" | "vpn"),
        "The profile is not a VPN"
    );
    Ok(())
}

pub fn run(action: &str, args: &[String]) -> Result<()> {
    match (action, args) {
        ("vpn-import", [path]) => {
            let kind = if file_type(path, "ovpn") {
                "openvpn"
            } else {
                ensure!(
                    file_type(path, "conf"),
                    "Choose an OpenVPN or WireGuard profile"
                );
                "wireguard"
            };
            run_cmd(
                "nmcli",
                &[
                    "--wait",
                    "30",
                    "connection",
                    "import",
                    "type",
                    kind,
                    "file",
                    path,
                ],
            )?;
        }
        ("vpn-up", [uuid]) => {
            ensure_vpn(uuid)?;
            run_cmd("nmcli", &["--wait", "30", "connection", "up", "uuid", uuid])?;
        }
        ("vpn-down", [uuid]) => {
            ensure_vpn(uuid)?;
            run_cmd("nmcli", &["--wait", "30", "connection", "down", "uuid", uuid])?;
        }
        ("vpn-remove" | "vpn-delete", [uuid]) => {
            ensure_vpn(uuid)?;
            run_cmd(
                "nmcli",
                &["--wait", "30", "connection", "delete", "uuid", uuid],
            )?;
        }
        ("printer-default", [queue]) if token(queue) => {
            run_cmd("lpoptions", &["-d", queue])?;
        }
        ("printer-remove", [queue]) if token(queue) => {
            run_cmd("pkexec", &["lpadmin", "-x", queue])?;
        }
        ("printer-add", [queue, uri]) if token(queue) => {
            validate_ipp_uri(uri)?;
            run_cmd(
                "pkexec",
                &[
                    "lpadmin",
                    "-p",
                    queue,
                    "-v",
                    uri.trim(),
                    "-m",
                    "everywhere",
                    "-E",
                ],
            )?;
        }
        ("mount", [device]) => {
            block_device(device, false)?;
            run_cmd("udisksctl", &["mount", "--block-device", device])?;
        }
        ("unmount", [device]) => {
            block_device(device, true)?;
            run_cmd("udisksctl", &["unmount", "--block-device", device])?;
        }
        ("boot-timeout", [seconds]) if seconds.parse::<u8>().is_ok_and(|n| n <= 60) => {
            ensure!(
                boot_product().is_some_and(|p| p.starts_with("systemd-boot")),
                "systemd-boot is required"
            );
            run_cmd("pkexec", &["bootctl", "set-timeout", seconds])?;
        }
        ("agents-preference", [key, value])
            if ((key == "notifications"
                || matches!(
                    key.as_str(),
                    "quota-claude"
                        | "quota-codex"
                        | "quota-grok"
                        | "quota-cursor"
                        | "quota-antigravity"
                ))
                && matches!(value.as_str(), "true" | "false"))
                || (key == "default_harness" && (value.is_empty() || token(value))) =>
        {
            ensure!(in_path("nyx-agents"), "nyx-agents is unavailable");
            run_cmd("nyx-agents", &["settings", "set", "agents", key, value])?;
        }
        ("assistant-start", []) => {
            run_cmd(
                "systemctl",
                &["--user", "--no-block", "start", "nyx-assistantd.service"],
            )?;
        }
        ("assistant-stop", []) => {
            run_cmd("systemctl", &["--user", "stop", "nyx-assistantd.service"])?;
        }
        ("ai-download" | "ai-cancel-download", [model]) => {
            super::production_services::download(action, model)?;
        }
        ("ai-memory", [count, idle])
            if count.parse::<u8>().is_ok_and(|n| (1..=8).contains(&n))
                && idle.parse::<i64>().is_ok_and(|n| n >= -1) =>
        {
            ensure!(in_path("nyx-ai"), "nyx-ai is unavailable");
            run_cmd(
                "nyx-ai",
                &[
                    "service",
                    &format!("max_loaded={count}"),
                    &format!("idle={idle}"),
                ],
            )?;
        }
        ("ai-default", [role, model])
            if matches!(role.as_str(), "chat" | "assistant" | "embedding" | "coding")
                && (model.is_empty() || (text(model, 512) && !model.starts_with('-'))) =>
        {
            ensure!(in_path("nyx-ai"), "nyx-ai is unavailable");
            run_cmd("nyx-ai", &["default", role, model])?;
        }
        ("ai-updates", [mode]) if matches!(mode.as_str(), "auto" | "notify" | "off") => {
            ensure!(in_path("nyx-ai"), "nyx-ai is unavailable");
            run_cmd("nyx-ai", &["service", &format!("updates={mode}")])?;
        }
        ("ai-battery", [mode]) if matches!(mode.as_str(), "on" | "off") => {
            ensure!(in_path("nyx-ai"), "nyx-ai is unavailable");
            run_cmd("nyx-ai", &["service", &format!("battery_saver={mode}")])?;
        }
        _ => anyhow::bail!("Invalid desktop settings action"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_ipp_uris() {
        assert!(validate_ipp_uri("ipp://printer.local/ipp/print").is_ok());
        assert!(validate_ipp_uri("ipps://192.168.1.50:631/ipp/print").is_ok());
        assert!(validate_ipp_uri("http://printer.local/").is_err());
        assert!(validate_ipp_uri("ipp://user:pass@printer.local/").is_err());
        assert!(validate_ipp_uri("ipp://printer.local/?q=1").is_err());
    }
}
