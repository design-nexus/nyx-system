//! nyx-sysinfod: demand-driven telemetry, health, diagnostics, service control, and desktop-page D-Bus service.

mod audio_events;
mod desktop_actions;
mod desktop_pages;
mod events;
mod linux;
mod native;
mod probes;
mod production_services;
mod sampling;
mod services;

use anyhow::{Result, anyhow};
use futures_util::future::{join, join_all};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, OnceLock},
};
use zbus::{
    Connection,
    connection::Builder,
    fdo,
    message::Header,
    object_server::SignalEmitter,
};

pub const SERVICE: &str = "io.github.design_nexus.nyx.SystemInfo1";
pub const OBJECT: &str = "/io/github/design_nexus/nyx/SystemInfo1";

const TOPICS: &[&str] = &[
    "os",
    "hardware",
    "metrics",
    "storage",
    "battery",
    "power",
    "network",
    "bluetooth",
    "audio",
    "displays",
    "sensors",
    "peripherals",
    "session",
    "services",
    "user-services",
    "health",
    "updates",
];

#[derive(Default)]
struct State {
    identity: OnceLock<Map<String, Value>>,
    hardware: OnceLock<Map<String, Value>>,
    hyprland: tokio::sync::OnceCell<String>,
    sampler: Arc<sampling::Sampler>,
    audio: Arc<audio_events::AudioWatcher>,
}

struct SystemInfoService {
    inner: Arc<State>,
}

fn failure(error: anyhow::Error) -> fdo::Error {
    fdo::Error::Failed(format!("{error:#}"))
}

impl SystemInfoService {
    async fn os(&self) -> Map<String, Value> {
        let mut values = self.inner.identity.get_or_init(linux::os).clone();
        let hostname = linux::read_trimmed("/proc/sys/kernel/hostname");
        if !hostname.is_empty() {
            values.insert("computer".into(), json!(hostname));
        }
        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
            && let Ok(ver) = self
                .inner
                .hyprland
                .get_or_try_init(|| async {
                    probes::hyprland_version()
                        .await
                        .ok_or_else(|| anyhow!("no hyprland version"))
                })
                .await
        {
            values.insert("hyprland".into(), json!(ver));
        }
        values
    }

    async fn health(&self, user: &Connection) -> Map<String, Value> {
        let system = async {
            let bus = native::system_bus().await?;
            native::services(&bus, true).await
        };
        let (system, session) = join(system, native::services(user, true)).await;
        let mut values = Map::new();
        for (prefix, state) in [("system", system), ("user", session)] {
            values.insert(format!("{prefix}Available"), json!(state.is_ok()));
            if let Ok(state) = state {
                if let Some(name) = state.get("state") {
                    values.insert(format!("{prefix}State"), name.clone());
                }
                if let Some(count) = state.get("failedUnits") {
                    values.insert(format!("{prefix}FailedCount"), count.clone());
                }
                if let Some(units) = state.get("units") {
                    values.insert(format!("{prefix}FailedUnits"), units.clone());
                }
            }
        }
        values
    }

    async fn topic(&self, user: &Connection, topic: &str) -> Result<Map<String, Value>> {
        Ok(match topic {
            "os" => self.os().await,
            "hardware" => {
                let mut values = self.inner.hardware.get_or_init(linux::hardware).clone();
                values.insert("gpus".into(), Value::Array(linux::gpus()));
                values
            }
            "metrics" => tokio::task::spawn_blocking(linux::metrics).await?,
            "sensors" => {
                let temps = tokio::task::spawn_blocking(linux::temperatures).await?;
                let mut map = Map::new();
                map.insert("temperatures".into(), Value::Array(temps));
                map
            }
            "peripherals" => {
                let usb = tokio::task::spawn_blocking(linux::usb_devices).await?;
                let mut map = Map::new();
                map.insert("usb".into(), Value::Array(usb));
                map
            }
            "storage" => {
                let mut values = tokio::task::spawn_blocking(linux::filesystems).await?;
                let devices = async {
                    let bus = native::system_bus().await?;
                    native::storage(&bus).await
                }
                .await;
                values.insert("deviceInventoryAvailable".into(), json!(devices.is_ok()));
                if let Ok(devices) = devices {
                    values.extend(devices);
                }
                values
            }
            "displays" => probes::displays().await?,
            "audio" => probes::audio().await?,
            "updates" => probes::updates().await?,
            "health" => self.health(user).await,
            "user-services" => native::services(user, false).await?,
            other => {
                let bus = native::system_bus().await?;
                match other {
                    "battery" => native::battery(&bus).await?,
                    "power" => native::power(&bus).await?,
                    "network" => native::network(&bus).await?,
                    "bluetooth" => native::bluetooth(&bus).await?,
                    "session" => native::session(&bus).await?,
                    "services" => native::services(&bus, false).await?,
                    _ => return Err(anyhow!("Unknown SystemInfo1 topic {other}")),
                }
            }
        })
    }

