//! Background monitor for UPower (AC/battery profile switching, dim-on-battery,
//! low-battery notifications) and iio-sensor-proxy ambient light auto-brightness.

use anyhow::Result;
use futures_util::StreamExt;
use nyx_config::{Layer, Layers};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::sync::watch;
use zbus::{Connection, Proxy, zvariant::Value};

const UPOWER: &str = "org.freedesktop.UPower";
const UPOWER_PATH: &str = "/org/freedesktop/UPower";
const DISPLAY_DEVICE: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
const UPOWER_DEVICE: &str = "org.freedesktop.UPower.Device";
const PPD: &str = "net.hadess.PowerProfiles";
const PPD_PATH: &str = "/net/hadess/PowerProfiles";
const SENSOR_PROXY: &str = "net.hadess.SensorProxy";
const SENSOR_PATH: &str = "/net/hadess/SensorProxy";
const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";

#[derive(Debug, Clone, PartialEq, Eq)]
struct PowerPrefs {
    profile_ac: Option<String>,
    profile_battery: Option<String>,
    low_battery_warning: bool,
    dim_on_battery: bool,
    auto_brightness: bool,
}

fn legacy_profile_path(state_home: &Path, source: &str) -> PathBuf {
    state_home.join("nyx/power-profiles").join(source)
}

fn read_legacy_profile(state_home: &Path, source: &str) -> Option<String> {
    let raw = std::fs::read_to_string(legacy_profile_path(state_home, source)).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn state_home() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|p| p.join(".local/state"))
        })
}

