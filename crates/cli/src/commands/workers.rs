use std::{sync::Arc, time::Duration};

use ferris_swarm_domain::{
    ChunkExecutor, Codec, DomainError, EncodeSpec, FpsMode, JobEvent, LocalMode, PeerDiscovery,
    PeerRecord, PeerSource, PixelFormat, RateControl,
};
use ferris_swarm_media::FfmpegMediaPipeline;
use ferris_swarm_scheduler::JobRunner;
use ferris_swarm_transport::{ClientTimingConfig, HttpChunkExecutor, LayeredPeerDiscovery};
use ferris_swarm_worker::{LocalChunkExecutor, WorkerEngine};
use futures::future::join_all;
use tokio_util::sync::CancellationToken;

use super::pair;
use crate::{Result, cli::Pool, config::Config, invalid};

/// Concurrent browser jobs share one local pool. Peer selections use saved
/// identities, so a discovered address change cannot redirect them to strangers.
#[derive(Clone, Copy)]
pub struct Session<'a> {
    pub local: &'a Arc<WorkerEngine>,
    pub worker_ids: &'a [String],
}

pub fn discovery(records: Vec<PeerRecord>, mdns: bool) -> LayeredPeerDiscovery {
    let (paired, fixed) = records
        .into_iter()
        .partition(|record| record.source == PeerSource::Paired && record.cert_sha256.is_some());
    LayeredPeerDiscovery::new(paired, fixed, mdns)
}

async fn explicit_peer(endpoint: &str, records: &[PeerRecord]) -> Result<PeerRecord> {
    pair::check_endpoint(endpoint)?;
    if let Some(existing) = records
        .iter()
        .find(|r| r.endpoint.trim_end_matches('/') == endpoint.trim_end_matches('/'))
    {
        return Ok(existing.clone());
    }
    let mut peer = PeerRecord {
        worker_id: endpoint.into(),
        endpoint: endpoint.into(),
        cert_sha256: None,
        token: None,
        token_env: Some("FERRIS_SWARM_TOKEN".into()),
        source: PeerSource::Static,
    };
    let client = HttpChunkExecutor::from_peer_record(&peer, ClientTimingConfig::default())?;
    peer.worker_id = tokio::time::timeout(Duration::from_secs(15), client.capabilities())
        .await
        .map_err(|_| DomainError::Transport("peer probe timed out".into()))??
        .capabilities
        .worker_id;
    Ok(peer)
}

pub async fn candidates(
    cfg: &Config,
    pool: &Pool,
    codec: Codec,
    show_local: bool,
    session: Option<Session<'_>>,
) -> Result<Vec<Arc<dyn ChunkExecutor>>> {
    let mode = pool.local.unwrap_or(cfg.client.local_mode);
    let records = if mode == LocalMode::Only {
        if !pool.peers.is_empty() {
            return Err(invalid(
                "--local only cannot be combined with --peer. Use --local on to include peers.",
            ));
        }
        Vec::new()
    } else {
        pair::read(&cfg.client.peers_file)?.peers
    };
    let selected = session.map_or(&[][..], |s| s.worker_ids);
    let discovery = if pool.peers.is_empty() {
        let records = records
            .into_iter()
            .filter(|record| selected.is_empty() || selected.contains(&record.worker_id))
            .collect();
        discovery(records, mode != LocalMode::Only && cfg.client.mdns)
    } else {
        let mut fixed = Vec::new();
        for result in join_all(pool.peers.iter().map(|e| explicit_peer(e, &records))).await {
            match result {
                Ok(record) => fixed.push(record),
                Err(DomainError::InvalidEncodeSpec(reason)) => return Err(invalid(reason)),
                Err(error) => eprintln!(
                    "Explicit peer unavailable ({error}). Check peers.toml or FERRIS_SWARM_TOKEN."
                ),
            }
        }
        LayeredPeerDiscovery::new(vec![], fixed, false)
    };
    let local = async {
        if mode == LocalMode::Off {
            return Ok(None);
        }
        if let Some(session) = session {
            return Ok(Some(Arc::clone(session.local)));
        }
        WorkerEngine::initialize_local_for(cfg.worker.engine("local".into())?, &[codec])
            .await
            .map(Arc::new)
            .map(Some)
    };
    let (peers, local) = tokio::join!(discovery.discover_peers(), local);
    let mut clients: Vec<Arc<dyn ChunkExecutor>> = Vec::new();
    match local {
        Ok(Some(engine)) => {
            if show_local {
                let slots = engine.capabilities().capabilities.cpu_pool;
                eprintln!(
                    "local  CPU slots {} · threads per slot {}",
                    slots.total_slots, slots.threads_per_slot
                );
            }
            clients.push(Arc::new(LocalChunkExecutor::new(engine)));
        },
        Err(error) if matches!(mode, LocalMode::Only | LocalMode::On) => return Err(error),
        Err(error) => eprintln!("local  error  {error}"),
        Ok(None) => (),
    }
    for peer in peers? {
        if let Some(record) = peer.record {
            match HttpChunkExecutor::from_peer_record(&record, ClientTimingConfig::default()) {
                Ok(client) => clients.push(Arc::new(client)),
                Err(error) => eprintln!("{}  error  {error}", record.worker_id),
            }
        } else {
            eprintln!(
                "{}  unpaired  {}",
                peer.worker_id.as_deref().unwrap_or("unknown"),
                peer.endpoint
            );
        }
    }
    Ok(clients)
}

pub async fn run(cfg: &Config, pool: Pool, cancel: CancellationToken) -> Result<()> {
    let spec = EncodeSpec {
        codec: pool.codec.unwrap_or(cfg.media.codec),
        rate_control: RateControl::from_crf_f32(cfg.media.crf)?,
        preset: cfg.media.preset,
        pixel_format: pool
            .pixel_format
            .or(cfg.media.pixel_format)
            .unwrap_or(PixelFormat::Yuv420p),
        fps_mode: FpsMode::Cfr { num: 24, den: 1 },
        color: ferris_swarm_domain::ColorMetadata::default(),
        codec_options: std::collections::BTreeMap::new(),
    };
    spec.validate()?;
    let mode = pool.local.unwrap_or(cfg.client.local_mode);
    let listing = async {
        let workers = candidates(cfg, &pool, spec.codec, false, None).await?;
        let runner = JobRunner::new(Arc::new(FfmpegMediaPipeline::default()), workers);
        let active = runner
            .inspect_pool(
                &spec,
                mode,
                Arc::new(|event| {
                    if let JobEvent::PoolResolved {
                        excluded_workers, ..
                    } = event
                    {
                        for (id, reason) in excluded_workers {
                            println!("{id}  excluded  {reason}");
                        }
                    }
                }),
            )
            .await?;
        for response in active {
            let caps = response.capabilities;
            println!(
                "{}  {}  {} {}  FFmpeg {}  {}/{} slots free  {} threads/slot",
                caps.worker_id,
                if response.capacity.free_slots == 0 {
                    "busy"
                } else {
                    "ready"
                },
                spec.codec,
                caps.encoder_versions[&spec.codec],
                caps.ffmpeg_version,
                response.capacity.free_slots,
                response.capacity.total_slots,
                caps.cpu_pool.threads_per_slot
            );
        }
        Ok(())
    };
    tokio::select! {
        () = cancel.cancelled() => Err(DomainError::Cancelled),
        result = listing => result,
    }
}
