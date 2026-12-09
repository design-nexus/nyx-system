mod catalog;
mod events;
mod hypr;
mod profiles;
mod registry;

use anyhow::Result;
use nyx_config::{
    Layers,
    history::{Journal, Values},
};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use zbus::{
    Connection,
    connection::Builder,
    fdo,
    message::Header,
    object_server::SignalEmitter,
};

const SERVICE: &str = "io.github.design_nexus.nyx.Config1";
const OBJECT: &str = "/io/github/design_nexus/nyx/Config1";
const CONFIRMATION_WINDOW: Duration = Duration::from_secs(30);

struct Confirmation {
    revision: u64,
    expires: Instant,
    id: String,
    scope: String,
    previous: Value,
    value: Value,
}

struct ConfigService {
    layers: Layers,
    journal: Journal,
    profiles_dir: PathBuf,
    state: Mutex<ServiceState>,
}

#[derive(Default)]
struct ServiceState {
    confirmations: HashMap<String, Confirmation>,
    seq: u64,
    display_trial: Option<(String, Instant, hypr::DisplayTrial)>,
    layout_trial: Option<(String, u64, Instant, Value, usize)>,
}

fn failure(error: anyhow::Error) -> fdo::Error {
    fdo::Error::Failed(error.to_string())
}

fn sender_name(header: &Header<'_>) -> fdo::Result<String> {
    header
        .sender()
        .map(ToString::to_string)
        .ok_or_else(|| fdo::Error::AccessDenied("Confirmation requires a session bus caller".into()))
}

fn parse_value(value: &str) -> fdo::Result<Value> {
    if value.len() > 262_144 {
        return Err(fdo::Error::InvalidArgs("Configuration value is too large".into()));
    }
    serde_json::from_str(value).map_err(|e| fdo::Error::InvalidArgs(e.to_string()))
}

#[zbus::interface(name = "io.github.design_nexus.nyx.Config1")]
impl ConfigService {
    fn describe(&self) -> String {
        registry::describe().to_string()
    }

    async fn get_values(
        &self,
        ids: Vec<String>,
        scope: String,
        #[zbus(connection)] bus: &Connection,
    ) -> fdo::Result<String> {
        registry::read_values(&self.layers, Some(bus), &ids, &scope)
            .await
            .map(|v| v.to_string())
            .map_err(failure)
    }

    async fn set_value(
        &self,
        id: String,
        scope: String,
        value: String,
        #[zbus(connection)] bus: &Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<String> {
        if id.starts_with("system.") {
            return Err(fdo::Error::AccessDenied(
                "Use PrepareSet and ConfirmSet for machine settings".into(),
            ));
        }
        let value = parse_value(&value)?;
        let actual = registry::set_tracked(
            &self.layers,
            &self.journal,
            Some(bus),
            &id,
            &scope,
            &value,
            None,
            "set",
        )
        .await
        .map_err(failure)?;
        Self::changed(&emitter).await?;
        Ok(actual.to_string())
    }

    async fn prepare_set(
        &self,
        id: String,
        scope: String,
        value: String,
        #[zbus(connection)] bus: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<(u64, u32)> {
        let caller = sender_name(&header)?;
        let value = parse_value(&value)?;
        let entry = registry::find(&id)
            .ok_or_else(|| fdo::Error::InvalidArgs(format!("Unknown setting {id}")))?;
        if !scope.is_empty() && entry.owner.scope() != scope {
            return Err(fdo::Error::InvalidArgs(format!(
                "Setting {id} is not in scope {scope}"
            )));
        }
        registry::validate_value(entry, &value).map_err(failure)?;
        let previous = registry::read_entry(&self.layers, Some(bus), entry)
            .await
            .map_err(failure)?;

        let now = Instant::now();
        let mut st = self.state.lock().await;
        st.confirmations.retain(|_, c| c.expires > now);
        if st.confirmations.len() >= 64 && !st.confirmations.contains_key(&caller) {
            return Err(fdo::Error::LimitsExceeded(
                "Too many pending Config confirmations".into(),
            ));
        }
        st.seq = st.seq.wrapping_add(1);
        let revision = st.seq;
        st.confirmations.insert(
            caller,
            Confirmation {
                revision,
                expires: now + CONFIRMATION_WINDOW,
                id,
                scope,
                previous,
                value,
            },
        );
        Ok((revision, CONFIRMATION_WINDOW.as_secs() as u32))
    }

