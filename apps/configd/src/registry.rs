//! Unified typed settings schema and owner routing for Config1.

use crate::hypr;
use anyhow::{Context, Result, bail, ensure};
use nyx_config::{
    Layer, Layers,
    history::{Journal, Values},
    portable::{self, ApplyReport, BUNDLE_VERSION, Bundle},
};
use nyx_system_proto::{Change, SystemSettings};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use zbus::{Connection, Proxy};

const NOTIFY_BUS: &str = "io.github.design_nexus.nyx.Notifications";
const NOTIFY_PATH: &str = "/io/github/design_nexus/nyx/Notifications";
const NOTIFY_IFACE: &str = "io.github.design_nexus.nyx.Notifications1";
const SYS_BUS: &str = "io.github.nyxos_project.System";
const SYS_PATH: &str = "/io/github/nyxos_project/System";
const SYS_IFACE: &str = "io.github.nyxos_project.System1";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    NyxConfig(&'static str, &'static str),
    Hyprland(&'static str, &'static str, &'static str),
    Notifications(&'static str),
    SystemManager(&'static str),
}

impl Owner {
    fn label(self) -> &'static str {
        match self {
            Self::NyxConfig(domain, _) => match domain {
                "appearance" => "Theme",
                "bar" | "shell" | "dock" | "control-center" => "Shell",
                "idle" | "lock" => "Security",
                "power" => "Power",
                "updates" => "Updates",
                _ => "Config",
            },
            Self::Hyprland(..) => "Hyprland",
            Self::Notifications(_) => "Notifications",
            Self::SystemManager(_) => "SystemManager",
        }
    }

    pub fn scope(self) -> &'static str {
        match self {
            Self::SystemManager(_) => "machine",
            _ => "user",
        }
    }
}

#[derive(Clone, Copy)]
pub enum Kind {
    Bool,
    Number(i64, i64),
    Text,
    OptionalText,
    HostLabel,
    Choice(&'static [&'static str]),
    Strings,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Bool => "boolean",
            Self::Number(..) => "number",
            Self::Text | Self::OptionalText | Self::HostLabel => "string",
            Self::Choice(_) => "choice",
            Self::Strings => "string-array",
        }
    }
}

pub struct Entry {
    pub id: &'static str,
    pub owner: Owner,
    pub kind: Kind,
    pub default: &'static str,
    pub portable: bool,
}

use Kind::*;
use Owner::*;

