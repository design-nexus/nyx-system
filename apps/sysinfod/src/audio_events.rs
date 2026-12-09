//! Demand-driven `pactl subscribe` audio event watcher.

use crate::{OBJECT, SERVICE};
use std::{
    collections::HashSet,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::Notify,
};
use zbus::Connection;

const MAX_LISTENERS: usize = 32;

#[derive(Default)]
pub struct AudioWatcher {
    listeners: Mutex<HashSet<String>>,
    notify: Notify,
}

impl AudioWatcher {
    pub fn set(&self, caller: String, enabled: bool) -> bool {
        let mut listeners = self.listeners.lock().unwrap();
        if enabled {
            if listeners.len() >= MAX_LISTENERS && !listeners.contains(&caller) {
                false
            } else {
                let was_empty = listeners.is_empty();
                if listeners.insert(caller) && was_empty {
                    self.notify.notify_one();
                }
                true
            }
        } else {
            if listeners.remove(&caller) && listeners.is_empty() {
                self.notify.notify_one();
            }
            true
        }
    }

    pub fn remove(&self, caller: &str) {
        let _ = self.set(caller.to_owned(), false);
    }

    fn has_listeners(&self) -> bool {
        !self.listeners.lock().unwrap().is_empty()
    }

    pub fn spawn(self: Arc<Self>, bus: Connection) {
        tokio::spawn(async move {
            loop {
                while !self.has_listeners() {
                    self.notify.notified().await;
                }
                let child = Command::new("pactl")
                    .arg("subscribe")
                    .env("LC_ALL", "C")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn();

                if let Ok(mut child) = child {
                    let stdout = child.stdout.take().expect("piped pactl stdout");
                    let mut lines = BufReader::new(stdout).lines();
                    loop {
                        if !self.has_listeners() {
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                            break;
                        }
                        tokio::select! {
                            _ = self.notify.notified(), if !self.has_listeners() => {
                                let _ = child.kill().await;
                                let _ = child.wait().await;
                                break;
                            }
                            line = lines.next_line() => {
                                match line {
                                    Ok(Some(text)) => {
                                        if [" on sink #", " on source #", " on server #", " on card #"]
                                            .iter()
                                            .any(|pat| text.contains(pat))
                                        {
                                            let _ = bus.emit_signal(
                                                None::<()>,
                                                OBJECT,
                                                SERVICE,
                                                "Changed",
                                                &(vec!["audio".to_owned()],),
                                            ).await;
                                        }
                                    }
                                    _ => {
                                        let _ = child.wait().await;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                if self.has_listeners() {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                        _ = self.notify.notified() => {}
                    }
                }
            }
        });
    }
}
