//! TLS 1.3 HTTP/2 worker server (`axum` + `hyper-util` + `tokio-rustls`) with constant-time
//! Bearer auth, pre-upload admission control, `multipart/form-data` ingest, and cancel-on-drop
//! framed streaming responses.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use ferris_swarm_domain::{ChunkFailureReceipt, ChunkProgress, DomainError, EncodeChunkRequest};
use ferris_swarm_worker::WorkerEngine;
use futures::Stream;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder as AutoServerBuilder;
use hyper_util::service::TowerToHyperService;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{Instrument, info, info_span, warn};
use uuid::Uuid;

use crate::framing::{
    ENCODE_STREAM_CONTENT_TYPE, EncodeFrame, MAX_JSON_FRAME_BYTES, MAX_PAYLOAD_CHUNK_BYTES,
    encode_frame,
};
use crate::tls::WorkerIdentity;

/// Configurable HTTP/2 keepalive timers (overridable for fast integration tests).
#[derive(Debug, Clone, Copy)]
pub struct ServerTimingConfig {
    pub http2_keep_alive_interval: Duration,
    pub http2_keep_alive_timeout: Duration,
}

impl Default for ServerTimingConfig {
    fn default() -> Self {
        Self {
            http2_keep_alive_interval: Duration::from_secs(15),
            http2_keep_alive_timeout: Duration::from_secs(20),
        }
    }
}

#[derive(Clone)]
struct AppState {
    tasks: TaskTracker,
    shutdown: CancellationToken,
    engine: Arc<WorkerEngine>,
    expected_token: Arc<String>,
    worker_id: Arc<String>,
}

/// Wrapper stream that cancels `cancel` immediately when Hyper/Axum drops the HTTP/2 response
/// stream (client disconnect, `Ctrl+C`, or HTTP/2 keepalive timeout).
struct CancelOnDropStream {
    rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
    cancel: CancellationToken,
}

impl Stream for CancelOnDropStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

impl Drop for CancelOnDropStream {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Running TLS 1.3 HTTP/2 worker server handle.
#[derive(Debug)]
pub struct WorkerHttpServer {
    local_addr: SocketAddr,
}

impl WorkerHttpServer {
    /// Binds `bind_addr` and spawns the TLS 1.3 HTTP/2 accept loop until `shutdown` triggers.
    pub async fn bind_and_serve(
        bind_addr: SocketAddr,
        identity: &WorkerIdentity,
        engine: Arc<WorkerEngine>,
        timing: ServerTimingConfig,
        shutdown: CancellationToken,
    ) -> Result<(Self, tokio::task::JoinHandle<()>), DomainError> {
        let tls_cfg = identity.server_config()?;
        let acceptor = TlsAcceptor::from(tls_cfg);

        let listener = TcpListener::bind(bind_addr).await.map_err(|err| {
            DomainError::Transport(format!("failed binding worker listener {bind_addr}: {err}"))
        })?;
        let local_addr = listener
            .local_addr()
            .map_err(|err| DomainError::Transport(format!("failed reading local_addr: {err}")))?;

        let max_body = engine.config().max_input_bytes.saturating_add(512 * 1024) as usize;

        let tasks = TaskTracker::new();
        let state = AppState {
            tasks: tasks.clone(),
            shutdown: shutdown.clone(),
            engine,
            expected_token: Arc::new(identity.token.clone()),
            worker_id: Arc::new(identity.worker_id.clone()),
        };

        let app = Router::new()
            .route("/healthz", get(healthz_handler))
            .route("/v1/capabilities", get(capabilities_handler))
            .route("/v1/chunks/encode", post(encode_chunk_handler))
            .layer(DefaultBodyLimit::max(max_body))
            .with_state(state);

        let handle = tokio::spawn(async move {
            info!(%local_addr, "worker HTTP/2 TLS 1.3 server listening");
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => {
                        info!("worker server shutting down");
                        break;
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((tcp, peer_addr)) => {
                                let acceptor = acceptor.clone();
                                let app = app.clone();
                                let conn_shutdown = shutdown.clone();
                                tasks.spawn(async move {
                                    let handshake = tokio::select! {
                                        () = conn_shutdown.cancelled() => return,
                                        result = acceptor.accept(tcp) => result,
                                    };
                                    let tls_stream = match handshake {
                                        Ok(s) => s,
                                        Err(err) => {
                                            warn!(%peer_addr, error = %err, "TLS handshake failed");
                                            return;
                                        }
                                    };
                                    let io = TokioIo::new(tls_stream);
                                    let service = TowerToHyperService::new(app);
                                    let mut builder = AutoServerBuilder::new(TokioExecutor::new());
                                    builder
                                        .http2()
                                        .timer(TokioTimer::new())
                                        .keep_alive_interval(Some(timing.http2_keep_alive_interval))
                                        .keep_alive_timeout(timing.http2_keep_alive_timeout);

                                    let conn = builder.serve_connection(io, service);
                                    tokio::pin!(conn);
                                    tokio::select! {
                                        () = conn_shutdown.cancelled() => {
                                            conn.as_mut().graceful_shutdown();
                                        }
                                        res = conn.as_mut() => {
                                            if let Err(err) = res {
                                                tracing::debug!(%peer_addr, error = %err, "HTTP/2 connection closed");
                                            }
                                        }
                                    }
                                });
                            }
                            Err(err) => {
                                warn!(error = %err, "TCP accept error");
                            }
                        }
                    }
                }
            }
            tasks.close();
            tasks.wait().await;
        });

        Ok((Self { local_addr }, handle))
    }

    /// Returns the actual bound socket address (useful with ephemeral port `0`).
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

