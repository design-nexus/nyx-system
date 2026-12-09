mod engine;
mod model;

use anyhow::Result;
use engine::AutomationEngine;
use model::{Record, Workflow};
use zbus::{Connection, connection::Builder, fdo};

const SERVICE: &str = "io.github.design_nexus.nyx.Automation1";
const OBJECT: &str = "/io/github/design_nexus/nyx/Automation1";

#[derive(Clone)]
struct AutomationService {
    engine: AutomationEngine,
    system: Connection,
}

fn failure(error: anyhow::Error) -> fdo::Error {
    fdo::Error::Failed(error.to_string())
}

fn require_confirmed(confirmed: bool, message: &str) -> fdo::Result<()> {
    if !confirmed {
        return Err(fdo::Error::AccessDenied(message.into()));
    }
    Ok(())
}

#[zbus::interface(name = "io.github.design_nexus.nyx.Automation1")]
impl AutomationService {
    async fn list(&self) -> fdo::Result<Vec<Workflow>> {
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.workflows().map(|w| w.into_values().collect()))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }

    async fn put(&self, workflow: Workflow, confirmed: bool) -> fdo::Result<()> {
        require_confirmed(confirmed, "Confirm enabling or changing a workflow")?;
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.put(workflow))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }

    async fn put_toml(&self, toml_text: String, confirmed: bool) -> fdo::Result<()> {
        require_confirmed(confirmed, "Confirm enabling or changing a workflow")?;
        let workflow: Workflow =
            toml::from_str(&toml_text).map_err(|e| fdo::Error::InvalidArgs(e.to_string()))?;
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.put(workflow))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }

    async fn remove(&self, id: String, confirmed: bool) -> fdo::Result<()> {
        require_confirmed(confirmed, "Confirm removal of the workflow")?;
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.remove(&id))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }

    async fn set_enabled(&self, id: String, enabled: bool, confirmed: bool) -> fdo::Result<()> {
        require_confirmed(confirmed, "Confirm enabling or disabling the workflow")?;
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.set_enabled(&id, enabled))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }

    async fn run(&self, id: String, trigger: String, confirmed: bool) -> fdo::Result<Record> {
        require_confirmed(confirmed, "Explicit workflow invocation is required")?;
        self.engine
            .run_manual_or_calendar(&id, &trigger, &self.system)
            .await
            .map_err(failure)
    }

    async fn history(&self) -> fdo::Result<Vec<Record>> {
        let engine = self.engine.clone();
        tokio::task::spawn_blocking(move || engine.history())
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?
            .map_err(failure)
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let engine = AutomationEngine::standard()?;
    let system = Connection::system().await?;
    let service = AutomationService {
        engine: engine.clone(),
        system: system.clone(),
    };
    let _connection = Builder::session()?
        .name(SERVICE)?
        .serve_at(OBJECT, service)?
        .build()
        .await?;

    engine.watch_system_triggers(system).await;
    Ok(())
}
