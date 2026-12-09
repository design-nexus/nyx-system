mod state;
mod sync;

use anyhow::Result;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use sync::SyncEngine;
use zbus::{connection::Builder, fdo};

const SERVICE: &str = "io.github.design_nexus.nyx.SettingsSync1";
const OBJECT: &str = "/io/github/design_nexus/nyx/SettingsSync1";

struct Activity {
    count: usize,
    last: Instant,
}

struct Lease(Arc<Mutex<Activity>>);

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.0.lock().unwrap();
        state.count -= 1;
        state.last = Instant::now();
    }
}

#[derive(Clone)]
struct SyncService {
    engine: SyncEngine,
    activity: Arc<Mutex<Activity>>,
}

impl SyncService {
    fn acquire(&self) -> Lease {
        let mut state = self.activity.lock().unwrap();
        state.count += 1;
        Lease(self.activity.clone())
    }
}

fn failure(error: anyhow::Error) -> fdo::Error {
    fdo::Error::Failed(error.to_string())
}

#[zbus::interface(name = "io.github.design_nexus.nyx.SettingsSync1")]
impl SyncService {
    async fn status(&self) -> fdo::Result<String> {
        let _lease = self.acquire();
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.status())
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }

    async fn init(&self, fingerprint: String) -> fdo::Result<()> {
        let _lease = self.acquire();
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.init(&fingerprint))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }

    async fn trust(&self, fingerprint: String) -> fdo::Result<()> {
        let _lease = self.acquire();
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.trust(&fingerprint))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }

    async fn revoke(&self, fingerprint: String) -> fdo::Result<()> {
        let _lease = self.acquire();
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.revoke(&fingerprint))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }

    async fn select(&self, ids: Vec<String>) -> fdo::Result<()> {
        let _lease = self.acquire();
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.select(ids))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }

    async fn set_override(&self, id: String, enabled: bool) -> fdo::Result<()> {
        let _lease = self.acquire();
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.set_override(&id, enabled))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }

    async fn publish(&self, peer: String) -> fdo::Result<Vec<u8>> {
        let _lease = self.acquire();
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.publish(&peer))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }

    async fn receive(&self, packet: Vec<u8>, preview: bool) -> fdo::Result<String> {
        let _lease = self.acquire();
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.receive(&packet, preview))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }

    async fn exchange(&self, directory: String, preview: bool) -> fdo::Result<String> {
        let _lease = self.acquire();
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.exchange(&PathBuf::from(directory), preview))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }

    async fn resolve(&self, id: String, mode: String, value_json: String) -> fdo::Result<String> {
        let _lease = self.acquire();
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.resolve(&id, &mode, &value_json))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }

    async fn recover(&self, keep_local: bool) -> fdo::Result<String> {
        let _lease = self.acquire();
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.recover(keep_local))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let activity = Arc::new(Mutex::new(Activity {
        count: 0,
        last: Instant::now(),
    }));
    let service = SyncService {
        engine: SyncEngine::standard()?,
        activity: activity.clone(),
    };
    let _connection = Builder::session()?
        .name(SERVICE)?
        .serve_at(OBJECT, service)?
        .build()
        .await?;

    loop {
        tokio::time::sleep(Duration::from_secs(15)).await;
        let state = activity.lock().unwrap();
        if state.count == 0 && state.last.elapsed() >= Duration::from_secs(60) {
            return Ok(());
        }
    }
}
