//! Region, application, input, and theme catalog helpers for Config1.

use crate::hypr;
use anyhow::{Context, Result};
use nyx_config::Layers;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
};
use tokio::process::Command;
use zbus::{Connection, Proxy};

const TIMEDATE: &str = "org.freedesktop.timedate1";
const LOCALE: &str = "org.freedesktop.locale1";

fn assignments(values: Vec<String>) -> BTreeMap<String, String> {
    values
        .into_iter()
        .filter_map(|v| v.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned())))
        .collect()
}

pub async fn region_clock() -> Result<Value> {
    let bus = Connection::system().await?;
    let timedate = Proxy::new(&bus, TIMEDATE, "/org/freedesktop/timedate1", TIMEDATE).await?;
    let timezone: String = timedate.get_property("Timezone").await?;
    let ntp: bool = timedate.get_property("NTP").await?;
    let can_ntp: bool = timedate.get_property("CanNTP").await?;
    let synced: bool = timedate.get_property("NTPSynchronized").await?;

    let locale_proxy = Proxy::new(&bus, LOCALE, "/org/freedesktop/locale1", LOCALE).await?;
    let locale_vals = assignments(
        locale_proxy
            .get_property::<Vec<String>>("Locale")
            .await
            .unwrap_or_default(),
    );

    Ok(json!({
        "timezone": timezone,
        "ntp": ntp,
        "canNtp": can_ntp,
        "synced": synced,
        "language": locale_vals.get("LANG").map(String::as_str).unwrap_or("C.UTF-8"),
        "formats": {
            "date": locale_vals.get("LC_TIME").map(String::as_str).unwrap_or(""),
            "number": locale_vals.get("LC_NUMERIC").map(String::as_str).unwrap_or(""),
        },
    }))
}

fn scan_zoneinfo(dir: &Path, prefix: &str, out: &mut BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if matches!(
            name.as_str(),
            "posix" | "right" | "Etc" | "SystemV" | "zone.tab" | "zone1970.tab" | "iso3166.tab" | "leapseconds" | "tzdata.zi" | "localtime"
        ) {
            continue;
        }
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if path.is_dir() {
            scan_zoneinfo(&path, &rel, out);
        } else if path.is_file() && rel.contains('/') {
            out.insert(rel);
        }
    }
}

async fn list_locales() -> Vec<String> {
    if let Ok(out) = Command::new("localectl")
        .arg("list-locales")
        .env("SYSTEMD_PAGER", "cat")
        .env("LC_ALL", "C")
        .output()
        .await
        && out.status.success()
    {
        let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.trim().to_owned())
            .collect();
        if !lines.is_empty() {
            return lines;
        }
    }
    if let Ok(out) = Command::new("locale").arg("-a").env("LC_ALL", "C").output().await
        && out.status.success()
    {
        return String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.trim().to_owned())
            .collect();
    }
    vec!["C.UTF-8".into()]
}

pub async fn region_catalog() -> Result<Value> {
    let zones = match Connection::system().await {
        Ok(bus) => match Proxy::new(&bus, TIMEDATE, "/org/freedesktop/timedate1", TIMEDATE).await {
            Ok(proxy) => proxy.call::<_, _, Vec<String>>("ListTimezones", &()).await.ok(),
            Err(_) => None,
        },
        Err(_) => None,
    }
    .unwrap_or_else(|| {
        let mut set = BTreeSet::new();
        for dir in [
            env::var_os("TZDIR").map(PathBuf::from),
            Some(PathBuf::from("/etc/zoneinfo")),
            Some(PathBuf::from("/usr/share/zoneinfo")),
        ]
        .into_iter()
        .flatten()
        {
            if dir.is_dir() {
                scan_zoneinfo(&dir, "", &mut set);
                if !set.is_empty() {
                    break;
                }
            }
        }
        set.into_iter().collect()
    });
    let locales = list_locales().await;
    Ok(json!({ "timezones": zones, "locales": locales }))
}

fn app_dirs() -> Vec<PathBuf> {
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
    dirs
}

#[derive(Debug, Clone)]
struct DesktopApp {
    id: String,
    label: String,
    categories: Vec<String>,
    mime_types: Vec<String>,
    show: bool,
}

fn parse_desktop_file(id: String, content: &str) -> Option<DesktopApp> {
    let mut in_entry = false;
    let mut kind = String::new();
    let mut name = None;
    let mut categories = Vec::new();
    let mut mime_types = Vec::new();
    let mut no_display = false;
    let mut hidden = false;

    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "Type" => kind = v.to_owned(),
            "Name" if name.is_none() => name = Some(v.to_owned()),
            "Categories" => {
                categories = v
                    .split(';')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            "MimeType" => {
                mime_types = v
                    .split(';')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            "NoDisplay" if v == "true" => no_display = true,
            "Hidden" if v == "true" => hidden = true,
            _ => {}
        }
    }

    if !kind.is_empty() && kind != "Application" {
        return None;
    }
    Some(DesktopApp {
        label: name.unwrap_or_else(|| id.clone()),
        id,
        categories,
        mime_types,
        show: !no_display && !hidden,
    })
}