    async fn confirm_set(
        &self,
        revision: u64,
        accept: bool,
        #[zbus(connection)] bus: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<String> {
        let caller = sender_name(&header)?;
        let pending = {
            let mut st = self.state.lock().await;
            let matches = st
                .confirmations
                .get(&caller)
                .is_some_and(|c| c.revision == revision);
            if !matches {
                return Err(fdo::Error::AccessDenied(
                    "No matching confirmation for this caller".into(),
                ));
            }
            let c = st.confirmations.remove(&caller).unwrap();
            if c.expires <= Instant::now() {
                return Err(fdo::Error::Failed("Configuration confirmation expired".into()));
            }
            c
        };
        if !accept {
            return Ok("null".into());
        }
        let actual = registry::set_tracked(
            &self.layers,
            &self.journal,
            Some(bus),
            &pending.id,
            &pending.scope,
            &pending.value,
            Some(&pending.previous),
            "confirmed-set",
        )
        .await
        .map_err(failure)?;
        Self::changed(&emitter).await?;
        Ok(actual.to_string())
    }

    fn history(&self, limit: u32) -> fdo::Result<String> {
        let mut entries = self.journal.list().map_err(failure)?;
        if limit > 0 {
            entries.truncate(limit as usize);
        }
        serde_json::to_string(&entries).map_err(|e| fdo::Error::Failed(e.to_string()))
    }

    async fn rollback(
        &self,
        revision: u64,
        dry_run: bool,
        #[zbus(connection)] bus: &Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<String> {
        let report = registry::rollback(&self.layers, &self.journal, Some(bus), revision, dry_run)
            .await
            .map_err(failure)?;
        if !dry_run {
            Self::changed(&emitter).await?;
        }
        serde_json::to_string(&report).map_err(|e| fdo::Error::Failed(e.to_string()))
    }

    async fn export(&self, #[zbus(connection)] bus: &Connection) -> fdo::Result<String> {
        let bundle = registry::export_bundle(&self.layers, Some(bus))
            .await
            .map_err(failure)?;
        serde_json::to_string(&bundle).map_err(|e| fdo::Error::Failed(e.to_string()))
    }

    async fn apply(
        &self,
        document: String,
        dry_run: bool,
        #[zbus(connection)] bus: &Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<String> {
        self.apply_selected(document, Vec::new(), dry_run, bus, emitter)
            .await
    }

    async fn apply_selected(
        &self,
        document: String,
        ids: Vec<String>,
        dry_run: bool,
        #[zbus(connection)] bus: &Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<String> {
        let bundle = registry::parse_bundle(&document).map_err(failure)?;
        let only = (!ids.is_empty()).then_some(ids);
        let report = registry::apply_bundle(
            &self.layers,
            &self.journal,
            Some(bus),
            &bundle,
            only.as_deref(),
            dry_run,
            None,
            "apply",
        )
        .await
        .map_err(failure)?;
        if !dry_run {
            Self::changed(&emitter).await?;
        }
        serde_json::to_string(&report).map_err(|e| fdo::Error::Failed(e.to_string()))
    }

    async fn apply_if_unchanged(
        &self,
        document: String,
        expected: String,
        #[zbus(connection)] bus: &Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<String> {
        let bundle = registry::parse_bundle(&document).map_err(failure)?;
        let expected_vals: Values = serde_json::from_str::<serde_json::Value>(&expected)
            .ok()
            .and_then(|v| {
                if v.get("values").is_some() {
                    serde_json::from_value(v["values"].clone()).ok()
                } else {
                    serde_json::from_value(v).ok()
                }
            })
            .ok_or_else(|| fdo::Error::InvalidArgs("Invalid expected values map".into()))?;
        let report = registry::apply_bundle(
            &self.layers,
            &self.journal,
            Some(bus),
            &bundle,
            None,
            false,
            Some(&expected_vals),
            "sync",
        )
        .await
        .map_err(failure)?;
        Self::changed(&emitter).await?;
        serde_json::to_string(&report).map_err(|e| fdo::Error::Failed(e.to_string()))
    }