    async fn collect_snapshot(
        &self,
        topics: Vec<String>,
        user: &Connection,
    ) -> fdo::Result<(BTreeMap<String, Value>, BTreeMap<String, String>)> {
        if topics.len() > TOPICS.len() {
            return Err(fdo::Error::InvalidArgs("Too many SystemInfo1 topics".into()));
        }
        let wanted: HashSet<String> = if topics.is_empty() {
            TOPICS.iter().map(|t| (*t).to_owned()).collect()
        } else {
            topics.into_iter().collect()
        };
        if let Some(unknown) = wanted.iter().find(|t| !TOPICS.contains(&t.as_str())) {
            return Err(fdo::Error::InvalidArgs(format!(
                "Unknown SystemInfo1 topic {unknown}"
            )));
        }
        let replies = join_all(wanted.into_iter().map(|topic| async move {
            let res = self.topic(user, &topic).await;
            (topic, res)
        }))
        .await;
        let mut values = BTreeMap::new();
        let mut unavailable = BTreeMap::new();
        for (topic, res) in replies {
            match res {
                Ok(map) => {
                    values.insert(topic, Value::Object(map));
                }
                Err(err) => {
                    unavailable.insert(topic, format!("{err:#}"));
                }
            }
        }
        Ok((values, unavailable))
    }
}

#[zbus::interface(name = "io.github.design_nexus.nyx.SystemInfo1")]
impl SystemInfoService {
    async fn info(&self) -> fdo::Result<String> {
        let os = self.os().await;
        let hw = self.inner.hardware.get_or_init(linux::hardware).clone();
        let fs = tokio::task::spawn_blocking(linux::filesystems)
            .await
            .unwrap_or_default();
        Ok(json!({
            "os": os,
            "hardware": hw,
            "gpus": linux::gpus(),
            "storage": fs,
        })
        .to_string())
    }

    async fn overview(&self, #[zbus(connection)] user: &Connection) -> fdo::Result<String> {
        let os = self.os().await;
        let hw = self.inner.hardware.get_or_init(linux::hardware).clone();
        let (metrics, fs) =
            tokio::task::spawn_blocking(|| (linux::metrics(), linux::filesystems()))
                .await
                .unwrap_or_default();
        let health = self.health(user).await;
        let updates = probes::updates().await.unwrap_or_default();
        let (battery, power, network) = match native::system_bus().await {
            Ok(bus) => futures_util::future::join3(
                native::battery(&bus),
                native::power(&bus),
                native::network(&bus),
            )
            .await,
            Err(e) => (
                Err(anyhow!("{e:#}")),
                Err(anyhow!("{e:#}")),
                Err(anyhow!("{e:#}")),
            ),
        };
        Ok(json!({
            "os": os,
            "hardware": hw,
            "metrics": metrics,
            "storage": fs,
            "health": health,
            "updates": updates,
            "battery": battery.ok(),
            "power": power.ok(),
            "network": network.ok(),
            "flatpakAvailable": desktop_pages::in_path("flatpak"),
        })
        .to_string())
    }

    fn topics(&self) -> Vec<String> {
        TOPICS.iter().map(|t| (*t).to_owned()).collect()
    }

    async fn snapshot(
        &self,
        topics: Vec<String>,
        #[zbus(connection)] user: &Connection,
    ) -> fdo::Result<String> {
        let (values, unavailable) = self.collect_snapshot(topics, user).await?;
        Ok(json!({ "values": values, "unavailable": unavailable }).to_string())
    }

    async fn diagnostics(
        &self,
        unit: String,
        lines: u32,
        #[zbus(connection)] user: &Connection,
    ) -> fdo::Result<String> {
        let lines = if lines == 0 { 30 } else { lines.clamp(1, 200) };
        let (report, journal, crashes) = futures_util::future::join3(
            self.collect_snapshot(vec!["health".into(), "updates".into()], user),
            probes::journal(&unit, false, lines),
            probes::journal("", true, lines),
        )
        .await;
        let (mut values, mut unavailable) = report?;
        for (name, res) in [("journal", journal), ("crashes", crashes)] {
            match res {
                Ok(data) => {
                    values.insert(name.into(), Value::Object(data));
                }
                Err(err) => {
                    unavailable.insert(name.into(), format!("{err:#}"));
                }
            }
        }
        let mut identity = self.os().await;
        identity.remove("computer");
        values.insert("os".into(), Value::Object(identity));
        Ok(json!({ "values": values, "unavailable": unavailable }).to_string())
    }