fn scan_desktop_dirs(dirs: &[PathBuf]) -> Vec<DesktopApp> {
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
            if let Some(app) = parse_desktop_file(id.clone(), &content) {
                seen.insert(id, app);
            }
        }
    }
    let mut apps: Vec<DesktopApp> = seen.into_values().collect();
    apps.sort_by_key(|a| a.label.to_lowercase());
    apps
}

pub fn application_options_in(dirs: &[PathBuf], mime: &str) -> Vec<Value> {
    let apps = scan_desktop_dirs(dirs);
    apps.into_iter()
        .filter(|app| match mime {
            "TerminalEmulator" => app.categories.iter().any(|c| c == "TerminalEmulator"),
            "" => app.show,
            m => app.mime_types.iter().any(|t| t == m),
        })
        .map(|app| json!({ "id": app.id, "label": app.label }))
        .collect()
}

pub fn application_options(mime: &str) -> Value {
    Value::Array(application_options_in(&app_dirs(), mime))
}

pub fn parse_evdev_lst(text: &str) -> Vec<Value> {
    let mut in_layout = false;
    let mut layouts = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(section) = trimmed.strip_prefix('!') {
            in_layout = section.trim() == "layout";
            continue;
        }
        if !in_layout || trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let Some(code) = parts.next().filter(|s| !s.is_empty()) else {
            continue;
        };
        let label = parts.next().unwrap_or(code).trim();
        layouts.push(json!({ "id": code, "label": label }));
    }
    layouts
}

fn xkb_layouts() -> Vec<Value> {
    let candidates = [
        env::var_os("XKB_CONFIG_ROOT").map(|p| PathBuf::from(p).join("rules/evdev.lst")),
        Some(PathBuf::from("/run/current-system/sw/share/X11/xkb/rules/evdev.lst")),
        Some(PathBuf::from("/etc/X11/xkb/rules/evdev.lst")),
        Some(PathBuf::from("/usr/share/X11/xkb/rules/evdev.lst")),
    ];
    for path in candidates.into_iter().flatten() {
        if let Ok(text) = fs::read_to_string(&path) {
            let parsed = parse_evdev_lst(&text);
            if !parsed.is_empty() {
                return parsed;
            }
        }
    }
    vec![json!({ "id": "us", "label": "English (US)" })]
}

pub fn input_catalog() -> Value {
    let apps = application_options("");
    let layouts = xkb_layouts();
    let shortcuts = hypr::query("j/binds")
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(Value::is_array)
        .unwrap_or_else(|| json!([]));
    json!({
        "layouts": layouts,
        "apps": apps,
        "shortcuts": shortcuts,
    })
}

pub fn theme_snapshot(layers: &Layers) -> Result<Value> {
    if let Some(runtime) = env::var_os("XDG_RUNTIME_DIR") {
        let theme_file = PathBuf::from(runtime).join("nyx/theme/system.json");
        if let Ok(text) = fs::read_to_string(&theme_file)
            && let Ok(val) = serde_json::from_str::<Value>(&text)
        {
            return Ok(val);
        }
    }
    let table = layers
        .merged("appearance")
        .context("Failed to read appearance layer")?;
    let str_or = |k: &str, default: &str| -> String {
        table
            .get(k)
            .and_then(|v| v.as_str())
            .unwrap_or(default)
            .to_owned()
    };
    let font_str_or = |key: &str, default: &str| -> String {
        table
            .get("font")
            .and_then(|v| v.as_table())
            .and_then(|f| f.get(key))
            .and_then(|v| v.as_str())
            .unwrap_or(default)
            .to_owned()
    };
    Ok(json!({
        "theme": str_or("theme", "catppuccin-mocha"),
        "icons": str_or("icons", "Umbra"),
        "fonts": {
            "interface": font_str_or("interface", ""),
            "monospace": font_str_or("monospace", ""),
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn scans_desktop_applications_and_filters() {
        let tmp = TempDir::new().unwrap();
        let apps = tmp.path().join("applications");
        fs::create_dir_all(&apps).unwrap();
        fs::write(
            apps.join("foot.desktop"),
            "[Desktop Entry]\nType=Application\nName=Foot\nCategories=System;TerminalEmulator;\n",
        )
        .unwrap();
        fs::write(
            apps.join("hidden.desktop"),
            "[Desktop Entry]\nType=Application\nName=Hidden\nNoDisplay=true\nMimeType=text/plain;\n",
        )
        .unwrap();

        let visible = application_options_in(std::slice::from_ref(&apps), "");
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0]["id"], "foot.desktop");

        let terms = application_options_in(std::slice::from_ref(&apps), "TerminalEmulator");
        assert_eq!(terms.len(), 1);
        assert_eq!(terms[0]["label"], "Foot");

        let text = application_options_in(&[apps], "text/plain");
        assert_eq!(text.len(), 1);
        assert_eq!(text[0]["id"], "hidden.desktop");
    }

    #[test]
    fn parses_xkb_evdev_lst_layouts() {
        let sample = "! model\n  pc104  Generic 104-key PC\n! layout\n  us  English (US)\n  de  German\n! variant\n  intl us: English (intl.)\n";
        let layouts = parse_evdev_lst(sample);
        assert_eq!(layouts.len(), 2);
        assert_eq!(layouts[0]["id"], "us");
        assert_eq!(layouts[1]["label"], "German");
    }
}