    async fn reset_all(
        &self,
        #[zbus(connection)] bus: &Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<String> {
        let report = registry::reset_all(&self.layers, &self.journal, Some(bus))
            .await
            .map_err(failure)?;
        Self::changed(&emitter).await?;
        Ok(report.to_string())
    }

    fn save_profile(&self, name: String, document: String) -> fdo::Result<()> {
        profiles::save_profile(&self.profiles_dir, &name, &document).map_err(failure)
    }

    fn load_profile(&self, name: String) -> fdo::Result<String> {
        profiles::load_profile(&self.profiles_dir, &name).map_err(failure)
    }

    fn workspace_profiles(&self) -> fdo::Result<String> {
        profiles::workspace_profiles(&self.layers)
            .map(|v| v.to_string())
            .map_err(failure)
    }

    async fn save_workspace_profile(
        &self,
        name: String,
        first: u32,
        last: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        profiles::save_workspace_profile(&self.layers, &name, first, last).map_err(failure)?;
        Self::changed(&emitter).await?;
        Ok(())
    }

    async fn select_workspace_profile(
        &self,
        name: String,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        profiles::select_workspace_profile(&self.layers, &name).map_err(failure)?;
        Self::changed(&emitter).await?;
        Ok(())
    }

    fn available_displays(&self) -> fdo::Result<String> {
        hypr::monitors().map(|v| v.to_string()).map_err(failure)
    }

