//! Session & system D-Bus event relays emitting `Changed(topics)` and cleaning up dead callers.

use crate::{OBJECT, SERVICE, audio_events::AudioWatcher, sampling::Sampler};
use futures_util::StreamExt;
use std::{collections::HashMap, sync::Arc, time::Duration};
use zbus::{
    Connection, MatchRule, MessageStream, Proxy,
    connection::Builder,
    message::Type,
    proxy::MethodFlags,
    zvariant::OwnedValue,
};

async fn emit(bus: &Connection, topics: &[&str]) {
    let owned: Vec<String> = topics.iter().map(|s| (*s).to_owned()).collect();
    let _ = bus
        .emit_signal(None::<()>, OBJECT, SERVICE, "Changed", &(owned,))
        .await;
}

async fn subscribe_units(bus: &Connection) {
    if let Ok(proxy) = Proxy::new(
        bus,
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
    )
    .await
    {
        let _ = proxy
            .call_with_flags::<_, _, ()>("Subscribe", MethodFlags::NoAutoStart.into(), &())
            .await;
    }
}

async fn interface_stream(bus: &Connection, interface: &str) -> Option<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(interface)
        .ok()?
        .build();
    MessageStream::for_match_rule(rule, bus, Some(64)).await.ok()
}

pub fn spawn(bus: Connection, sampler: Arc<Sampler>, audio: Arc<AudioWatcher>) {
    let session_bus = bus.clone();
    tokio::spawn(async move {
        let mut streams = Vec::new();
        for iface in ["org.freedesktop.DBus", "org.freedesktop.systemd1.Manager"] {
            if let Some(s) = interface_stream(&session_bus, iface).await {
                streams.push(s);
            }
        }
        if streams.is_empty() {
            return;
        }
        let mut stream = futures_util::stream::select_all(streams);
        subscribe_units(&session_bus).await;
        while let Some(Ok(message)) = stream.next().await {
            let header = message.header();
            let interface = header.interface().map(|v| v.as_str());
            let member = header.member().map(|v| v.as_str());
            match (interface, member) {
                (Some("org.freedesktop.DBus"), Some("NameOwnerChanged")) => {
                    if let Ok((name, _, new)) =
                        message.body().deserialize::<(String, String, String)>()
                    {
                        if new.is_empty() && name.starts_with(':') {
                            audio.remove(&name);
                            sampler.remove(&name);
                        } else if matches!(
                            name.as_str(),
                            "org.freedesktop.systemd1" | "org.PulseAudio1"
                        ) {
                            if name == "org.freedesktop.systemd1" && !new.is_empty() {
                                subscribe_units(&session_bus).await;
                            }
                            emit(
                                &session_bus,
                                if name == "org.freedesktop.systemd1" {
                                    &["user-services"]
                                } else {
                                    &["audio"]
                                },
                            )
                            .await;
                        }
                    }
                }
                (
                    Some("org.freedesktop.systemd1.Manager"),
                    Some("JobRemoved" | "UnitNew" | "UnitRemoved"),
                ) => {
                    emit(&session_bus, &["user-services", "health"]).await;
                }
                _ => {}
            }
        }
    });

    let deliver = bus;
    tokio::spawn(async move {
        let Ok(system) = Builder::system()
            .map(|b| b.method_timeout(Duration::from_secs(2)))
        else {
            return;
        };
        let Ok(system) = system.build().await else {
            return;
        };
        let mut streams = Vec::new();
        for iface in [
            "org.freedesktop.DBus",
            "org.freedesktop.DBus.Properties",
            "org.freedesktop.DBus.ObjectManager",
            "org.freedesktop.NetworkManager",
            "org.freedesktop.NetworkManager.Settings.Connection",
            "org.freedesktop.systemd1.Manager",
            "org.freedesktop.UPower",
            "org.freedesktop.login1.Manager",
        ] {
            if let Some(s) = interface_stream(&system, iface).await {
                streams.push(s);
            }
        }
        if streams.is_empty() {
            return;
        }
        let mut stream = futures_util::stream::select_all(streams);
        subscribe_units(&system).await;
        while let Some(Ok(message)) = stream.next().await {
            let header = message.header();
            let interface = header.interface().map(|v| v.as_str()).unwrap_or("");
            let member = header.member().map(|v| v.as_str()).unwrap_or("");
            let path = header.path().map(|v| v.as_str()).unwrap_or("");
            let topics: &[&str] = match (interface, member) {
                ("org.freedesktop.DBus", "NameOwnerChanged") => {
                    let Ok((name, _, _)) = message.body().deserialize::<(String, String, String)>()
                    else {
                        continue;
                    };
                    match name.as_str() {
                        "org.freedesktop.NetworkManager" => &["network"],
                        "org.bluez" => &["bluetooth", "peripherals"],
                        "org.freedesktop.UDisks2" => &["storage"],
                        "org.freedesktop.UPower" => &["battery"],
                        "net.hadess.PowerProfiles" => &["power"],
                        "org.freedesktop.login1" => &["session"],
                        _ => continue,
                    }
                }
                ("org.freedesktop.DBus.Properties", "PropertiesChanged") => {
                    let Ok((source, changed, invalidated)) = message
                        .body()
                        .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                    else {
                        continue;
                    };
                    let has = |prop: &str| {
                        changed.contains_key(prop) || invalidated.iter().any(|k| k == prop)
                    };
                    match source.as_str() {
                        "org.freedesktop.hostname1" => &["os"],
                        "org.freedesktop.UPower" | "org.freedesktop.UPower.Device" => &["battery"],
                        "net.hadess.PowerProfiles" => &["power"],
                        "org.freedesktop.NetworkManager"
                        | "org.freedesktop.NetworkManager.Device" => &["network"],
                        "org.freedesktop.login1.Session" => &["session"],
                        "org.freedesktop.systemd1.Manager"
                            if has("NFailedUnits") || has("SystemState") =>
                        {
                            &["services", "health"]
                        }
                        "org.bluez.Device1" if has("Connected") => &["bluetooth", "peripherals"],
                        "org.bluez.Adapter1" => &["bluetooth"],
                        s if s.starts_with("org.freedesktop.UDisks2.") => &["storage"],
                        _ => continue,
                    }
                }
                ("org.freedesktop.NetworkManager.Settings.Connection", "Updated" | "Removed")
                | ("org.freedesktop.NetworkManager", "DeviceAdded" | "DeviceRemoved") => {
                    &["network"]
                }
                (
                    "org.freedesktop.systemd1.Manager",
                    "JobRemoved" | "UnitNew" | "UnitRemoved",
                ) => &["services", "health"],
                ("org.freedesktop.UPower", "DeviceAdded" | "DeviceRemoved") => &["battery"],
                (
                    "org.freedesktop.login1.Manager",
                    "PrepareForSleep" | "PrepareForShutdown" | "SessionNew" | "SessionRemoved",
                ) => &["session"],
                (
                    "org.freedesktop.DBus.ObjectManager",
                    "InterfacesAdded" | "InterfacesRemoved",
                ) if path.starts_with("/org/freedesktop/UDisks2") => &["storage", "peripherals"],
                (
                    "org.freedesktop.DBus.ObjectManager",
                    "InterfacesAdded" | "InterfacesRemoved",
                ) if path.starts_with("/org/bluez") => &["bluetooth", "peripherals"],
                _ => continue,
            };
            emit(&deliver, topics).await;
        }
    });
}
