//! Local control panel. The worker network is a separate authenticated HTTPS service.
mod api;
mod files;
mod jobs;
mod launch;
mod report;
mod workers;

use std::{
    fs,
    net::Ipv4Addr,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use ferris_swarm_domain::DomainError;
use ferris_swarm_worker::WorkerEngine;
use serde_json::json;
use tokio::{
    net::TcpListener,
    sync::{Mutex as AsyncMutex, Notify, Semaphore},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{Result, config::Config};

type App = Arc<Controller>;
type Api<T> = std::result::Result<T, Problem>;

struct Controller {
    names: Mutex<std::collections::BTreeMap<String, String>>,
    config: Config,
    root: PathBuf,
    authority: String,
    session: String,
    local: Mutex<Option<Arc<WorkerEngine>>>,
    local_error: Option<String>,
    queue: Mutex<jobs::Queue>,
    sharing: AsyncMutex<Option<workers::Sharing>>,
    uploads: Semaphore,
    wake: Notify,
    cancel: CancellationToken,
}

impl Controller {
    fn local(&self) -> Option<Arc<WorkerEngine>> {
        self.local.lock().unwrap().clone()
    }

    fn job_dir(&self, id: Uuid) -> PathBuf {
        self.root.join(id.to_string())
    }
}

struct Problem(StatusCode, String);

impl Problem {
    fn bad(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, message.into())
    }
    fn conflict(message: impl Into<String>) -> Self {
        Self(StatusCode::CONFLICT, message.into())
    }
    fn denied() -> Self {
        Self(
            StatusCode::FORBIDDEN,
            "Open Ferris Swarm from the app launcher to reconnect.".into(),
        )
    }
    fn missing() -> Self {
        Self(
            StatusCode::NOT_FOUND,
            "Job or video no longer available.".into(),
        )
    }
}

impl From<std::io::Error> for Problem {
    fn from(error: std::io::Error) -> Self {
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("File operation failed ({error})."),
        )
    }
}

impl From<DomainError> for Problem {
    fn from(error: DomainError) -> Self {
        match error {
            DomainError::InvalidInput(reason) | DomainError::InvalidEncodeSpec(reason) => {
                Self::bad(reason)
            },
            other => Self::bad(other.to_string()),
        }
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

pub async fn run(
    config: Config,
    port: u16,
    no_open: bool,
    data_dir: Option<PathBuf>,
    cancel: CancellationToken,
) -> Result<()> {
    let root = data_dir.unwrap_or_else(|| {
        dirs::data_local_dir()
            .unwrap_or_else(|| config.client.work_dir.clone())
            .join("ferris-swarm/web")
    });
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(&root)?;
    let root = root.canonicalize()?;
    let Some(mut guard) = launch::acquire(&root, no_open)? else {
        return Ok(());
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    let authority = listener.local_addr()?.to_string();
    files::recover_staging(&root)?;
    let queue = Mutex::new(jobs::Queue::load(&root, &config)?);
    let names = fs::read(root.join("worker-names.json"))
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default();
    let mut engine_config = config.worker.engine("local".into())?;
    if let Some(slots) = fs::read(root.join("cpu-slots.json"))
        .ok()
        .and_then(|data| serde_json::from_slice::<u32>(&data).ok())
        .filter(|n| (1..=128).contains(n))
    {
        engine_config.cpu_slots = Some(slots);
    }
    let (local, local_error) = match WorkerEngine::initialize_local(engine_config).await {
        Ok(engine) => (Some(Arc::new(engine)), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let app = Arc::new(Controller {
        root,
        names: Mutex::new(names),
        config,
        authority,
        local: Mutex::new(local),
        local_error,
        queue,
        session: Uuid::new_v4().simple().to_string(),
        sharing: AsyncMutex::new(None),
        uploads: Semaphore::new(2),
        wake: Notify::new(),
        cancel: cancel.clone(),
    });
    guard.publish(&app, no_open)?;
    let driver = tokio::spawn(jobs::drive(app.clone()));
    let result = axum::serve(listener, api::router(&app))
        .with_graceful_shutdown(cancel.clone().cancelled_owned())
        .await;
    cancel.cancel();
    let _ = workers::stop(axum::extract::State(app)).await;
    driver.await.map_err(std::io::Error::other)?;
    result?;
    Ok(())
}