    async fn test_display_settings(
        &self,
        name: String,
        mode: String,
        scale: f64,
        transform: u32,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<u64> {
        let caller = sender_name(&header)?;
        let mut st = self.state.lock().await;
        st.seq = st.seq.wrapping_add(1);
        let ticket = st.seq;
        let trial = hypr::begin_display_trial(&name, &mode, scale, transform, ticket).map_err(failure)?;
        st.display_trial = Some((caller, Instant::now() + Duration::from_secs(15), trial));
        Ok(ticket)
    }

    async fn finish_display_settings(
        &self,
        ticket: u64,
        keep: bool,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let caller = sender_name(&header)?;
        let trial = {
            let mut st = self.state.lock().await;
            let ok = st
                .display_trial
                .as_ref()
                .is_some_and(|(owner, expiry, t)| *owner == caller && t.ticket == ticket && *expiry > Instant::now());
            if !ok {
                return Err(fdo::Error::AccessDenied("The display test expired".into()));
            }
            st.display_trial.take().unwrap().2
        };
        hypr::finish_display_trial(trial, keep).map_err(failure)?;
        Self::changed(&emitter).await?;
        Ok(())
    }

    async fn test_keyboard_layouts(
        &self,
        layouts: String,
        active: u32,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<u64> {
        let caller = sender_name(&header)?;
        let value = parse_value(&layouts)?;
        let list: Vec<String> = serde_json::from_value(value.clone())
            .map_err(|e| fdo::Error::InvalidArgs(e.to_string()))?;
        let mut st = self.state.lock().await;
        st.seq = st.seq.wrapping_add(1);
        let ticket = st.seq;
        hypr::test_keyboard_layouts(&list, active as usize, ticket).map_err(failure)?;
        st.layout_trial = Some((
            caller,
            ticket,
            Instant::now() + Duration::from_secs(15),
            value,
            active as usize,
        ));
        Ok(ticket)
    }

    async fn finish_keyboard_layouts(
        &self,
        ticket: u64,
        keep: bool,
        #[zbus(connection)] bus: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let caller = sender_name(&header)?;
        let (value, active) = {
            let mut st = self.state.lock().await;
            let ok = st
                .layout_trial
                .as_ref()
                .is_some_and(|(owner, id, expiry, _, _)| *owner == caller && *id == ticket && *expiry > Instant::now());
            if !ok {
                return Err(fdo::Error::AccessDenied("The keyboard layout test expired".into()));
            }
            let (_, _, _, value, active) = st.layout_trial.take().unwrap();
            (value, active)
        };
        hypr::finish_keyboard_layouts(ticket, keep).map_err(failure)?;
        if keep {
            registry::set_tracked(
                &self.layers,
                &self.journal,
                Some(bus),
                "input.keyboard.layouts",
                "user",
                &value,
                None,
                "keyboard-trial",
            )
            .await
            .map_err(failure)?;
            let _ = hypr::activate_keyboard_layout(active);
            Self::changed(&emitter).await?;
        }
        Ok(())
    }

    async fn region_catalog(&self) -> fdo::Result<String> {
        catalog::region_catalog()
            .await
            .map(|v| v.to_string())
            .map_err(failure)
    }

    async fn region_clock(&self) -> fdo::Result<String> {
        catalog::region_clock()
            .await
            .map(|v| v.to_string())
            .map_err(failure)
    }

    fn application_options(&self, mime: String) -> String {
        catalog::application_options(&mime).to_string()
    }

    fn input_catalog(&self) -> String {
        catalog::input_catalog().to_string()
    }

    fn theme_snapshot(&self) -> fdo::Result<String> {
        catalog::theme_snapshot(&self.layers)
            .map(|v| v.to_string())
            .map_err(failure)
    }

    async fn window_options(
        &self,
        #[zbus(connection)] bus: &Connection,
    ) -> fdo::Result<(String, String, i32, i32)> {
        let vals = registry::read_values(
            &self.layers,
            Some(bus),
            &[
                "desktop.windows.layout".into(),
                "desktop.windows.gaps".into(),
                "desktop.windows.focus-follows-mouse".into(),
                "desktop.workspaces.back-and-forth".into(),
            ],
            "user",
        )
        .await
        .map_err(failure)?;
        let map = &vals["values"];
        let layout = map["desktop.windows.layout"]
            .as_str()
            .unwrap_or("dwindle")
            .to_owned();
        let gaps = map["desktop.windows.gaps"].as_i64().unwrap_or(5) as i32;
        let focus = map["desktop.windows.focus-follows-mouse"]
            .as_i64()
            .unwrap_or(1) as i32;
        let back_and_forth = if map["desktop.workspaces.back-and-forth"]
            .as_bool()
            .unwrap_or(false)
        {
            1
        } else {
            0
        };
        Ok((layout, gaps.to_string(), focus, back_and_forth))
    }

    async fn set_window_option(
        &self,
        name: String,
        value: String,
        #[zbus(connection)] bus: &Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let (id, parsed) = window_option_value(&name, &value)?;
        registry::set_tracked(
            &self.layers,
            &self.journal,
            Some(bus),
            id,
            "user",
            &parsed,
            None,
            "set-window-option",
        )
        .await
        .map_err(failure)?;
        Self::changed(&emitter).await?;
        Ok(())
    }

    async fn set_tile_visible(
        &self,
        tile: String,
        visible: bool,
        #[zbus(connection)] bus: &Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        set_tile_visible_impl(&self.layers, &self.journal, Some(bus), &tile, visible)
            .await
            .map_err(failure)?;
        Self::changed(&emitter).await?;
        Ok(())
    }

    async fn restore_control_center(
        &self,
        #[zbus(connection)] bus: &Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        restore_control_center_impl(&self.layers, &self.journal, Some(bus))
            .await
            .map_err(failure)?;
        Self::changed(&emitter).await?;
        Ok(())
    }

    #[zbus(signal)]
    async fn changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let layers = Layers::standard();
    let journal = Journal::standard()?;
    let profiles_dir = layers.user.clone();
    let user_dir = layers.user.clone();

    let service = ConfigService {
        layers,
        journal,
        profiles_dir,
        state: Mutex::default(),
    };
    let conn = Builder::session()?
        .name(SERVICE)?
        .serve_at(OBJECT, service)?
        .build()
        .await?;

    events::start(conn, user_dir, SERVICE, OBJECT);
    std::future::pending::<()>().await;
    Ok(())
}

fn valid_tile_token(tile: &str) -> bool {
    !tile.is_empty()
        && tile.len() <= 64
        && tile
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn window_option_value(name: &str, value: &str) -> fdo::Result<(&'static str, Value)> {
    match name {
        "layout" => Ok(("desktop.windows.layout", Value::String(value.to_owned()))),
        "gaps" => {
            let n: i64 = value
                .parse()
                .map_err(|_| fdo::Error::InvalidArgs("Invalid gaps number".into()))?;
            Ok(("desktop.windows.gaps", serde_json::json!(n)))
        }
        "focus" => {
            let n: i64 = value
                .parse()
                .map_err(|_| fdo::Error::InvalidArgs("Invalid focus-follows-mouse mode".into()))?;
            Ok(("desktop.windows.focus-follows-mouse", serde_json::json!(n)))
        }
        "back-and-forth" => {
            let b = match value {
                "true" | "1" => true,
                "false" | "0" => false,
                _ => return Err(fdo::Error::InvalidArgs("Invalid boolean value".into())),
            };
            Ok(("desktop.workspaces.back-and-forth", serde_json::json!(b)))
        }
        _ => Err(fdo::Error::InvalidArgs("Unknown window setting".into())),
    }
}

async fn set_tile_visible_impl(
    layers: &Layers,
    journal: &Journal,
    bus: Option<&Connection>,
    tile: &str,
    visible: bool,
) -> Result<()> {
    anyhow::ensure!(valid_tile_token(tile), "Invalid tile identifier");
    let current = registry::read_values(
        layers,
        bus,
        &["desktop.control-center.hidden-tiles".into()],
        "user",
    )
    .await?;
    let mut hidden: Vec<String> = current["values"]["desktop.control-center.hidden-tiles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if visible {
        hidden.retain(|t| t != tile);
    } else if !hidden.iter().any(|t| t == tile) {
        hidden.push(tile.to_owned());
    }
    registry::set_tracked(
        layers,
        journal,
        bus,
        "desktop.control-center.hidden-tiles",
        "user",
        &Value::Array(hidden.into_iter().map(Value::String).collect()),
        None,
        "set-tile-visible",
    )
    .await?;
    Ok(())
}

async fn restore_control_center_impl(
    layers: &Layers,
    journal: &Journal,
    bus: Option<&Connection>,
) -> Result<()> {
    registry::set_tracked(
        layers,
        journal,
        bus,
        "desktop.control-center.hidden-tiles",
        "user",
        &Value::Array(Vec::new()),
        None,
        "restore-control-center",
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_layers(dir: &std::path::Path) -> Layers {
        Layers {
            defaults: dir.join("defaults"),
            system: dir.join("system"),
            user: dir.join("user"),
        }
    }

    #[tokio::test]
    async fn control_center_tile_visibility_and_restore() {
        let tmp = TempDir::new().unwrap();
        let layers = test_layers(tmp.path());
        let journal = Journal::at(tmp.path().join("history.json"));

        set_tile_visible_impl(&layers, &journal, None, "wifi", false)
            .await
            .unwrap();
        set_tile_visible_impl(&layers, &journal, None, "bluetooth", false)
            .await
            .unwrap();
        set_tile_visible_impl(&layers, &journal, None, "wifi", true)
            .await
            .unwrap();

        let vals = registry::read_values(
            &layers,
            None,
            &["desktop.control-center.hidden-tiles".into()],
            "user",
        )
        .await
        .unwrap();
        assert_eq!(
            vals["values"]["desktop.control-center.hidden-tiles"],
            serde_json::json!(["bluetooth"])
        );

        restore_control_center_impl(&layers, &journal, None)
            .await
            .unwrap();
        let vals = registry::read_values(
            &layers,
            None,
            &["desktop.control-center.hidden-tiles".into()],
            "user",
        )
        .await
        .unwrap();
        assert_eq!(
            vals["values"]["desktop.control-center.hidden-tiles"],
            serde_json::json!([])
        );
    }

    #[test]
    fn maps_window_option_values() {
        assert_eq!(
            window_option_value("layout", "master").unwrap(),
            ("desktop.windows.layout", serde_json::json!("master"))
        );
        assert_eq!(
            window_option_value("gaps", "8").unwrap(),
            ("desktop.windows.gaps", serde_json::json!(8))
        );
        assert_eq!(
            window_option_value("back-and-forth", "1").unwrap(),
            ("desktop.workspaces.back-and-forth", serde_json::json!(true))
        );
        assert!(window_option_value("unknown", "1").is_err());
    }
}