fn read_prefs_from(layers: &Layers, state_dir: Option<&Path>) -> PowerPrefs {
    let table = layers.merged("power").unwrap_or_default();
    let str_opt = |key: &str| {
        table
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let bool_or = |key: &str, default: bool| {
        table
            .get(key)
            .and_then(|v| v.as_bool())
            .unwrap_or(default)
    };

    let profile_ac = str_opt("profile-ac")
        .or_else(|| state_dir.and_then(|d| read_legacy_profile(d, "ac")));
    let profile_battery = str_opt("profile-battery")
        .or_else(|| state_dir.and_then(|d| read_legacy_profile(d, "battery")));

    PowerPrefs {
        profile_ac,
        profile_battery,
        low_battery_warning: bool_or("low-battery-warning", true),
        dim_on_battery: bool_or("dim-on-battery", true),
        auto_brightness: bool_or("auto-brightness", false),
    }
}

fn read_prefs() -> PowerPrefs {
    read_prefs_from(&Layers::standard(), state_home().as_deref())
}

fn resolve_profile(
    requested: Option<&str>,
    on_battery: bool,
    available: &[String],
) -> String {
    if let Some(want) = requested
        && (available.is_empty() || available.iter().any(|p| p == want))
    {
        return want.to_owned();
    }
    if on_battery {
        if available.iter().any(|p| p == "power-saver") {
            return "power-saver".into();
        }
    } else if available.iter().any(|p| p == "performance") {
        return "performance".into();
    }
    "balanced".into()
}

async fn available_profiles(system: &Connection) -> Vec<String> {
    let Ok(proxy) = Proxy::new(system, PPD, PPD_PATH, PPD).await else {
        return Vec::new();
    };
    let Ok(profiles) = proxy
        .get_property::<Vec<HashMap<String, zbus::zvariant::OwnedValue>>>("Profiles")
        .await
    else {
        return Vec::new();
    };
    profiles
        .into_iter()
        .filter_map(|entry| {
            entry
                .get("Profile")
                .and_then(|v| <&str>::try_from(v).ok().map(str::to_owned))
        })
        .collect()
}

async fn apply_power_profile(system: &Connection, prefs: &PowerPrefs, on_battery: bool) {
    let available = available_profiles(system).await;
    let requested = if on_battery {
        prefs.profile_battery.as_deref()
    } else {
        prefs.profile_ac.as_deref()
    };
    let target = resolve_profile(requested, on_battery, &available);
    let Ok(props) = Proxy::new(system, PPD, PPD_PATH, "org.freedesktop.DBus.Properties").await
    else {
        return;
    };
    let _ = props
        .call::<_, _, ()>("Set", &(PPD, "ActiveProfile", Value::from(target.as_str())))
        .await;
}

async fn send_low_battery_notification(session: &Connection, percent: f64, critical: bool) {
    let Ok(proxy) = Proxy::new(session, NOTIFICATIONS, NOTIFICATIONS_PATH, NOTIFICATIONS).await
    else {
        return;
    };
    let summary = if critical {
        "Battery critically low"
    } else {
        "Battery low"
    };
    let body = format!(
        "Battery is at {}%. Connect your charger soon.",
        percent.round() as u32
    );
    let icon = if critical {
        "battery-caution-symbolic"
    } else {
        "battery-low-symbolic"
    };
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    hints.insert("urgency", Value::from(if critical { 2u8 } else { 1u8 }));
    let actions: Vec<&str> = Vec::new();
    let _ = proxy
        .call::<_, _, u32>(
            "Notify",
            &(
                "Nyx Power",
                0u32,
                icon,
                summary,
                body.as_str(),
                actions,
                hints,
                if critical { 0i32 } else { 8000i32 },
            ),
        )
        .await;
}

#[derive(Debug, Default)]
struct BatteryAlertState {
    warned_20: bool,
    warned_10: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatteryAlert {
    None,
    Low,
    Critical,
}

impl BatteryAlertState {
    fn evaluate(&mut self, on_battery: bool, percent: f64, enabled: bool) -> BatteryAlert {
        if !on_battery || percent > 25.0 {
            self.warned_20 = false;
            self.warned_10 = false;
            return BatteryAlert::None;
        }
        if !enabled {
            return BatteryAlert::None;
        }
        if percent <= 10.0 && !self.warned_10 {
            self.warned_10 = true;
            self.warned_20 = true;
            BatteryAlert::Critical
        } else if percent <= 20.0 && !self.warned_20 {
            self.warned_20 = true;
            BatteryAlert::Low
        } else {
            BatteryAlert::None
        }
    }
}

fn dim_state_path() -> Option<PathBuf> {
    Some(state_home()?.join("nyx/powerd-dim-state"))
}

fn load_saved_ac_screen_off() -> Option<i64> {
    let path = dim_state_path()?;
    std::fs::read_to_string(path).ok()?.trim().parse::<i64>().ok()
}

fn persist_saved_ac_screen_off(val: Option<i64>) {
    let Some(path) = dim_state_path() else { return };
    match val {
        Some(v) => {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(path, format!("{v}\n"));
        }
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn apply_dim_on_battery(on_battery: bool, enabled: bool, saved_ac_screen_off: &mut Option<i64>) {
    let layers = Layers::standard();
    let current = layers
        .merged("idle")
        .ok()
        .and_then(|t| t.get("screen-off").and_then(|v| v.as_integer()))
        .unwrap_or(0);

    if !enabled || !on_battery {
        if let Some(ac_val) = saved_ac_screen_off.take() {
            persist_saved_ac_screen_off(None);
            if ac_val != current {
                let _ = layers.set(Layer::User, "idle", "screen-off", toml::Value::Integer(ac_val));
            }
        }
        return;
    }

    let base_ac = match *saved_ac_screen_off {
        Some(ac_val) => ac_val,
        None => {
            *saved_ac_screen_off = Some(current);
            persist_saved_ac_screen_off(Some(current));
            current
        }
    };
    let target = if base_ac <= 0 {
        120
    } else {
        (base_ac / 2).max(30)
    };
    if target != current {
        let _ = layers.set(Layer::User, "idle", "screen-off", toml::Value::Integer(target));
    }
}

/// Maps ambient light in lux to a smooth target backlight percentage (10..=100).
pub(crate) fn lux_to_brightness_percent(lux: f64) -> u32 {
    if !lux.is_finite() || lux <= 0.0 {
        return 10;
    }
    // Logarithmic perception curve: ~1 lux -> 10%, ~1000 lux -> 100%.
    let normalized = (lux.log10() / 3.0).clamp(0.0, 1.0);
    (10.0 + normalized * 90.0).round() as u32
}

async fn apply_backlight(target_percent: u32) {
    let bin = std::env::var("NYX_BRIGHTNESSCTL_BIN").unwrap_or_else(|_| "brightnessctl".into());
    let _ = tokio::process::Command::new(bin)
        .args(["set", &format!("{target_percent}%")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
}

async fn watch_upower(
    system: Connection,
    session: Connection,
    mut prefs_rx: watch::Receiver<PowerPrefs>,
) -> Result<()> {
    let upower = Proxy::new(&system, UPOWER, UPOWER_PATH, UPOWER).await?;
    let display = Proxy::new(&system, UPOWER, DISPLAY_DEVICE, UPOWER_DEVICE).await?;

    let mut on_battery = upower.get_property::<bool>("OnBattery").await.unwrap_or(false);
    let mut saved_ac_screen_off = load_saved_ac_screen_off();
    let mut alerts = BatteryAlertState::default();

    {
        let prefs = prefs_rx.borrow_and_update().clone();
        apply_power_profile(&system, &prefs, on_battery).await;
        apply_dim_on_battery(on_battery, prefs.dim_on_battery, &mut saved_ac_screen_off);
    }

    let mut on_battery_stream = upower.receive_property_changed::<bool>("OnBattery").await;
    let mut percent_stream = display.receive_property_changed::<f64>("Percentage").await;

    loop {
        tokio::select! {
            changed = on_battery_stream.next() => {
                let Some(changed) = changed else { break };
                let Ok(next_battery) = changed.get().await else { continue };
                if next_battery != on_battery {
                    on_battery = next_battery;
                    let prefs = prefs_rx.borrow().clone();
                    apply_power_profile(&system, &prefs, on_battery).await;
                    apply_dim_on_battery(on_battery, prefs.dim_on_battery, &mut saved_ac_screen_off);
                    if !on_battery {
                        alerts.evaluate(false, 100.0, false);
                    }
                }
            }
            changed = percent_stream.next() => {
                let Some(changed) = changed else { break };
                let Ok(pct) = changed.get().await else { continue };
                let prefs = prefs_rx.borrow().clone();
                match alerts.evaluate(on_battery, pct, prefs.low_battery_warning) {
                    BatteryAlert::Critical => send_low_battery_notification(&session, pct, true).await,
                    BatteryAlert::Low => send_low_battery_notification(&session, pct, false).await,
                    BatteryAlert::None => {}
                }
            }
            res = prefs_rx.changed() => {
                if res.is_err() { break; }
                let prefs = prefs_rx.borrow_and_update().clone();
                apply_power_profile(&system, &prefs, on_battery).await;
                apply_dim_on_battery(on_battery, prefs.dim_on_battery, &mut saved_ac_screen_off);
            }
        }
    }
    Ok(())
}

async fn sync_ambient_light(
    proxy: &Proxy<'_>,
    enabled: bool,
    has_sensor: bool,
    claimed: &mut bool,
    last_percent: &mut Option<u32>,
) {
    if enabled && has_sensor {
        if !*claimed && proxy.call::<_, _, ()>("ClaimLight", &()).await.is_ok() {
            *claimed = true;
        }
        if *claimed
            && let Ok(lux) = proxy.get_property::<f64>("LightLevel").await
        {
            let target = lux_to_brightness_percent(lux);
            let should_update = last_percent.is_none_or(|prev| prev.abs_diff(target) >= 3);
            if should_update {
                let next = match *last_percent {
                    Some(prev) if target > prev => prev + ((target - prev) / 2).max(1),
                    Some(prev) if prev > target => prev - ((prev - target) / 2).max(1),
                    _ => target,
                };
                apply_backlight(next).await;
                *last_percent = Some(next);
            }
        }
    } else if *claimed {
        let _ = proxy.call::<_, _, ()>("ReleaseLight", &()).await;
        *claimed = false;
        *last_percent = None;
    }
}

async fn watch_ambient_light(
    system: Connection,
    mut prefs_rx: watch::Receiver<PowerPrefs>,
) -> Result<()> {
    let proxy = Proxy::new(&system, SENSOR_PROXY, SENSOR_PATH, SENSOR_PROXY).await?;
    let mut claimed = false;
    let mut last_percent: Option<u32> = None;
    let mut has_sensor = proxy
        .get_property::<bool>("HasAmbientLight")
        .await
        .unwrap_or(false);
    let mut enabled = prefs_rx.borrow_and_update().auto_brightness;

    sync_ambient_light(&proxy, enabled, has_sensor, &mut claimed, &mut last_percent).await;

    let mut light_stream = proxy.receive_property_changed::<f64>("LightLevel").await;
    let mut sensor_stream = proxy.receive_property_changed::<bool>("HasAmbientLight").await;

    loop {
        tokio::select! {
            changed = light_stream.next() => {
                let Some(changed) = changed else { break };
                if claimed && enabled && has_sensor
                    && let Ok(lux) = changed.get().await
                {
                    let target = lux_to_brightness_percent(lux);
                    let should_update = last_percent.is_none_or(|prev| prev.abs_diff(target) >= 3);
                    if should_update {
                        let next = match last_percent {
                            Some(prev) if target > prev => prev + ((target - prev) / 2).max(1),
                            Some(prev) if prev > target => prev - ((prev - target) / 2).max(1),
                            _ => target,
                        };
                        apply_backlight(next).await;
                        last_percent = Some(next);
                    }
                }
            }
            changed = sensor_stream.next() => {
                let Some(changed) = changed else { break };
                if let Ok(next_sensor) = changed.get().await {
                    has_sensor = next_sensor;
                    sync_ambient_light(&proxy, enabled, has_sensor, &mut claimed, &mut last_percent).await;
                }
            }
            res = prefs_rx.changed() => {
                if res.is_err() { break; }
                enabled = prefs_rx.borrow_and_update().auto_brightness;
                sync_ambient_light(&proxy, enabled, has_sensor, &mut claimed, &mut last_percent).await;
            }
        }
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let system = Connection::system().await?;
    let session = Connection::session().await?;
    let (prefs_tx, prefs_rx) = watch::channel(read_prefs());
    let store = nyx_config::Store::new(
        nyx_config::Domain {
            name: "power",
            version: 1,
            migrations: &[],
        },
        toml::Table::new(),
    );
    let _config_watch = store
        .watch(move || {
            let _ = prefs_tx.send(read_prefs());
        })
        .ok();
    let upower_task = watch_upower(system.clone(), session, prefs_rx.clone());
    let light_task = watch_ambient_light(system, prefs_rx);
    let _ = tokio::join!(upower_task, light_task);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lux_curve_is_monotonic_and_clamped() {
        assert_eq!(lux_to_brightness_percent(0.0), 10);
        assert_eq!(lux_to_brightness_percent(-5.0), 10);
        assert_eq!(lux_to_brightness_percent(1.0), 10);
        assert!(lux_to_brightness_percent(50.0) > lux_to_brightness_percent(10.0));
        assert_eq!(lux_to_brightness_percent(1000.0), 100);
        assert_eq!(lux_to_brightness_percent(10000.0), 100);
    }

    #[test]
    fn low_battery_hysteresis_triggers_once_and_resets_above_25() {
        let mut alerts = BatteryAlertState::default();
        assert_eq!(alerts.evaluate(true, 20.0, true), BatteryAlert::Low);
        assert_eq!(alerts.evaluate(true, 18.0, true), BatteryAlert::None);
        assert_eq!(alerts.evaluate(true, 10.0, true), BatteryAlert::Critical);
        assert_eq!(alerts.evaluate(true, 8.0, true), BatteryAlert::None);
        // Plugging in resets
        assert_eq!(alerts.evaluate(false, 8.0, true), BatteryAlert::None);
        assert_eq!(alerts.evaluate(true, 19.0, true), BatteryAlert::Low);
        // Charging past 25% resets
        assert_eq!(alerts.evaluate(true, 26.0, true), BatteryAlert::None);
        assert_eq!(alerts.evaluate(true, 19.0, true), BatteryAlert::Low);
    }

    #[test]
    fn prefs_fall_back_to_legacy_power_profiles_state_files() {
        let dir = tempfile::tempdir().unwrap();
        let layers = Layers {
            defaults: dir.path().join("defaults"),
            system: dir.path().join("system"),
            user: dir.path().join("user"),
        };
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(state_dir.join("nyx/power-profiles")).unwrap();
        std::fs::write(state_dir.join("nyx/power-profiles/ac"), "performance\n").unwrap();
        std::fs::write(state_dir.join("nyx/power-profiles/battery"), "power-saver\n").unwrap();

        let prefs = read_prefs_from(&layers, Some(&state_dir));
        assert_eq!(prefs.profile_ac.as_deref(), Some("performance"));
        assert_eq!(prefs.profile_battery.as_deref(), Some("power-saver"));

        // power.toml overrides legacy state files
        layers
            .set(Layer::User, "power", "profile-ac", toml::Value::String("balanced".into()))
            .unwrap();
        let prefs2 = read_prefs_from(&layers, Some(&state_dir));
        assert_eq!(prefs2.profile_ac.as_deref(), Some("balanced"));
    }
}