    fn subscribe_metrics(
        &self,
        interval_ms: u32,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<bool> {
        let caller = header
            .sender()
            .ok_or_else(|| fdo::Error::AccessDenied("A session-bus caller is required".into()))?;
        self.inner
            .sampler
            .set(caller.to_string(), interval_ms)
            .map(|_| true)
            .ok_or_else(|| fdo::Error::LimitsExceeded("Too many metrics subscribers".into()))
    }

    fn watch_audio(
        &self,
        enable: bool,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<bool> {
        let caller = header
            .sender()
            .ok_or_else(|| fdo::Error::AccessDenied("A session-bus caller is required".into()))?;
        if !self.inner.audio.set(caller.to_string(), enable) {
            return Err(fdo::Error::LimitsExceeded(
                "Too many audio event subscribers".into(),
            ));
        }
        Ok(true)
    }

    async fn service_catalog(&self, #[zbus(connection)] user: &Connection) -> fdo::Result<String> {
        services::catalog(user).await.map_err(failure)
    }

    async fn run_service(
        &self,
        scope: String,
        unit: String,
        action: String,
    ) -> fdo::Result<String> {
        services::run(&scope, &unit, &action)
            .await
            .map_err(failure)
    }

    async fn desktop_page(
        &self,
        section: String,
        #[zbus(connection)] user: &Connection,
    ) -> fdo::Result<String> {
        let res = match section.as_str() {
            "online" => production_services::online(user).await,
            "core" | "agents" | "assistant" => production_services::snapshot(&section).await,
            _ => desktop_pages::snapshot(&section, user).await,
        };
        res.map(|v| v.to_string()).map_err(failure)
    }

    async fn desktop_action(&self, action: String, args: Vec<String>) -> fdo::Result<()> {
        let res = match action.as_str() {
            "user-create" | "user-picture" => {
                desktop_actions::accounts_action(&action, &args).await
            }
            "share-unmount" if args.len() == 1 => {
                let target = args[0].clone();
                let shares = tokio::task::spawn_blocking(desktop_pages::shares)
                    .await
                    .map_err(|e| failure(e.into()))?;
                if shares.iter().any(|s| s["id"] == target) {
                    tokio::task::spawn_blocking(move || {
                        desktop_pages::run_cmd("umount", &["--", &target])
                    })
                    .await
                    .map_err(|e| failure(e.into()))?
                    .map(|_| ())
                } else {
                    Err(anyhow!("This share is not mounted"))
                }
            }
            "hibernate" if args.is_empty() => desktop_actions::login("hibernate").await.map(|_| ()),
            _ => tokio::task::spawn_blocking(move || desktop_actions::run(&action, &args))
                .await
                .map_err(|e| failure(e.into()))?,
        };
        res.map_err(failure)
    }

    async fn print_test_page(&self, printer: String) -> fdo::Result<()> {
        desktop_pages::test_page(&printer).await.map_err(failure)
    }

    #[zbus(signal)]
    async fn metrics_sample(emitter: &SignalEmitter<'_>, payload: String) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn changed(emitter: &SignalEmitter<'_>, topics: Vec<String>) -> zbus::Result<()>;
}

#[tokio::main]
async fn main() -> Result<()> {
    let state = Arc::new(State::default());
    let service = SystemInfoService {
        inner: state.clone(),
    };
    let connection = Builder::session()?
        .name(SERVICE)?
        .serve_at(OBJECT, service)?
        .build()
        .await?;

    state.sampler.clone().spawn(connection.clone());
    state.audio.clone().spawn(connection.clone());
    events::spawn(connection, state.sampler.clone(), state.audio.clone());

    tokio::signal::ctrl_c().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_printer_and_journal_filters() {
        assert!(desktop_pages::valid_printer_name("HP_LaserJet-1"));
        assert!(!desktop_pages::valid_printer_name("bad/printer"));
        assert!(probes::valid_unit_filter("nyx-configd.service"));
        assert!(!probes::valid_unit_filter("bad unit;rm"));
    }
}