fn check_bearer_auth(headers: &HeaderMap, expected_token: &str) -> bool {
    let Some(raw) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(supplied) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    let a = supplied.as_bytes();
    let b = expected_token.as_bytes();
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

async fn healthz_handler(State(state): State<AppState>) -> Response {
    if state.engine.is_healthy() {
        (StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "status": "unhealthy" })),
        )
            .into_response()
    }
}

async fn capabilities_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !check_bearer_auth(&headers, &state.expected_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "unauthorized" })),
        )
            .into_response();
    }
    (StatusCode::OK, Json(state.engine.capabilities())).into_response()
}

async fn encode_chunk_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    if !check_bearer_auth(&headers, &state.expected_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "unauthorized" })),
        )
            .into_response();
    }

    let attempt_id = headers
        .get("x-attempt-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| Uuid::parse_str(s).ok())
        .unwrap_or_else(Uuid::new_v4);
    let job_id_hdr = headers
        .get("x-job-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown")
        .to_string();
    let chunk_id_hdr = headers
        .get("x-chunk-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("0")
        .to_string();

    let span = info_span!(
        "worker_encode_chunk",
        job_id = %job_id_hdr,
        chunk_id = %chunk_id_hdr,
        attempt_id = %attempt_id,
    );

    async move {
        // Admit slot & reserve disk BEFORE draining bulk multipart upload bytes.
        let mut lease = match state.engine.try_admit_remote(attempt_id) {
            Ok(lease) => lease,
            Err(DomainError::WorkerSaturated(hint)) => {
                return (StatusCode::TOO_MANY_REQUESTS, Json(hint)).into_response();
            }
            Err(DomainError::DiskHeadroomLow {
                available_bytes,
                required_bytes,
            }) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({
                        "error": "disk_headroom_low",
                        "available_bytes": available_bytes,
                        "required_bytes": required_bytes,
                    })),
                )
                    .into_response();
            }
            Err(err) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": err.to_string() })),
                )
                    .into_response();
            }
        };

        let max_input_bytes = state.engine.config().max_input_bytes;
        let upload_started = Instant::now();
        let mut parsed_request: Option<EncodeChunkRequest> = None;
        let mut uploaded_bytes: u64 = 0;
        let mut uploaded_sha256: Option<String> = None;

        loop {
            let next_field = match multipart.next_field().await {
                Ok(Some(f)) => f,
                Ok(None) => break,
                Err(err) => {
                    lease.guard.cleanup_now().await;
                    let status = if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
                        StatusCode::PAYLOAD_TOO_LARGE
                    } else {
                        StatusCode::BAD_REQUEST
                    };
                    return (
                        status,
                        Json(serde_json::json!({ "error": format!("multipart error: {err}") })),
                    )
                        .into_response();
                }
            };

            let field_name = next_field.name().unwrap_or("").to_string();
            if field_name == "request" {
                let bytes = match next_field.bytes().await {
                    Ok(b) if b.len() <= MAX_JSON_FRAME_BYTES => b,
                    Ok(_) => {
                        lease.guard.cleanup_now().await;
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({ "error": "request metadata too large" })),
                        )
                            .into_response();
                    }
                    Err(err) => {
                        lease.guard.cleanup_now().await;
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({ "error": format!("read request part: {err}") })),
                        )
                            .into_response();
                    }
                };
                match serde_json::from_slice::<EncodeChunkRequest>(&bytes) {
                    Ok(req) => parsed_request = Some(req),
                    Err(err) => {
                        lease.guard.cleanup_now().await;
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({ "error": format!("invalid EncodeChunkRequest JSON: {err}") })),
                        )
                            .into_response();
                    }
                }
            } else if field_name == "payload" {
                let mut file = match tokio::fs::File::create(&lease.input_path).await {
                    Ok(f) => f,
                    Err(err) => {
                        lease.guard.cleanup_now().await;
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({ "error": format!("create in.mkv: {err}") })),
                        )
                            .into_response();
                    }
                };
                let mut hasher = Sha256::new();
                let mut field = next_field;
                while let Some(chunk_res) = field.chunk().await.transpose() {
                    let chunk = match chunk_res {
                        Ok(c) => c,
                        Err(err) => {
                            drop(file);
                            lease.guard.cleanup_now().await;
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(serde_json::json!({ "error": format!("upload stream error: {err}") })),
                            )
                                .into_response();
                        }
                    };
                    uploaded_bytes = uploaded_bytes.saturating_add(chunk.len() as u64);
                    if uploaded_bytes > max_input_bytes {
                        drop(file);
                        lease.guard.cleanup_now().await;
                        return (
                            StatusCode::PAYLOAD_TOO_LARGE,
                            Json(serde_json::json!({
                                "error": "payload_too_large",
                                "limit_bytes": max_input_bytes,
                            })),
                        )
                            .into_response();
                    }
                    hasher.update(&chunk);
                    if let Err(err) = file.write_all(&chunk).await {
                        drop(file);
                        lease.guard.cleanup_now().await;
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({ "error": format!("write in.mkv: {err}") })),
                        )
                            .into_response();
                    }
                }
                if let Err(err) = file.flush().await {
                    drop(file);
                    lease.guard.cleanup_now().await;
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({ "error": format!("flush in.mkv: {err}") })),
                    )
                        .into_response();
                }
                uploaded_sha256 = Some(hex::encode(hasher.finalize()));
            }
        }

        let Some(request) = parsed_request else {
            lease.guard.cleanup_now().await;
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "missing 'request' multipart field" })),
            )
                .into_response();
        };
        let Some(actual_sha) = uploaded_sha256 else {
            lease.guard.cleanup_now().await;
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "missing 'payload' multipart field" })),
            )
                .into_response();
        };

        if let Err(err) = request.spec.validate() {
            lease.guard.cleanup_now().await;
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": err.to_string() })),
            )
                .into_response();
        }

        if !request.input_sha256.is_empty() && actual_sha != request.input_sha256 {
            lease.guard.cleanup_now().await;
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "input_sha256_mismatch",
                    "expected": request.input_sha256,
                    "actual": actual_sha,
                })),
            )
                .into_response();
        }

        let upload_ms = upload_started.elapsed().as_millis() as u64;
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(16);
        let cancel = state.shutdown.child_token();
        let cancel_worker = cancel.clone();
        let engine = Arc::clone(&state.engine);
        let worker_id = Arc::clone(&state.worker_id);

        state.tasks.spawn(async move {
            let progress_tx = tx.clone();
            let last_sent = Arc::new(std::sync::Mutex::new(
                Instant::now()
                    .checked_sub(Duration::from_secs(5))
                    .unwrap_or_else(Instant::now),
            ));
            let on_progress = Arc::new(move |prog: ChunkProgress| {
                let should_send = {
                    let mut guard = last_sent.lock().expect("progress lock poisoned");
                    if guard.elapsed() >= Duration::from_millis(500) {
                        *guard = Instant::now();
                        true
                    } else {
                        false
                    }
                };
                if should_send && let Ok(frame) = encode_frame(&EncodeFrame::Progress(prog)) {
                    let _ = progress_tx.try_send(Ok(frame));
                }
            });

            // Send an initial progress keepalive right away so proxies observe active streaming.
            if let Ok(init_frame) = encode_frame(&EncodeFrame::Progress(ChunkProgress {
                frame: 0,
                out_time_us: 0,
                fps: 0.0,
                speed: 0.0,
            })) {
                let _ = tx.send(Ok(init_frame)).await;
            }

            let encode_res = engine
                .execute_admitted_remote(
                    &mut lease,
                    &request,
                    upload_ms,
                    on_progress,
                    cancel_worker.clone(),
                )
                .await;

            match encode_res {
                Ok(receipt) => {
                    if let Ok(frame) = encode_frame(&EncodeFrame::Receipt(receipt))
                        && tx.send(Ok(frame)).await.is_err()
                    {
                        lease.guard.cleanup_now().await;
                        return;
                    }
                    match tokio::fs::File::open(&lease.output_path).await {
                        Ok(mut file) => {
                            let mut buf = vec![0_u8; MAX_PAYLOAD_CHUNK_BYTES];
                            loop {
                                if cancel_worker.is_cancelled() {
                                    break;
                                }
                                match file.read(&mut buf).await {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        let slice = Bytes::copy_from_slice(&buf[..n]);
                                        if let Ok(frame) =
                                            encode_frame(&EncodeFrame::PayloadChunk(slice))
                                            && tx.send(Ok(frame)).await.is_err()
                                        {
                                            break;
                                        }
                                    }
                                    Err(err) => {
                                        let fail = ChunkFailureReceipt {
                                            job_id: request.correlation.job_id.clone(),
                                            chunk_id: request.correlation.chunk_id,
                                            attempt_id: request.correlation.attempt_id,
                                            worker_id: worker_id.as_ref().clone(),
                                            deterministic: false,
                                            message: format!("error reading out.mkv: {err}"),
                                            exit_code: None,
                                            stderr_tail: String::new(),
                                        };
                                        if let Ok(frame) = encode_frame(&EncodeFrame::Error(fail)) {
                                            let _ = tx.send(Ok(frame)).await;
                                        }
                                        break;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            let fail = ChunkFailureReceipt {
                                job_id: request.correlation.job_id.clone(),
                                chunk_id: request.correlation.chunk_id,
                                attempt_id: request.correlation.attempt_id,
                                worker_id: worker_id.as_ref().clone(),
                                deterministic: false,
                                message: format!("failed opening out.mkv: {err}"),
                                exit_code: None,
                                stderr_tail: String::new(),
                            };
                            if let Ok(frame) = encode_frame(&EncodeFrame::Error(fail)) {
                                let _ = tx.send(Ok(frame)).await;
                            }
                        }
                    }
                }
                Err(DomainError::Cancelled) => {}
                Err(err) => {
                    let (exit_code, stderr_tail) = match &err {
                        DomainError::EncodeFailed {
                            exit_code,
                            stderr_tail,
                            ..
                        } => (*exit_code, stderr_tail.clone()),
                        _ => (None, String::new()),
                    };
                    let fail = ChunkFailureReceipt {
                        job_id: request.correlation.job_id.clone(),
                        chunk_id: request.correlation.chunk_id,
                        attempt_id: request.correlation.attempt_id,
                        worker_id: worker_id.as_ref().clone(),
                        deterministic: err.is_deterministic(),
                        message: err.to_string(),
                        exit_code,
                        stderr_tail,
                    };
                    if let Ok(frame) = encode_frame(&EncodeFrame::Error(fail)) {
                        let _ = tx.send(Ok(frame)).await;
                    }
                }
            }

            lease.guard.cleanup_now().await;
        });

        let stream = CancelOnDropStream { rx, cancel };
        let mut resp = Response::new(Body::from_stream(stream));
        *resp.status_mut() = StatusCode::OK;
        let hdrs = resp.headers_mut();
        hdrs.insert(
            CONTENT_TYPE,
            HeaderValue::from_static(ENCODE_STREAM_CONTENT_TYPE),
        );
        hdrs.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        hdrs.insert(
            HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        );
        resp
    }
    .instrument(span)
    .await
}
