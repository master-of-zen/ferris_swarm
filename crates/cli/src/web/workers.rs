use std::{
    collections::{BTreeMap, HashSet},
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use axum::{Json, extract::State, http::StatusCode};
use ferris_swarm_domain::{
    CapabilitiesResponse, ChunkExecutor, DiscoveredPeer, LocalMode, PROTOCOL_VERSION,
    PeerDiscovery, PeerSource,
};
use ferris_swarm_transport::{ClientTimingConfig, HttpChunkExecutor};
use ferris_swarm_worker::WorkerEngine;
use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Api, App, Problem, jobs::Job};
use crate::{
    cli::Worker,
    commands::{pair, worker, workers},
};

/// Browser responses use an explicit allowlist. Peer records contain private
/// tokens and must never be serialized to the dashboard.
#[derive(Serialize)]
pub struct Peer {
    id: String,
    endpoint: String,
    source: PeerSource,
    status: &'static str,
    caps: Option<CapabilitiesResponse>,
    error: Option<String>,
}

async fn probe(peer: DiscoveredPeer) -> Peer {
    let mut response = Peer {
        id: peer.worker_id.unwrap_or_default(),
        endpoint: peer.endpoint,
        source: peer.source,
        status: "unpaired",
        caps: None,
        error: None,
    };
    let Some(record) = peer.record else {
        return response;
    };
    let result = async {
        let remote = HttpChunkExecutor::from_peer_record(&record, ClientTimingConfig::default())?;
        remote.capabilities().await
    };
    response.status = "offline";
    match tokio::time::timeout(Duration::from_secs(5), result).await {
        Ok(Ok(caps))
            if caps.capabilities.worker_id == response.id
                && caps.capabilities.proto_version == PROTOCOL_VERSION =>
        {
            response.status = if caps.capacity.free_slots == 0 {
                "busy"
            } else {
                "ready"
            };
            response.caps = Some(caps);
        },
        Ok(Ok(_)) => {
            response.error = Some("Identity or protocol mismatch. Check this pairing.".into());
        },
        Ok(Err(error)) => response.error = Some(error.to_string()),
        Err(_) => response.error = Some("No response in 5 seconds.".into()),
    }
    response
}

pub async fn list(State(app): State<App>) -> Api<Json<Vec<Peer>>> {
    let records = pair::read(&app.config.client.peers_file)?.peers;
    let peers = workers::discovery(records, app.config.client.mdns)
        .discover_peers()
        .await?;
    let mut results = stream::iter(peers)
        .map(probe)
        .buffer_unordered(8)
        .collect::<Vec<_>>()
        .await;
    if let Some(shared) = app.sharing.lock().await.as_ref() {
        let own_id = &shared.process.engine.config().worker_id;
        results.retain(|p| p.source != PeerSource::Mdns || &p.id != own_id);
    }
    results.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(Json(results))
}

pub async fn saved(State(app): State<App>) -> Api<Json<Vec<String>>> {
    let records = pair::read(&app.config.client.peers_file)?.peers;
    Ok(Json(records.into_iter().map(|r| r.worker_id).collect()))
}

// A missing pairing is different from a temporary outage. Check the saved
// identities once per batch, without contacting workers or exposing peer records.
pub fn pairing_issues<'a>(
    app: &App,
    jobs: impl Iterator<Item = &'a Job>,
) -> BTreeMap<Uuid, &'static str> {
    let mut remote = jobs
        .filter(|job| job.settings.mode == LocalMode::Off)
        .peekable();
    if remote.peek().is_none() {
        return BTreeMap::new();
    }
    let saved = pair::read(&app.config.client.peers_file).map(|records| {
        records
            .peers
            .into_iter()
            .map(|r| r.worker_id)
            .collect::<HashSet<_>>()
    });
    let mut issues = BTreeMap::new();
    for job in remote {
        let selected = &job.settings.workers;
        let reason = match &saved {
            Err(_) => "The saved worker list could not be read. Check Workers or edit this job.",
            Ok(ids) if ids.is_empty() => {
                "No paired workers. Pair a worker or edit this job to use this computer."
            },
            Ok(ids) if !selected.is_empty() && selected.iter().all(|id| !ids.contains(id)) => {
                "The selected workers are no longer paired. Choose another worker or this computer."
            },
            _ => continue,
        };
        issues.insert(job.id, reason);
    }
    issues
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairRequest {
    code: String,
    endpoint: Option<String>,
}

