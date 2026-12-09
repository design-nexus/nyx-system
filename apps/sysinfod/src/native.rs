//! Native system-bus and systemd1 queries over zbus.

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use std::{collections::HashMap, time::Duration};
use tokio::sync::OnceCell;
use zbus::{
    Connection, Proxy,
    connection::Builder,
    proxy::MethodFlags,
    zvariant::{OwnedObjectPath, OwnedValue},
};

const TIMEOUT: Duration = Duration::from_secs(2);
const NM: &str = "org.freedesktop.NetworkManager";
const UPOWER: &str = "org.freedesktop.UPower";
const PPD: &str = "net.hadess.PowerProfiles";
const SYSTEMD: &str = "org.freedesktop.systemd1";

pub type PropMap = HashMap<String, OwnedValue>;
type Objects = HashMap<OwnedObjectPath, HashMap<String, PropMap>>;

pub type UnitTuple = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);

pub async fn system_bus() -> Result<Connection> {
    static BUS: OnceCell<Connection> = OnceCell::const_new();
    let bus = BUS
        .get_or_try_init(|| async { Builder::system()?.method_timeout(TIMEOUT).build().await })
        .await?;
    Ok(bus.clone())
}

async fn properties(bus: &Connection, service: &str, path: &str, interface: &str) -> Result<PropMap> {
    let proxy = Proxy::new(bus, service, path, "org.freedesktop.DBus.Properties").await?;
    Ok(proxy.call("GetAll", &(interface,)).await?)
}

fn get<T: TryFrom<OwnedValue>>(map: &PropMap, key: &str) -> Option<T> {
    T::try_from(map.get(key)?.try_clone().ok()?).ok()
}

fn owned_to_json(val: &OwnedValue) -> Value {
    match &**val {
        zbus::zvariant::Value::Bool(v) => json!(v),
        zbus::zvariant::Value::Str(v) => json!(v.as_str()),
        zbus::zvariant::Value::U64(v) => json!(v),
        zbus::zvariant::Value::I64(v) => json!(v),
        zbus::zvariant::Value::U32(v) => json!(v),
        zbus::zvariant::Value::I32(v) => json!(v),
        zbus::zvariant::Value::U16(v) => json!(v),
        zbus::zvariant::Value::I16(v) => json!(v),
        zbus::zvariant::Value::U8(v) => json!(v),
        zbus::zvariant::Value::F64(v) => json!(v),
        zbus::zvariant::Value::ObjectPath(v) => json!(v.as_str()),
        _ => Value::Null,
    }
}

fn select(input: &PropMap, fields: &[(&str, &str)]) -> Map<String, Value> {
    let mut out = Map::new();
    for (native, name) in fields {
        if let Some(v) = input.get(*native) {
            let j = owned_to_json(v);
            if !j.is_null() {
                out.insert((*name).to_owned(), j);
            }
        }
    }
    out
}

async fn objects(bus: &Connection, destination: &str, root: &str) -> Result<Objects> {
    let proxy = Proxy::new(bus, destination, root, "org.freedesktop.DBus.ObjectManager").await?;
    Ok(proxy.call("GetManagedObjects", &()).await?)
}

pub async fn network(bus: &Connection) -> Result<Map<String, Value>> {
    let path = "/org/freedesktop/NetworkManager";
    let native = properties(bus, NM, path, NM).await?;
    let devices: Vec<OwnedObjectPath> = get(&native, "Devices").unwrap_or_default();
    let mut values = select(
        &native,
        &[
            ("State", "state"),
            ("Connectivity", "connectivity"),
            ("NetworkingEnabled", "enabled"),
            ("WirelessEnabled", "wifiEnabled"),
            ("WirelessHardwareEnabled", "wifiHardwareEnabled"),
            ("PrimaryConnectionType", "primaryType"),
            ("Metered", "metered"),
        ],
    );
    let mut results = Vec::new();
    for device in devices.into_iter().take(128) {
        if let Ok(props) = properties(
            bus,
            NM,
            device.as_str(),
            "org.freedesktop.NetworkManager.Device",
        )
        .await
        {
            results.push(Value::Object(select(
                &props,
                &[
                    ("Interface", "name"),
                    ("DeviceType", "type"),
                    ("State", "state"),
                    ("Managed", "managed"),
                ],
            )));
        }
    }
    values.insert("devices".into(), Value::Array(results));
    Ok(values)
}

pub async fn battery(bus: &Connection) -> Result<Map<String, Value>> {
    let native = properties(bus, UPOWER, "/org/freedesktop/UPower", UPOWER).await?;
    let mut values = select(
        &native,
        &[
            ("OnBattery", "onBattery"),
            ("LidIsPresent", "lidPresent"),
            ("LidIsClosed", "lidClosed"),
        ],
    );
    let display = properties(
        bus,
        UPOWER,
        "/org/freedesktop/UPower/devices/DisplayDevice",
        "org.freedesktop.UPower.Device",
    )
    .await?;
    let present = get::<bool>(&display, "IsPresent").unwrap_or(false);
    values.insert("present".into(), json!(present));
    if present {
        values.extend(select(
            &display,
            &[
                ("Type", "type"),
                ("State", "state"),
                ("Percentage", "percent"),
                ("Energy", "energyWh"),
                ("EnergyFull", "energyFullWh"),
                ("EnergyRate", "powerW"),
                ("TimeToEmpty", "timeToEmptySeconds"),
                ("TimeToFull", "timeToFullSeconds"),
            ],
        ));
    }
    Ok(values)
}