pub const ENTRIES: &[Entry] = &[
    // Appearance & Presentation
    Entry { id: "appearance.theme", owner: NyxConfig("appearance", "theme"), kind: Text, default: r#""catppuccin-mocha""#, portable: true },
    Entry { id: "appearance.wallpaper", owner: NyxConfig("appearance", "wallpaper"), kind: OptionalText, default: r#""""#, portable: false },
    Entry { id: "appearance.lock-theme", owner: NyxConfig("appearance", "lock-theme"), kind: Text, default: r#""catppuccin-mocha""#, portable: true },
    Entry { id: "appearance.lock-style", owner: NyxConfig("appearance", "lock-style"), kind: Choice(&["circular", "cyberpunk", "minimal", "edge"]), default: r#""circular""#, portable: true },
    Entry { id: "appearance.font.interface", owner: NyxConfig("appearance", "font.interface"), kind: OptionalText, default: r#""""#, portable: false },
    Entry { id: "appearance.font.monospace", owner: NyxConfig("appearance", "font.monospace"), kind: OptionalText, default: r#""""#, portable: false },
    Entry { id: "appearance.icons", owner: NyxConfig("appearance", "icons"), kind: OptionalText, default: r#""Umbra""#, portable: true },
    // Hyprland Window & Appearance
    Entry { id: "appearance.windows.outer-gaps", owner: Hyprland("general:gaps_out", "hyprland", "windows.outer-gaps"), kind: Number(0, 32), default: "8", portable: true },
    Entry { id: "appearance.windows.border", owner: Hyprland("general:border_size", "hyprland", "windows.border"), kind: Number(0, 12), default: "2", portable: true },
    Entry { id: "appearance.windows.rounding", owner: Hyprland("decoration:rounding", "hyprland", "windows.rounding"), kind: Number(0, 32), default: "0", portable: true },
    Entry { id: "appearance.windows.resize", owner: Hyprland("general:resize_on_border", "hyprland", "windows.resize"), kind: Bool, default: "false", portable: true },
    Entry { id: "appearance.windows.blur", owner: Hyprland("decoration:blur:enabled", "hyprland", "windows.blur"), kind: Bool, default: "true", portable: true },
    Entry { id: "appearance.windows.shadows", owner: Hyprland("decoration:shadow:enabled", "hyprland", "windows.shadows"), kind: Bool, default: "true", portable: true },
    Entry { id: "appearance.windows.animations", owner: Hyprland("animations:enabled", "hyprland", "windows.animations"), kind: Bool, default: "true", portable: true },
    Entry { id: "desktop.windows.layout", owner: Hyprland("general:layout", "hyprland", "windows.layout"), kind: Choice(&["dwindle", "master", "scrolling"]), default: r#""dwindle""#, portable: true },
    Entry { id: "desktop.windows.gaps", owner: Hyprland("general:gaps_in", "hyprland", "windows.gaps"), kind: Number(0, 32), default: "5", portable: true },
    Entry { id: "desktop.windows.focus-follows-mouse", owner: Hyprland("input:follow_mouse", "hyprland", "windows.focus-follows-mouse"), kind: Number(0, 3), default: "1", portable: true },
    Entry { id: "desktop.workspaces.back-and-forth", owner: Hyprland("binds:workspace_back_and_forth", "hyprland", "workspaces.back-and-forth"), kind: Bool, default: "false", portable: true },
    // Shell, Bar, Dock, Control Center
    Entry { id: "shell.bar.height", owner: NyxConfig("bar", "height"), kind: Number(24, 64), default: "32", portable: true },
    Entry { id: "shell.text.size", owner: NyxConfig("shell", "text-size"), kind: Number(9, 20), default: "12", portable: true },
    Entry { id: "shell.clock.24-hour", owner: NyxConfig("bar", "clock-24-hour"), kind: Bool, default: "false", portable: true },
    Entry { id: "desktop.dock.position", owner: NyxConfig("dock", "position"), kind: Choice(&["bottom", "left", "right"]), default: r#""bottom""#, portable: true },
    Entry { id: "desktop.dock.hide", owner: NyxConfig("dock", "auto-hide"), kind: Bool, default: "false", portable: true },
    Entry { id: "desktop.dock.icon-size", owner: NyxConfig("dock", "icon-size"), kind: Number(20, 72), default: "40", portable: true },
    Entry { id: "desktop.dock.pins", owner: NyxConfig("dock", "pins"), kind: Strings, default: "[]", portable: true },
    Entry { id: "desktop.control-center.hidden-tiles", owner: NyxConfig("control-center", "hidden-tiles"), kind: Strings, default: "[]", portable: true },
    // Switcher, Capture, Apps
    Entry { id: "desktop.switcher.scope", owner: NyxConfig("switcher", "scope"), kind: Choice(&["all", "monitor", "workspace"]), default: r#""all""#, portable: true },
    Entry { id: "desktop.switcher.layout", owner: NyxConfig("switcher", "layout"), kind: Choice(&["cards", "list"]), default: r#""cards""#, portable: true },
    Entry { id: "desktop.switcher.thumbnails", owner: NyxConfig("switcher", "thumbnails"), kind: Bool, default: "true", portable: true },
    Entry { id: "desktop.capture.mode", owner: NyxConfig("capture", "mode"), kind: Choice(&["smart", "region", "window", "screen"]), default: r#""smart""#, portable: true },
    Entry { id: "desktop.capture.after", owner: NyxConfig("capture", "after"), kind: Choice(&["quick", "save", "copy", "edit", "pin"]), default: r#""quick""#, portable: true },
    Entry { id: "desktop.capture.directory", owner: NyxConfig("capture", "directory"), kind: OptionalText, default: r#""""#, portable: false },
    Entry { id: "desktop.apps.terminal", owner: NyxConfig("apps", "terminal"), kind: OptionalText, default: r#""foot""#, portable: true },
    // Security & Idle
    Entry { id: "security.idle.lock", owner: NyxConfig("idle", "lock"), kind: Number(0, 86400), default: "600", portable: true },
    Entry { id: "security.idle.screen-off", owner: NyxConfig("idle", "screen-off"), kind: Number(0, 86400), default: "660", portable: true },
    Entry { id: "security.idle.sleep", owner: NyxConfig("idle", "suspend"), kind: Number(0, 86400), default: "0", portable: true },
    // Input (Hyprland)
    Entry { id: "input.keyboard.layouts", owner: Hyprland("input:kb_layout", "hyprland", "input.keyboard.layouts"), kind: Strings, default: r#"["us"]"#, portable: true },
    Entry { id: "input.keyboard.repeat-rate", owner: Hyprland("input:repeat_rate", "hyprland", "input.keyboard.repeat-rate"), kind: Number(1, 200), default: "25", portable: true },
    Entry { id: "input.keyboard.repeat-delay", owner: Hyprland("input:repeat_delay", "hyprland", "input.keyboard.repeat-delay"), kind: Number(100, 2000), default: "600", portable: true },
    Entry { id: "input.mouse.natural-scroll", owner: Hyprland("input:natural_scroll", "hyprland", "input.mouse.natural-scroll"), kind: Bool, default: "false", portable: true },
    Entry { id: "input.trackpad.tap", owner: Hyprland("input:touchpad:tap-to-click", "hyprland", "input.trackpad.tap"), kind: Bool, default: "true", portable: true },
    Entry { id: "input.trackpad.natural-scroll", owner: Hyprland("input:touchpad:natural_scroll", "hyprland", "input.trackpad.natural-scroll"), kind: Bool, default: "true", portable: true },
    Entry { id: "input.trackpad.disable-while-typing", owner: Hyprland("input:touchpad:disable_while_typing", "hyprland", "input.trackpad.disable-while-typing"), kind: Bool, default: "true", portable: true },
    // Power
    Entry { id: "power.profile.ac", owner: NyxConfig("power", "profile-ac"), kind: Choice(&["performance", "balanced", "power-saver"]), default: r#""performance""#, portable: true },
    Entry { id: "power.profile.battery", owner: NyxConfig("power", "profile-battery"), kind: Choice(&["performance", "balanced", "power-saver"]), default: r#""power-saver""#, portable: true },
    Entry { id: "power.low-battery-warning", owner: NyxConfig("power", "low-battery-warning"), kind: Bool, default: "true", portable: true },
    Entry { id: "power.dim-on-battery", owner: NyxConfig("power", "dim-on-battery"), kind: Bool, default: "true", portable: true },
    Entry { id: "power.auto-brightness", owner: NyxConfig("power", "auto-brightness"), kind: Bool, default: "false", portable: true },
    // Updates
    Entry { id: "updates.check", owner: NyxConfig("updates", "check"), kind: Bool, default: "true", portable: true },
    Entry { id: "updates.notify", owner: NyxConfig("updates", "notify"), kind: Bool, default: "true", portable: true },
    Entry { id: "updates.check-on-metered", owner: NyxConfig("updates", "check-on-metered"), kind: Bool, default: "false", portable: true },
    Entry { id: "updates.firmware", owner: NyxConfig("updates", "firmware"), kind: Bool, default: "true", portable: true },
    // Notifications (nyx-notifyd with nyx-config fallback)
    Entry { id: "notifications.popups", owner: Notifications("no_popups"), kind: Bool, default: "true", portable: true },
    Entry { id: "notifications.schedule.enabled", owner: Notifications("schedule.enabled"), kind: Bool, default: "false", portable: true },
    Entry { id: "notifications.schedule.from", owner: Notifications("schedule.from"), kind: Text, default: r#""22:00""#, portable: true },
    Entry { id: "notifications.schedule.to", owner: Notifications("schedule.to"), kind: Text, default: r#""07:00""#, portable: true },
    // Proxy
    Entry { id: "network.proxy.mode", owner: NyxConfig("proxy", "mode"), kind: Choice(&["none", "manual"]), default: r#""none""#, portable: true },
    Entry { id: "network.proxy.http", owner: NyxConfig("proxy", "http"), kind: OptionalText, default: r#""""#, portable: false },
    Entry { id: "network.proxy.https", owner: NyxConfig("proxy", "https"), kind: OptionalText, default: r#""""#, portable: false },
    // Machine-scoped system settings (nyx-system-manager)
    Entry { id: "system.hostname", owner: SystemManager("hostname"), kind: HostLabel, default: r#""""#, portable: false },
    Entry { id: "system.timezone", owner: SystemManager("timeZone"), kind: Text, default: r#""""#, portable: false },
    Entry { id: "system.locale", owner: SystemManager("locale"), kind: Text, default: r#""""#, portable: false },
    Entry { id: "system.keyboard-layout", owner: SystemManager("keyboardLayout"), kind: Text, default: r#""""#, portable: false },
];

pub fn find(id: &str) -> Option<&'static Entry> {
    ENTRIES.iter().find(|e| e.id == id)
}

pub fn describe() -> Value {
    let list: Vec<Value> = ENTRIES
        .iter()
        .map(|entry| {
            let default: Value = serde_json::from_str(entry.default).unwrap_or(Value::Null);
            let mut obj = json!({
                "id": entry.id,
                "owner": entry.owner.label(),
                "scope": entry.owner.scope(),
                "kind": entry.kind.label(),
                "default": default,
                "portable": entry.portable,
                "sensitive": false,
            });
            if let Choice(choices) = entry.kind {
                obj["choices"] = json!(choices);
            } else if let Number(min, max) = entry.kind {
                obj["min"] = json!(min);
                obj["max"] = json!(max);
            }
            obj
        })
        .collect();
    Value::Array(list)
}

pub fn validate_value(entry: &Entry, value: &Value) -> Result<()> {
    match entry.kind {
        Bool => {
            ensure!(value.is_boolean(), "{} must be a boolean", entry.id);
        }
        Number(min, max) => {
            let n = value
                .as_i64()
                .with_context(|| format!("{} must be an integer", entry.id))?;
            ensure!(
                (min..=max).contains(&n),
                "{} must be between {min} and {max}",
                entry.id
            );
        }
        Text => {
            let s = value
                .as_str()
                .with_context(|| format!("{} must be a string", entry.id))?;
            ensure!(
                !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control),
                "Invalid string value for {}",
                entry.id
            );
        }
        OptionalText => {
            let s = value
                .as_str()
                .with_context(|| format!("{} must be a string", entry.id))?;
            ensure!(
                s.len() <= 512 && !s.chars().any(char::is_control),
                "Invalid string value for {}",
                entry.id
            );
        }
        HostLabel => {
            let s = value
                .as_str()
                .with_context(|| format!("{} must be a hostname", entry.id))?;
            ensure!(
                nyx_system_proto::valid_hostname(s),
                "Invalid host name: {s}"
            );
        }
        Choice(choices) => {
            let s = value
                .as_str()
                .with_context(|| format!("{} must be a string", entry.id))?;
            ensure!(
                choices.contains(&s),
                "{} must be one of: {}",
                entry.id,
                choices.join(", ")
            );
        }
        Strings => {
            let arr = value
                .as_array()
                .with_context(|| format!("{} must be an array of strings", entry.id))?;
            ensure!(arr.len() <= 64, "Too many items for {}", entry.id);
            for item in arr {
                let s = item
                    .as_str()
                    .with_context(|| format!("{} items must be strings", entry.id))?;
                ensure!(
                    !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control),
                    "Invalid item in {}",
                    entry.id
                );
            }
        }
    }
    Ok(())
}

fn default_value(entry: &Entry) -> Value {
    serde_json::from_str(entry.default).unwrap_or(Value::Null)
}

async fn read_notifyd_settings(bus: &Connection) -> Result<Value> {
    let proxy = Proxy::new(bus, NOTIFY_BUS, NOTIFY_PATH, NOTIFY_IFACE).await?;
    let raw: String = proxy.call("Settings", &()).await?;
    Ok(serde_json::from_str(&raw)?)
}

async fn write_notifyd_settings(bus: &Connection, settings: &Value) -> Result<()> {
    let proxy = Proxy::new(bus, NOTIFY_BUS, NOTIFY_PATH, NOTIFY_IFACE).await?;
    let _: String = proxy.call("SetSettings", &(settings.to_string(),)).await?;
    Ok(())
}

async fn read_system_settings(_bus: &Connection) -> Result<SystemSettings> {
    let sys = Connection::system().await?;
    let proxy = Proxy::new(&sys, SYS_BUS, SYS_PATH, SYS_IFACE).await?;
    let raw: String = proxy.call("Settings", &()).await?;
    Ok(serde_json::from_str(&raw)?)
}

async fn apply_system_change(_bus: &Connection, change: Change) -> Result<()> {
    change.validate()?;
    let sys = Connection::system().await?;
    let proxy = Proxy::new(&sys, SYS_BUS, SYS_PATH, SYS_IFACE).await?;
    let json = serde_json::to_string(&vec![change])?;
    let _: String = proxy.call("Apply", &(json,)).await?;
    Ok(())
}

fn read_toml_key(layers: &Layers, domain: &str, key: &str) -> Result<Option<Value>> {
    let merged = layers.merged(domain)?;
    let mut cur: &toml::Value = &toml::Value::Table(merged);
    for part in key.split('.') {
        let Some(next) = cur.as_table().and_then(|t| t.get(part)) else {
            return Ok(None);
        };
        cur = next;
    }
    Ok(Some(portable::toml_to_json(cur)?))
}

pub async fn read_entry(layers: &Layers, bus: Option<&Connection>, entry: &Entry) -> Result<Value> {
    match entry.owner {
        Owner::NyxConfig(domain, key) | Owner::Hyprland(_, domain, key) => {
            Ok(read_toml_key(layers, domain, key)?.unwrap_or_else(|| default_value(entry)))
        }
        Owner::Notifications(field) => {
            if let Some(bus) = bus
                && let Ok(settings) = read_notifyd_settings(bus).await
            {
                let v = match field {
                    "no_popups" => json!(!settings["no_popups"].as_bool().unwrap_or(false)),
                    "schedule.enabled" => settings["schedule"]["enabled"].clone(),
                    "schedule.from" => settings["schedule"]["from"].clone(),
                    "schedule.to" => settings["schedule"]["to"].clone(),
                    _ => Value::Null,
                };
                if !v.is_null() {
                    return Ok(v);
                }
            }
            let key = entry.id.strip_prefix("notifications.").unwrap_or(entry.id);
            Ok(read_toml_key(layers, "notifications", key)?.unwrap_or_else(|| default_value(entry)))
        }
        Owner::SystemManager(field) => {
            let bus = bus.context("System Manager requires a D-Bus session")?;
            let sys = read_system_settings(bus).await?;
            Ok(match field {
                "hostname" => json!(sys.hostname.unwrap_or_default()),
                "timeZone" => json!(sys.time_zone.unwrap_or_default()),
                "locale" => json!(sys.locale.unwrap_or_default()),
                "keyboardLayout" => json!(sys.keyboard_layout.unwrap_or_default()),
                _ => Value::Null,
            })
        }
    }
}

pub async fn read_values(
    layers: &Layers,
    bus: Option<&Connection>,
    ids: &[String],
    scope: &str,
) -> Result<Value> {
    ensure!(
        matches!(scope, "" | "user" | "machine"),
        "Scope must be empty, user, or machine"
    );
    let targets: Vec<&Entry> = if ids.is_empty() {
        ENTRIES
            .iter()
            .filter(|e| scope.is_empty() || e.owner.scope() == scope)
            .collect()
    } else {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let entry = find(id).with_context(|| format!("Unknown setting {id}"))?;
            ensure!(
                scope.is_empty() || entry.owner.scope() == scope,
                "Setting {id} is not in scope {scope}"
            );
            out.push(entry);
        }
        out
    };
    let mut values = serde_json::Map::new();
    let mut unavailable = serde_json::Map::new();
    for entry in targets {
        match read_entry(layers, bus, entry).await {
            Ok(v) => {
                values.insert(entry.id.into(), v);
            }
            Err(e) => {
                unavailable.insert(entry.id.into(), json!(e.to_string()));
            }
        }
    }
    Ok(json!({ "values": values, "unavailable": unavailable }))
}

fn hypr_literal(entry: &Entry, value: &Value) -> Result<String> {
    match entry.kind {
        Bool => Ok(if value.as_bool().unwrap_or(false) { "1" } else { "0" }.into()),
        Number(..) => Ok(value.as_i64().context("Expected number")?.to_string()),
        Choice(_) | Text | OptionalText => Ok(hypr::lua_quote(value.as_str().unwrap_or(""))),
        Strings => {
            let items: Vec<&str> = value
                .as_array()
                .context("Expected string array")?
                .iter()
                .filter_map(|v| v.as_str())
                .collect();
            Ok(hypr::lua_quote(&items.join(",")))
        }
        HostLabel => bail!("Invalid Hyprland option"),
    }
}

pub async fn write_entry(
    layers: &Layers,
    bus: Option<&Connection>,
    entry: &Entry,
    value: &Value,
) -> Result<Value> {
    validate_value(entry, value)?;
    match entry.owner {
        Owner::NyxConfig(domain, key) => {
            let toml_val = portable::json_to_toml(value)?;
            layers.set(Layer::User, domain, key, toml_val)?;
        }
        Owner::Hyprland(option, domain, key) => {
            let toml_val = portable::json_to_toml(value)?;
            layers.set(Layer::User, domain, key, toml_val)?;
            if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
                && let Ok(lit) = hypr_literal(entry, value)
            {
                let _ = hypr::set_option_lua(option, &lit);
            }
        }
        Owner::Notifications(field) => {
            let key = entry.id.strip_prefix("notifications.").unwrap_or(entry.id);
            layers.set(Layer::User, "notifications", key, portable::json_to_toml(value)?)?;
            if let Some(bus) = bus
                && let Ok(mut settings) = read_notifyd_settings(bus).await
            {
                match field {
                    "no_popups" => settings["no_popups"] = json!(!value.as_bool().unwrap_or(false)),
                    "schedule.enabled" => settings["schedule"]["enabled"] = value.clone(),
                    "schedule.from" => settings["schedule"]["from"] = value.clone(),
                    "schedule.to" => settings["schedule"]["to"] = value.clone(),
                    _ => {}
                }
                write_notifyd_settings(bus, &settings).await?;
            }
        }
        Owner::SystemManager(field) => {
            let bus = bus.context("System Manager requires a D-Bus session")?;
            let val = value.as_str().context("Expected string")?.to_owned();
            let change = match field {
                "hostname" => Change::Hostname { value: Some(val) },
                "timeZone" => Change::TimeZone { value: Some(val) },
                "locale" => Change::Locale { value: Some(val) },
                "keyboardLayout" => Change::KeyboardLayout { value: Some(val) },
                _ => bail!("Unknown system field"),
            };
            apply_system_change(bus, change).await?;
        }
    }
    read_entry(layers, bus, entry).await
}

#[allow(clippy::too_many_arguments)]
pub async fn set_tracked(
    layers: &Layers,
    journal: &Journal,
    bus: Option<&Connection>,
    id: &str,
    scope: &str,
    value: &Value,
    expected_before: Option<&Value>,
    source: &str,
) -> Result<Value> {
    let entry = find(id).with_context(|| format!("Unknown setting {id}"))?;
    ensure!(
        scope.is_empty() || entry.owner.scope() == scope,
        "Setting {id} is not in scope {scope}"
    );
    let before_val = read_entry(layers, bus, entry).await?;
    if let Some(expected) = expected_before {
        ensure!(
            &before_val == expected,
            "The setting changed while awaiting confirmation"
        );
    }
    let mut before = Values::new();
    before.insert(id.to_owned(), before_val);
    let rev = journal.begin(source, before, None)?;
    let res = write_entry(layers, bus, entry, value).await;
    let mut after = Values::new();
    if let Ok(ref actual) = res {
        after.insert(id.to_owned(), actual.clone());
    }
    journal.finish(rev, after, res.is_ok())?;
    res
}

fn raw_layer_id(entry: &Entry) -> Option<String> {
    match entry.owner {
        Owner::NyxConfig(domain, key) | Owner::Hyprland(_, domain, key) => {
            Some(format!("{domain}.{key}"))
        }
        Owner::Notifications(_) | Owner::SystemManager(_) => None,
    }
}

fn find_by_raw_layer_id(raw_id: &str) -> Option<&'static Entry> {
    ENTRIES
        .iter()
        .find(|entry| raw_layer_id(entry).as_deref() == Some(raw_id))
}

pub fn normalize_id(id: &str) -> &str {
    if let Some(entry) = find(id) {
        return entry.id;
    }
    if let Some(entry) = find_by_raw_layer_id(id) {
        return entry.id;
    }
    id
}

pub fn parse_bundle(raw: &str) -> Result<Bundle> {
    ensure!(
        raw.len() <= portable::MAX_BUNDLE_BYTES,
        "Configuration bundle exceeds maximum size"
    );
    let bundle: Bundle = serde_json::from_str(raw).context("Invalid configuration bundle JSON")?;
    ensure!(
        bundle.version == BUNDLE_VERSION,
        "Unsupported configuration bundle version"
    );
    let mut normalized = BTreeMap::new();
    for (id, val) in bundle.values {
        let canon = normalize_id(&id).to_owned();
        if let Some(entry) = find(&canon) {
            ensure!(entry.portable, "Setting {canon} is not portable");
            validate_value(entry, &val)?;
        } else {
            portable::split_id(&canon)?;
        }
        normalized.insert(canon, val);
    }
    Ok(Bundle {
        version: BUNDLE_VERSION,
        values: normalized,
    })
}

pub async fn export_bundle(layers: &Layers, bus: Option<&Connection>) -> Result<Bundle> {
    let mut values = portable::export_user(layers)?.values;
    for entry in ENTRIES {
        if let Some(raw_id) = raw_layer_id(entry) {
            values.remove(&raw_id);
        }
    }
    for entry in ENTRIES.iter().filter(|e| e.portable) {
        if let Ok(v) = read_entry(layers, bus, entry).await {
            values.insert(entry.id.into(), v);
        }
    }
    Ok(Bundle {
        version: BUNDLE_VERSION,
        values,
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn apply_bundle(
    layers: &Layers,
    journal: &Journal,
    bus: Option<&Connection>,
    bundle: &Bundle,
    only: Option<&[String]>,
    dry_run: bool,
    expected: Option<&Values>,
    source: &str,
) -> Result<ApplyReport> {
    if let Some(expected_map) = expected {
        for (raw_id, want) in expected_map {
            let id = normalize_id(raw_id);
            let actual = if let Some(entry) = find(id) {
                read_entry(layers, bus, entry).await?
            } else {
                let user = portable::export_user(layers)?;
                user.values.get(id).cloned().unwrap_or(Value::Null)
            };
            ensure!(
                &actual == want,
                "Setting {id} changed locally while applying synchronized settings"
            );
        }
    }

    let mut registry_ids = Vec::new();
    let mut raw_portable = Vec::new();
    let filter: Option<BTreeSet<&str>> = only.map(|o| o.iter().map(|s| normalize_id(s)).collect());

    for (raw_id, val) in &bundle.values {
        let id = normalize_id(raw_id);
        if let Some(ref f) = filter
            && !f.contains(id)
        {
            continue;
        }
        if let Some(entry) = find(id) {
            ensure!(entry.portable, "Setting {id} is not portable");
            validate_value(entry, val)?;
            registry_ids.push((entry, val.clone()));
        } else {
            portable::split_id(id)?;
            if !val.is_null() {
                portable::json_to_toml(val)?;
            }
            raw_portable.push((id.to_owned(), val.clone()));
        }
    }

    if let Some(only_ids) = only {
        for raw_id in only_ids {
            let id = normalize_id(raw_id);
            ensure!(
                bundle.values.contains_key(raw_id) || bundle.values.contains_key(id),
                "Setting {id} is missing from the bundle"
            );
        }
    }

    let mut changed = Vec::new();
    let mut unchanged = Vec::new();
    let mut to_write = Vec::new();
    let mut raw_to_write = Vec::new();

    for (entry, target) in registry_ids {
        let current = read_entry(layers, bus, entry).await?;
        if current == target {
            unchanged.push(entry.id.to_owned());
        } else {
            changed.push(entry.id.to_owned());
            to_write.push((entry, target));
        }
    }

    if !raw_portable.is_empty() {
        let user_export = portable::export_user(layers)?.values;
        for (id, target) in raw_portable {
            let current = user_export.get(&id).cloned().unwrap_or(Value::Null);
            if current == target {
                unchanged.push(id);
            } else {
                changed.push(id.clone());
                raw_to_write.push((id, target));
            }
        }
    }

    if dry_run || (to_write.is_empty() && raw_to_write.is_empty()) {
        return Ok(ApplyReport {
            status: if dry_run { "preview" } else { "applied" },
            changed,
            unchanged,
            skipped: Vec::new(),
        });
    }

    let mut before = Values::new();
    for (entry, _) in &to_write {
        before.insert(entry.id.to_owned(), read_entry(layers, bus, entry).await?);
    }
    if !raw_to_write.is_empty() {
        let raw_ids: Vec<String> = raw_to_write.iter().map(|(id, _)| id.clone()).collect();
        before.extend(nyx_config::history::Journal::snapshot_ids(layers, &raw_ids)?);
    }
    let rev = journal.begin(source, before, None)?;
    let mut after = Values::new();
    let mut err: Option<anyhow::Error> = None;

    if !raw_to_write.is_empty() {
        let batch_res = (|| -> Result<()> {
            let mut by_domain: BTreeMap<&str, Vec<(&str, Option<toml::Value>)>> = BTreeMap::new();
            for (id, target) in &raw_to_write {
                let (domain, key) = portable::split_id(id)?;
                let next = if target.is_null() {
                    None
                } else {
                    Some(portable::json_to_toml(target)?)
                };
                by_domain.entry(domain).or_default().push((key, next));
            }
            for (domain, ops) in by_domain {
                layers.apply_batch(nyx_config::Layer::User, domain, &ops)?;
            }
            Ok(())
        })();
        match batch_res {
            Ok(()) => {
                let raw_ids: Vec<String> = raw_to_write.iter().map(|(id, _)| id.clone()).collect();
                if let Ok(snap) = nyx_config::history::Journal::snapshot_ids(layers, &raw_ids) {
                    after.extend(snap);
                }
            }
            Err(e) => err = Some(e),
        }
    }

    if err.is_none() {
        for (entry, target) in to_write {
            match write_entry(layers, bus, entry, &target).await {
                Ok(actual) => {
                    after.insert(entry.id.to_owned(), actual);
                }
                Err(e) => {
                    err = Some(e);
                    break;
                }
            }
        }
    }
    journal.finish(rev, after, err.is_none())?;
    if let Some(e) = err {
        return Err(e);
    }

    Ok(ApplyReport {
        status: "applied",
        changed,
        unchanged,
        skipped: Vec::new(),
    })
}

pub async fn reset_all(
    layers: &Layers,
    journal: &Journal,
    bus: Option<&Connection>,
) -> Result<Value> {
    let mut before = Values::new();
    let mut reset = Vec::new();
    for entry in ENTRIES.iter().filter(|e| e.owner.scope() == "user") {
        let cur = read_entry(layers, bus, entry).await?;
        let def = default_value(entry);
        if cur != def {
            before.insert(entry.id.to_owned(), cur);
            reset.push((entry, def));
        }
    }
    if reset.is_empty() {
        return Ok(json!({ "status": "unchanged", "reset": [] }));
    }
    let rev = journal.begin("reset-all", before, None)?;
    let mut after = Values::new();
    let mut reset_ids = Vec::new();
    let mut err: Option<anyhow::Error> = None;
    for (entry, def) in reset {
        match write_entry(layers, bus, entry, &def).await {
            Ok(actual) => {
                after.insert(entry.id.to_owned(), actual);
                reset_ids.push(entry.id);
            }
            Err(e) => {
                err = Some(e);
                break;
            }
        }
    }
    journal.finish(rev, after, err.is_none())?;
    if let Some(e) = err {
        return Err(e);
    }
    Ok(json!({ "status": "reset", "reset": reset_ids }))
}

pub async fn rollback(
    layers: &Layers,
    journal: &Journal,
    bus: Option<&Connection>,
    revision_id: u64,
    dry_run: bool,
) -> Result<nyx_config::history::RollbackReport> {
    let entries = journal.list()?;
    let target = entries
        .into_iter()
        .find(|entry| entry.revision == revision_id)
        .with_context(|| format!("Config revision {revision_id} not found"))?;
    ensure!(
        target.status == nyx_config::history::Status::Applied,
        "Only applied config revisions can be rolled back"
    );
    ensure!(
        !target.after.is_empty(),
        "Config revision {revision_id} recorded no changes"
    );

    let mut live = Values::new();
    let mut raw_ids: Vec<String> = Vec::new();
    let ids: Vec<String> = target.before.keys().cloned().collect();
    for id in &ids {
        let canon = normalize_id(id);
        if let Some(entry) = find(canon) {
            let current = read_entry(layers, bus, entry).await?;
            live.insert(id.to_string(), current);
        } else {
            raw_ids.push(id.to_string());
        }
    }
    if !raw_ids.is_empty() {
        live.extend(nyx_config::history::Journal::snapshot_ids(layers, &raw_ids)?);
    }

    for (id, recorded_after) in &target.after {
        let current = live.get(id).unwrap_or(&Value::Null);
        ensure!(
            current == recorded_after,
            "Setting {id} changed since revision {revision_id}; refusing silent overwrite"
        );
    }

    if dry_run {
        return Ok(nyx_config::history::RollbackReport {
            status: "preview",
            revision: revision_id,
            rollback_of: revision_id,
            restored: ids,
        });
    }

    let new_rev = journal.begin("rollback", live, Some(revision_id))?;
    let mut after = Values::new();
    let mut err: Option<anyhow::Error> = None;

    let mut raw_ops: BTreeMap<&str, Vec<(&str, Option<toml::Value>)>> = BTreeMap::new();
    for (id, before_val) in &target.before {
        let canon = normalize_id(id);
        if find(canon).is_none() {
            match portable::split_id(canon) {
                Ok((domain, key)) => {
                    let next = if before_val.is_null() {
                        Ok(None)
                    } else {
                        portable::json_to_toml(before_val).map(Some)
                    };
                    match next {
                        Ok(v) => raw_ops.entry(domain).or_default().push((key, v)),
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }
                Err(e) => {
                    err = Some(e);
                    break;
                }
            }
        }
    }

    if err.is_none() && !raw_ops.is_empty() {
        for (domain, ops) in raw_ops {
            if let Err(e) = layers.apply_batch(nyx_config::Layer::User, domain, &ops) {
                err = Some(e);
                break;
            }
        }
        if err.is_none()
            && !raw_ids.is_empty()
            && let Ok(snap) = nyx_config::history::Journal::snapshot_ids(layers, &raw_ids)
        {
            after.extend(snap);
        }
    }

    if err.is_none() {
        for (id, before_val) in &target.before {
            let canon = normalize_id(id);
            if let Some(entry) = find(canon) {
                match write_entry(layers, bus, entry, before_val).await {
                    Ok(actual) => {
                        after.insert(id.to_string(), actual);
                    }
                    Err(e) => {
                        err = Some(e);
                        break;
                    }
                }
            }
        }
    }

    journal.finish(new_rev, after, err.is_none())?;
    if let Some(e) = err {
        return Err(e);
    }

    Ok(nyx_config::history::RollbackReport {
        status: "rolled_back",
        revision: new_rev,
        rollback_of: revision_id,
        restored: ids,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_layers(dir: &std::path::Path) -> Layers {
        Layers {
            defaults: dir.join("defaults"),
            system: dir.join("system"),
            user: dir.join("user"),
        }
    }

    #[tokio::test]
    async fn registry_validates_writes_exports_and_applies_with_cas() {
        let dir = tempfile::tempdir().unwrap();
        let layers = test_layers(dir.path());
        let journal = Journal::at(dir.path().join("history.json"));

        // Invalid range rejected
        assert!(
            set_tracked(
                &layers,
                &journal,
                None,
                "shell.bar.height",
                "user",
                &json!(500),
                None,
                "test"
            )
            .await
            .is_err()
        );

        // Valid write succeeds and records history
        let actual = set_tracked(
            &layers,
            &journal,
            None,
            "shell.bar.height",
            "user",
            &json!(40),
            None,
            "test",
        )
        .await
        .unwrap();
        assert_eq!(actual, json!(40));
        let entries = journal.list().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].status, nyx_config::history::Status::Applied);
        assert_eq!(entries[1].status, nyx_config::history::Status::Failed);

        // Export captures it in v2 bundle
        let bundle = export_bundle(&layers, None).await.unwrap();
        assert_eq!(bundle.version, 2);
        assert_eq!(bundle.values.get("shell.bar.height"), Some(&json!(40)));
        assert!(!bundle.values.contains_key("system.hostname"));

        // CAS mismatch fails
        let mut expected = Values::new();
        expected.insert("shell.bar.height".into(), json!(32));
        let mut next_vals = BTreeMap::new();
        next_vals.insert("shell.bar.height".into(), json!(44));
        let next_bundle = Bundle {
            version: 2,
            values: next_vals,
        };
        assert!(
            apply_bundle(
                &layers,
                &journal,
                None,
                &next_bundle,
                None,
                false,
                Some(&expected),
                "sync"
            )
            .await
            .is_err()
        );

        // CAS match succeeds
        expected.insert("shell.bar.height".into(), json!(40));
        let rep = apply_bundle(
            &layers,
            &journal,
            None,
            &next_bundle,
            None,
            false,
            Some(&expected),
            "sync",
        )
        .await
        .unwrap();
        assert_eq!(rep.changed, vec!["shell.bar.height"]);
        let read = read_values(&layers, None, &["shell.bar.height".into()], "user")
            .await
            .unwrap();
        assert_eq!(read["values"]["shell.bar.height"], json!(44));
    }
}
