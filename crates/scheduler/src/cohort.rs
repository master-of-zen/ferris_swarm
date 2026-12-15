//! Select compatible executors before dispatch and keep the selected fingerprint on resume.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use ferris_swarm_domain::{
    CapabilitiesResponse, ChunkExecutor, DomainError, EncodeSpec, JobEvent, LocalMode,
    PROTOCOL_VERSION,
};
use futures::future::join_all;

use crate::JobEventCallback;

pub(crate) type Executor = Arc<dyn ChunkExecutor>;

#[derive(PartialEq, Eq)]
pub(crate) enum WorkerState {
    Ready,
    Polling,
    Offline,
}

pub(crate) struct Worker {
    pub executor: Executor,
    pub caps: CapabilitiesResponse,
    pub in_flight: u32,
    pub state: WorkerState,
}

pub(crate) async fn probe(worker: &dyn ChunkExecutor) -> Result<CapabilitiesResponse, DomainError> {
    tokio::time::timeout(Duration::from_secs(15), worker.capabilities())
        .await
        .map_err(|_| DomainError::Transport("capability probe timed out".into()))?
}

pub(crate) fn fingerprint(
    worker: &dyn ChunkExecutor,
    response: &CapabilitiesResponse,
    spec: &EncodeSpec,
) -> Result<String, DomainError> {
    let caps = &response.capabilities;
    let reason = if caps.worker_id != worker.worker_id() {
        "worker identity mismatch"
    } else if caps.proto_version != PROTOCOL_VERSION {
        "protocol version mismatch"
    } else if !caps.pixel_formats.contains(&spec.pixel_format) {
        "unsupported pixel format"
    } else if response.capacity.total_slots == 0 {
        "no compute slots"
    } else if let Some(hash) = caps.compatibility_hash(spec.codec) {
        return Ok(hash);
    } else {
        "unsupported codec"
    };
    Err(DomainError::IncompatibleCohort(reason.into()))
}

pub(crate) async fn select(
    executors: &[Executor],
    spec: &EncodeSpec,
    mode: LocalMode,
    locked: Option<&str>,
    emit: &JobEventCallback,
) -> Result<(String, Vec<Worker>), DomainError> {
    let mut excluded = Vec::new();
    let mut candidates = Vec::new();
    let mut seen = BTreeSet::new();
    let probes = executors.iter().map(|worker| async move {
        if worker.is_local() && mode == LocalMode::Off {
            return Err(DomainError::IncompatibleCohort("local disabled".into()));
        }
        if !worker.is_local() && mode == LocalMode::Only {
            return Err(DomainError::IncompatibleCohort("local only".into()));
        }
        let caps = probe(worker.as_ref()).await?;
        let hash = fingerprint(worker.as_ref(), &caps, spec)?;
        if locked.is_some_and(|h| h != hash) {
            return Err(DomainError::IncompatibleCohort(
                "encoder build differs from the saved job".into(),
            ));
        }
        Ok((caps, hash))
    });

    for (executor, result) in executors.iter().zip(join_all(probes).await) {
        let id = executor.worker_id().to_owned();
        match result {
            Ok((caps, hash)) if seen.insert(id.clone()) => {
                candidates.push((
                    hash,
                    Worker {
                        executor: executor.clone(),
                        caps,
                        in_flight: 0,
                        state: WorkerState::Ready,
                    },
                ));
            },
            Ok(_) => excluded.push((id, "duplicate worker".into())),
            Err(DomainError::IncompatibleCohort(reason)) => excluded.push((id, reason)),
            Err(e) => excluded.push((id, e.to_string())),
        }
    }
    candidates.sort_by(|a, b| a.1.executor.worker_id().cmp(b.1.executor.worker_id()));
    let ready_remote = candidates
        .iter()
        .any(|(_, w)| !w.executor.is_local() && w.caps.capacity.free_slots > 0);
    let local = candidates
        .iter()
        .find(|(_, w)| w.executor.is_local())
        .map(|(h, _)| h.clone());
    let use_local = matches!(mode, LocalMode::On | LocalMode::Only)
        || (mode == LocalMode::Auto && !ready_remote && local.is_some());

    let selected = if use_local {
        local
    } else {
        let mut scores = BTreeMap::new();
        for (hash, worker) in &candidates {
            if worker.executor.is_local() {
                continue;
            }
            let version = &worker.caps.capabilities.encoder_versions[&spec.codec];
            // A larger, fully occupied group must not strand work when another
            // compatible encoder build can start immediately.
            let score = scores.entry(hash).or_insert((false, 0_u64, version));
            score.0 |= worker.caps.capacity.free_slots > 0;
            score.1 += u64::from(worker.caps.capacity.total_slots);
        }
        scores
            .into_iter()
            .max_by_key(|(hash, (available, slots, version))| {
                // Encoder banners include both "core-164" and "v2.10.0" style versions.
                let numbers: Vec<u64> = version
                    .split(|c: char| !c.is_ascii_digit())
                    .filter_map(|n| n.parse().ok())
                    .collect();
                (*available, *slots, numbers, *version, *hash)
            })
            .map(|(hash, _)| hash.clone())
    };
    let mut active = Vec::new();
    for (hash, worker) in candidates {
        let reason = if worker.executor.is_local() && !use_local {
            "remote workers ready"
        } else if selected.as_ref() != Some(&hash) {
            "different encoder build"
        } else {
            active.push(worker);
            continue;
        };
        excluded.push((worker.executor.worker_id().to_owned(), reason.into()));
    }
    emit(JobEvent::PoolResolved {
        codec: spec.codec,
        active_workers: active
            .iter()
            .map(|w| w.executor.worker_id().to_owned())
            .collect(),
        excluded_workers: excluded,
    });
    let hash = selected.ok_or_else(|| {
        DomainError::IncompatibleCohort(
            if locked.is_some() {
                format!("this job needs a matching {} build. Restore the original worker or use --fresh to discard saved chunks.", spec.codec)
            } else if matches!(mode, LocalMode::On | LocalMode::Only) {
                format!("local encoding requires {}. Check ffmpeg -encoders or choose another --codec.", spec.codec.ffmpeg_encoder_name())
            } else if mode == LocalMode::Off {
                format!("no remote worker for {}. Run ferris-swarm pair to add one or use --local auto to allow local encoding.", spec.codec)
            } else {
                format!("check ffmpeg -encoders for {} or run ferris-swarm pair to add a worker.", spec.codec.ffmpeg_encoder_name())
            },
        )
    })?;
    Ok((hash, active))
}