pub async fn power(bus: &Connection) -> Result<Map<String, Value>> {
    let native = properties(bus, PPD, "/net/hadess/PowerProfiles", PPD).await?;
    let profiles: Vec<PropMap> = get(&native, "Profiles").unwrap_or_default();
    let mut values = select(
        &native,
        &[
            ("ActiveProfile", "profile"),
            ("PerformanceDegraded", "degraded"),
        ],
    );
    let names: Vec<_> = profiles
        .iter()
        .filter_map(|profile| get::<String>(profile, "Profile"))
        .collect();
    values.insert("profiles".into(), json!(names));
    Ok(values)
}

pub async fn bluetooth(bus: &Connection) -> Result<Map<String, Value>> {
    let mut adapters = Vec::new();
    let mut devices = Vec::new();
    let mut objs: Vec<_> = objects(bus, "org.bluez", "/").await?.into_iter().collect();
    objs.sort_by(|(l, _), (r, _)| l.cmp(r));
    for (_, interfaces) in objs {
        if let Some(adapter) = interfaces.get("org.bluez.Adapter1") {
            adapters.push(Value::Object(select(
                adapter,
                &[
                    ("Name", "name"),
                    ("Powered", "powered"),
                    ("Discovering", "discovering"),
                ],
            )));
        }
        if let Some(device) = interfaces.get("org.bluez.Device1")
            && get::<bool>(device, "Connected") == Some(true)
        {
            devices.push(Value::Object(select(
                device,
                &[
                    ("Alias", "name"),
                    ("Icon", "icon"),
                    ("Paired", "paired"),
                    ("Connected", "connected"),
                ],
            )));
        }
    }
    let mut values = Map::new();
    values.insert("adapters".into(), Value::Array(adapters));
    values.insert("connected".into(), Value::Array(devices));
    Ok(values)
}

pub async fn storage(bus: &Connection) -> Result<Map<String, Value>> {
    let mut objs: Vec<_> = objects(bus, "org.freedesktop.UDisks2", "/org/freedesktop/UDisks2")
        .await?
        .into_iter()
        .collect();
    objs.sort_by(|(l, _), (r, _)| l.cmp(r));
    let mut drives = Vec::new();
    let mut devices = Vec::new();
    for (path, interfaces) in objs {
        if let Some(drive) = interfaces.get("org.freedesktop.UDisks2.Drive") {
            drives.push(Value::Object(select(
                drive,
                &[
                    ("Vendor", "vendor"),
                    ("Model", "model"),
                    ("Size", "sizeBytes"),
                    ("Removable", "removable"),
                    ("MediaAvailable", "mediaAvailable"),
                    ("ConnectionBus", "bus"),
                ],
            )));
        }
        if let Some(block) = interfaces.get("org.freedesktop.UDisks2.Block")
            && !get::<bool>(block, "HintIgnore").unwrap_or(false)
        {
            let id = path.as_str().rsplit('/').next().unwrap_or_default();
            let mut device = select(
                block,
                &[
                    ("IdType", "filesystem"),
                    ("Size", "sizeBytes"),
                    ("HintSystem", "system"),
                ],
            );
            device.insert("name".into(), json!(id));
            if let Some(fs) = interfaces.get("org.freedesktop.UDisks2.Filesystem") {
                let mounts: Vec<Vec<u8>> = get(fs, "MountPoints").unwrap_or_default();
                device.insert("mounted".into(), json!(!mounts.is_empty()));
            }
            devices.push(Value::Object(device));
        }
    }
    let mut values = Map::new();
    values.insert("drives".into(), Value::Array(drives));
    values.insert("devices".into(), Value::Array(devices));
    Ok(values)
}

pub async fn session(bus: &Connection) -> Result<Map<String, Value>> {
    let uid = unsafe { libc::geteuid() };
    let manager = Proxy::new(
        bus,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await?;
    let user_path: OwnedObjectPath = manager
        .call("GetUser", &(uid,))
        .await
        .context("Failed to look up login1 user")?;
    let user_props = properties(
        bus,
        "org.freedesktop.login1",
        user_path.as_str(),
        "org.freedesktop.login1.User",
    )
    .await?;
    let mut values = select(&user_props, &[("Name", "user"), ("State", "state")]);
    if let Some((_, session_path)) = get::<(String, OwnedObjectPath)>(&user_props, "Display") {
        let sess_props = properties(
            bus,
            "org.freedesktop.login1",
            session_path.as_str(),
            "org.freedesktop.login1.Session",
        )
        .await?;
        values.extend(select(
            &sess_props,
            &[
                ("Id", "sessionId"),
                ("Type", "type"),
                ("Class", "class"),
                ("Active", "active"),
                ("LockedHint", "locked"),
            ],
        ));
    }
    Ok(values)
}

pub async fn services(bus: &Connection, failed_only: bool) -> Result<Map<String, Value>> {
    let path = "/org/freedesktop/systemd1";
    let interface = "org.freedesktop.systemd1.Manager";
    let proxy = Proxy::new(bus, SYSTEMD, path, interface).await?;
    let states: &[&str] = if failed_only { &["failed"] } else { &[] };
    let patterns: &[&str] = &["*.service", "*.scope", "*.mount", "*.socket", "*.timer"];
    let units: Vec<UnitTuple> = proxy
        .call_with_flags(
            "ListUnitsByPatterns",
            MethodFlags::NoAutoStart.into(),
            &(states, patterns),
        )
        .await?
        .unwrap_or_default();
    let manager_props = properties(bus, SYSTEMD, path, interface).await?;
    let mut values = select(
        &manager_props,
        &[("SystemState", "state"), ("NFailedUnits", "failedUnits")],
    );
    let mut items = Vec::new();
    for (unit, label, load, active, sub, ..) in units.into_iter().take(256) {
        items.push(json!({
            "unit": unit,
            "label": label,
            "load": load,
            "active": active,
            "subState": sub,
        }));
    }
    values.insert("units".into(), Value::Array(items));
    Ok(values)
}
