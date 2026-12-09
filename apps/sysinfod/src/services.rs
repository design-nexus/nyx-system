//! Systemd unit catalog and lifecycle control over systemd1 D-Bus.

use crate::native::{self, UnitTuple};
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, future};
use serde::Serialize;
use std::{collections::BTreeMap, path::Path, time::Duration};
use zbus::{Connection, Proxy, connection::Builder, proxy::MethodFlags, zvariant::OwnedObjectPath};

const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const SERVICE: &str = "org.freedesktop.systemd1";
const PATH: &str = "/org/freedesktop/systemd1";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    unit: String,
    label: String,
    scope: &'static str,
    active: String,
    sub_state: String,
    startup: String,
    load: String,
}

pub fn manageable(unit: &str) -> bool {
    !unit.is_empty()
        && unit.len() <= 255
        && unit.ends_with(".service")
        && !unit.ends_with("@.service")
        && unit
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-:@".contains(&byte))
}

async fn manager(bus: &Connection) -> Result<Proxy<'static>> {
    Ok(Proxy::new_owned(bus.clone(), SERVICE, PATH, MANAGER).await?)
}

async fn list(bus: &Connection, scope: &'static str) -> Result<Vec<Record>> {
    let mgr = manager(bus).await?;
    let patterns: &[&str] = &["*.service"];
    let empty: &[&str] = &[];
    let (loaded, files): (Vec<UnitTuple>, Vec<(String, String)>) = future::try_join(
        mgr.call("ListUnitsByPatterns", &(empty, patterns)),
        mgr.call("ListUnitFilesByPatterns", &(empty, patterns)),
    )
    .await?;
    let mut records = BTreeMap::new();
    for (path, startup) in files {
        let Some(unit) = Path::new(&path).file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !manageable(unit) || startup == "alias" {
            continue;
        }
        records.insert(
            unit.to_owned(),
            Record {
                unit: unit.to_owned(),
                label: unit.to_owned(),
                scope,
                active: "inactive".into(),
                sub_state: "dead".into(),
                startup,
                load: "unloaded".into(),
            },
        );
    }
    for (unit, label, load, active, sub, following, ..) in loaded {
        if !manageable(&unit) || !following.is_empty() {
            continue;
        }
        let record = records.entry(unit.clone()).or_insert_with(|| Record {
            label: unit.clone(),
            unit,
            scope,
            active: String::new(),
            sub_state: String::new(),
            startup: String::new(),
            load: String::new(),
        });
        record.label = label;
        record.load = load;
        record.active = active;
        record.sub_state = sub;
    }
    Ok(records.into_values().collect())
}

pub async fn catalog(user: &Connection) -> Result<String> {
    let system = native::system_bus().await;
    let system_list = async { list(&system?, "system").await };
    let (user_res, system_res) = future::join(list(user, "user"), system_list).await;
    let mut records = Vec::new();
    let mut unavailable = BTreeMap::new();
    for (scope, result) in [("user", user_res), ("system", system_res)] {
        match result {
            Ok(found) => records.extend(found),
            Err(err) => {
                unavailable.insert(scope, err.to_string());
            }
        }
    }
    Ok(serde_json::json!({ "services": records, "unavailable": unavailable }).to_string())
}

pub async fn run(scope: &str, unit: &str, action: &str) -> Result<String> {
    ensure!(manageable(unit), "Select an installed service unit");
    let builder = match scope {
        "system" => Builder::system()?,
        "user" => Builder::session()?,
        _ => anyhow::bail!("Unknown service scope"),
    };
    let connection = builder
        .method_timeout(Duration::from_secs(70))
        .build()
        .await?;
    let mgr = manager(&connection).await?;

    match action {
        "enable" => {
            mgr.call_with_flags::<_, _, (bool, Vec<(String, String, String)>)>(
                "EnableUnitFiles",
                MethodFlags::AllowInteractiveAuth.into(),
                &(vec![unit], false, true),
            )
            .await?;
            mgr.call_with_flags::<_, _, ()>("Reload", MethodFlags::AllowInteractiveAuth.into(), &())
                .await?;
            return Ok(serde_json::json!({
                "ok": true,
                "scope": scope,
                "unit": unit,
                "action": action,
            })
            .to_string());
        }
        "disable" => {
            mgr.call_with_flags::<_, _, Vec<(String, String, String)>>(
                "DisableUnitFiles",
                MethodFlags::AllowInteractiveAuth.into(),
                &(vec![unit], false),
            )
            .await?;
            mgr.call_with_flags::<_, _, ()>("Reload", MethodFlags::AllowInteractiveAuth.into(), &())
                .await?;
            return Ok(serde_json::json!({
                "ok": true,
                "scope": scope,
                "unit": unit,
                "action": action,
            })
            .to_string());
        }
        _ => {}
    }

    let method = match action {
        "start" => "StartUnit",
        "stop" => "StopUnit",
        "restart" => "RestartUnit",
        "reload" => "ReloadUnit",
        _ => anyhow::bail!("Unknown service action"),
    };
    let mut jobs = mgr.receive_signal("JobRemoved").await?;
    mgr.call::<_, _, ()>("Subscribe", &()).await?;
    let job: OwnedObjectPath = mgr
        .call_with_flags(
            method,
            MethodFlags::AllowInteractiveAuth.into(),
            &(unit, "replace"),
        )
        .await?
        .context("Systemd did not return the service job")?;
    let completion = async {
        while let Some(signal) = jobs.next().await {
            let (_, completed, _, result): (u32, OwnedObjectPath, String, String) =
                signal.body().deserialize()?;
            if completed == job {
                ensure!(
                    result == "done",
                    "Systemd job for {unit} ended with status {result}"
                );
                return Ok(());
            }
        }
        anyhow::bail!("The systemd connection closed before the job completed")
    };
    tokio::time::timeout(Duration::from_secs(45), completion)
        .await
        .map_err(|_| anyhow::anyhow!("Systemd is still processing the request for {unit}"))??;
    Ok(serde_json::json!({
        "ok": true,
        "scope": scope,
        "unit": unit,
        "action": action,
    })
    .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_manageable_unit_names() {
        assert!(manageable("nyx-configd.service"));
        assert!(manageable("nyx-automation@daily.service"));
        assert!(!manageable("nyx-automation@.service"));
        assert!(!manageable("../evil.service"));
        assert!(!manageable("not-a-service.socket"));
    }
}
