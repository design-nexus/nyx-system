//! Demand-driven live metrics sampler (zero idle polling).

use crate::{OBJECT, SERVICE, linux};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Notify, time::Instant};
use zbus::Connection;

const FASTEST_MS: u32 = 500;
const SLOWEST_MS: u32 = 30_000;
const MAX_SUBSCRIBERS: usize = 32;

struct Subscriber {
    interval: Duration,
    deadline: Instant,
    ticks: Option<(u64, u64)>,
}

#[derive(Default)]
pub struct Sampler {
    subscribers: Mutex<HashMap<String, Subscriber>>,
    notify: Notify,
}

impl Sampler {
    pub fn set(&self, caller: String, interval_ms: u32) -> Option<u32> {
        let mut clients = self.subscribers.lock().unwrap();
        let accepted = if interval_ms == 0 {
            if clients.remove(&caller).is_some() {
                self.notify.notify_one();
            }
            0
        } else {
            if clients.len() >= MAX_SUBSCRIBERS && !clients.contains_key(&caller) {
                return None;
            }
            let clamped = interval_ms.clamp(FASTEST_MS, SLOWEST_MS);
            let interval = Duration::from_millis(clamped.into());
            clients.insert(
                caller,
                Subscriber {
                    interval,
                    deadline: Instant::now() + interval,
                    ticks: linux::cpu_ticks(),
                },
            );
            clamped
        };
        drop(clients);
        self.notify.notify_one();
        Some(accepted)
    }

    pub fn remove(&self, caller: &str) {
        let mut clients = self.subscribers.lock().unwrap();
        if clients.remove(caller).is_some() {
            drop(clients);
            self.notify.notify_one();
        }
    }

    #[cfg(test)]
    pub fn subscriber_count(&self) -> usize {
        self.subscribers.lock().unwrap().len()
    }

    pub fn spawn(self: Arc<Self>, connection: Connection) {
        tokio::spawn(async move {
            loop {
                let next_deadline = {
                    let clients = self.subscribers.lock().unwrap();
                    clients.values().map(|c| c.deadline).min()
                };
                match next_deadline {
                    None => {
                        self.notify.notified().await;
                    }
                    Some(deadline) => {
                        let now = Instant::now();
                        if deadline > now {
                            tokio::select! {
                                _ = tokio::time::sleep_until(deadline) => {}
                                _ = self.notify.notified() => {
                                    continue;
                                }
                            }
                        }
                        let targets = {
                            let now = Instant::now();
                            let mut clients = self.subscribers.lock().unwrap();
                            clients
                                .iter_mut()
                                .filter_map(|(name, client)| {
                                    if client.deadline > now {
                                        return None;
                                    }
                                    client.deadline = now + client.interval;
                                    Some(name.clone())
                                })
                                .collect::<Vec<_>>()
                        };
                        if targets.is_empty() {
                            continue;
                        }
                        let (mut metrics, fs) =
                            tokio::task::spawn_blocking(|| (linux::metrics(), linux::filesystems()))
                                .await
                                .unwrap_or_default();
                        metrics.extend(fs);
                        let ticks = metrics
                            .get("cpuTotal")
                            .and_then(Value::as_u64)
                            .zip(metrics.get("cpuIdle").and_then(Value::as_u64));

                        for name in targets {
                            let previous = {
                                let mut clients = self.subscribers.lock().unwrap();
                                let Some(client) = clients.get_mut(&name) else {
                                    continue;
                                };
                                std::mem::replace(&mut client.ticks, ticks)
                            };
                            let mut sample = metrics.clone();
                            if let Some(((total, idle), (prev_total, prev_idle))) =
                                ticks.zip(previous)
                                && total > prev_total
                                && idle >= prev_idle
                            {
                                let elapsed = total - prev_total;
                                let idle = (idle - prev_idle).min(elapsed);
                                sample.insert(
                                    "cpuUsagePercent".into(),
                                    json!(100.0 * (elapsed - idle) as f64 / elapsed as f64),
                                );
                            }
                            let payload = Value::Object(sample).to_string();
                            let _ = connection
                                .emit_signal(
                                    Some(name.as_str()),
                                    OBJECT,
                                    SERVICE,
                                    "MetricsSample",
                                    &(payload,),
                                )
                                .await;
                        }
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampler_clamps_and_caps_subscribers() {
        let sampler = Sampler::default();
        assert_eq!(sampler.set(":1.1".into(), 10), Some(FASTEST_MS));
        assert_eq!(sampler.set(":1.1".into(), 999_999), Some(SLOWEST_MS));
        assert_eq!(sampler.subscriber_count(), 1);

        for i in 2..=MAX_SUBSCRIBERS {
            assert_eq!(sampler.set(format!(":1.{i}"), 1000), Some(1000));
        }
        assert_eq!(sampler.subscriber_count(), MAX_SUBSCRIBERS);
        assert_eq!(sampler.set(":1.overflow".into(), 1000), None);

        sampler.remove(":1.1");
        assert_eq!(sampler.subscriber_count(), MAX_SUBSCRIBERS - 1);
        assert_eq!(sampler.set(":1.1".into(), 0), Some(0));
    }
}