pub async fn add(State(app): State<App>, Json(request): Json<PairRequest>) -> Api<Json<Value>> {
    let id = pair::pair(
        &app.config.client.peers_file,
        &request.code,
        request.endpoint,
    )
    .await?;
    Ok(Json(json!({ "id": id })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Forget {
    id: String,
}

pub async fn forget(State(app): State<App>, Json(request): Json<Forget>) -> Api<StatusCode> {
    pair::forget(&app.config.client.peers_file, &request.id)?;
    set_name(&app, request.id, "")?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Label {
    id: String,
    name: String,
}

fn set_name(app: &App, id: String, name: &str) -> Api<()> {
    let mut names = app.names.lock().unwrap();
    let mut updated = names.clone();
    if name.is_empty() {
        if updated.remove(&id).is_none() {
            return Ok(());
        }
    } else {
        updated.insert(id, name.to_owned());
    }
    super::jobs::save_json(&app.root.join("worker-names.json"), &updated)?;
    *names = updated;
    Ok(())
}

pub async fn rename(State(app): State<App>, Json(label): Json<Label>) -> Api<StatusCode> {
    let name = label.name.trim();
    if name.chars().count() > 48 || name.chars().any(char::is_control) {
        return Err(Problem::bad("Use up to 48 characters for the worker name."));
    }
    if !pair::read(&app.config.client.peers_file)?
        .peers
        .iter()
        .any(|item| item.worker_id == label.id)
    {
        return Err(Problem::bad("Pair the worker before assigning it a name."));
    }
    set_name(&app, label.id, name)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Share {
    port: u16,
    slots: u32,
    lan: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CpuSlots {
    slots: Option<u32>,
}

pub async fn set_cpu_slots(
    State(app): State<App>,
    Json(request): Json<CpuSlots>,
) -> Api<StatusCode> {
    if request.slots.is_some_and(|n| !(1..=128).contains(&n)) {
        return Err(Problem::bad("Choose between 1 and 128 CPU slots."));
    }
    let shared = app.sharing.lock().await;
    if shared.is_some() {
        return Err(Problem::conflict(
            "Stop the shared worker before changing the CPU limit.",
        ));
    }
    let mut config = app.config.worker.engine("local".into())?;
    config.cpu_slots = request.slots.or(config.cpu_slots);
    let engine = WorkerEngine::initialize_local(config).await?;
    // The queue driver marks a job active before cloning the engine. Hold
    // this lock through the swap so jobs never straddle two CPU budgets.
    let queue = app.queue.lock().unwrap();
    if queue.jobs.iter().any(|j| j.status.active()) {
        return Err(Problem::conflict(
            "Pause active encodes before changing the CPU limit.",
        ));
    }
    super::jobs::save_json(&app.root.join("cpu-slots.json"), &request.slots)?;
    *app.local.lock().unwrap() = Some(Arc::new(engine));
    Ok(StatusCode::NO_CONTENT)
}

pub struct Sharing {
    pub process: worker::RunningWorker,
    lan: bool,
}

impl Sharing {
    pub fn status(&self) -> Value {
        json!({
            "lan": self.lan,
            "endpoint": self.process.endpoint,
            "caps": self.process.engine.capabilities(),
        })
    }
}

pub async fn start(State(app): State<App>, Json(request): Json<Share>) -> Api<StatusCode> {
    if !(1..=128).contains(&request.slots) {
        return Err(Problem::bad("Choose between 1 and 128 CPU slots."));
    }
    let mut shared = app.sharing.lock().await;
    if shared.is_some() {
        return Err(Problem::conflict("A worker is already running here."));
    }
    let ip = if request.lan {
        Ipv4Addr::UNSPECIFIED
    } else {
        Ipv4Addr::LOCALHOST
    };
    let mut config = app.config.clone();
    config.client.mdns &= request.lan;
    if !request.lan {
        config.worker.advertise_addr = None;
    }
    let args = Worker {
        bind: Some(SocketAddr::from((ip, request.port))),
        cpu_slots: Some(request.slots),
        advertise_addr: None,
        state_dir: None,
        temp_dir: None,
        token_file: None,
    };
    let host = app
        .local()
        .ok_or_else(|| Problem::bad("Check FFmpeg before starting a worker."))?;
    let process = worker::start(config, args, app.cancel.child_token(), Some(&host)).await?;
    *shared = Some(Sharing {
        process,
        lan: request.lan,
    });
    Ok(StatusCode::NO_CONTENT)
}

// Only the explicit reveal/copy action can obtain the private pairing code.
pub async fn code(State(app): State<App>) -> Api<Json<Value>> {
    let shared = app.sharing.lock().await;
    let worker = shared
        .as_ref()
        .ok_or_else(|| Problem::conflict("This worker is stopped."))?;
    Ok(Json(json!({"code": worker.process.pairing.encode_uri()})))
}

pub async fn stop(State(app): State<App>) -> Api<StatusCode> {
    let mut shared = app.sharing.lock().await;
    if let Some(server) = shared.take() {
        server.process.cancel.cancel();
        server.process.handle.await.map_err(std::io::Error::other)?;
    }
    Ok(StatusCode::NO_CONTENT)
}
