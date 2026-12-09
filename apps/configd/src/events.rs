//! Relays Theme1, Notifications1, and local user-layer file changes into Config1.Changed.

use futures_util::StreamExt;
use notify::{EventKind, RecursiveMode, Watcher};
use std::path::PathBuf;
use zbus::{Connection, MatchRule, message::Type};

pub fn start(conn: Connection, user_config_dir: PathBuf, service: &str, object: &str) {
    let dbus_conn = conn.clone();
    let svc = service.to_owned();
    let obj = object.to_owned();
    tokio::spawn(async move {
        let Ok(theme_rule) = MatchRule::builder()
            .msg_type(Type::Signal)
            .interface("io.github.design_nexus.nyx.Theme1")
            .and_then(|b| b.member("ThemeChanged"))
            .map(|b| b.build())
        else {
            return;
        };
        let Ok(notify_rule) = MatchRule::builder()
            .msg_type(Type::Signal)
            .interface("io.github.design_nexus.nyx.Notifications1")
            .and_then(|b| b.member("Changed"))
            .map(|b| b.build())
        else {
            return;
        };
        let Ok(theme_stream) =
            zbus::MessageStream::for_match_rule(theme_rule, &dbus_conn, Some(64)).await
        else {
            return;
        };
        let Ok(notify_stream) =
            zbus::MessageStream::for_match_rule(notify_rule, &dbus_conn, Some(64)).await
        else {
            return;
        };
        let mut stream = futures_util::stream::select(theme_stream, notify_stream);
        while let Some(Ok(_msg)) = stream.next().await {
            let _ = dbus_conn
                .emit_signal(Option::<zbus::names::BusName>::None, obj.as_str(), svc.as_str(), "Changed", &())
                .await;
        }
    });

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let fs_conn = conn;
    let svc = service.to_owned();
    let obj = object.to_owned();
    tokio::spawn(async move {
        let _ = std::fs::create_dir_all(&user_config_dir);
        let Ok(mut watcher) = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(event) = res else { return };
            if matches!(event.kind, EventKind::Access(_)) {
                return;
            }
            if event
                .paths
                .iter()
                .any(|p| p.extension().is_some_and(|e| e == "toml"))
            {
                let _ = tx.send(());
            }
        }) else {
            return;
        };
        if watcher.watch(&user_config_dir, RecursiveMode::NonRecursive).is_err() {
            return;
        }
        while rx.recv().await.is_some() {
            while rx.try_recv().is_ok() {}
            let _ = fs_conn
                .emit_signal(Option::<zbus::names::BusName>::None, obj.as_str(), svc.as_str(), "Changed", &())
                .await;
        }
    });
}
