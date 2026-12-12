//! TLS 1.3 HTTP/2 `HttpChunkExecutor` backed by `reqwest 0.13` with `tls_backend_preconfigured`.

use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ferris_swarm_domain::{
    BoxFuture, CapabilitiesResponse, CapacityHint, ChunkExecutor, ChunkPayload, ChunkReceipt,
    DomainError, EncodeChunkRequest, PeerRecord, ProgressCallback,
};
use futures::StreamExt;
use reqwest::StatusCode;
use reqwest::multipart::{Form, Part};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;

use crate::framing::{EncodeFrame, FrameDecoder};
use crate::tls::build_client_tls_config;

/// Configurable client HTTP/2 keepalive and connect timers (injectable for fast tests).
#[derive(Debug, Clone, Copy)]
pub struct ClientTimingConfig {
    pub connect_timeout: Duration,
    pub http2_keep_alive_interval: Duration,
    pub http2_keep_alive_timeout: Duration,
}

impl Default for ClientTimingConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            http2_keep_alive_interval: Duration::from_secs(15),
            http2_keep_alive_timeout: Duration::from_secs(20),
        }
    }
}

/// Remote HTTP/2 [`ChunkExecutor`] communicating with one paired or static worker.
#[derive(Clone)]
pub struct HttpChunkExecutor {
    worker_id: String,
    endpoint: String,
    token: String,
    client: reqwest::Client,
}

impl fmt::Debug for HttpChunkExecutor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpChunkExecutor")
            .field("worker_id", &self.worker_id)
            .field("endpoint", &self.endpoint)
            .field("token", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl HttpChunkExecutor {
    /// Builds a TLS 1.3 HTTP/2 client configured with leaf cert pinning (or system WebPKI roots).
    pub fn new(
        worker_id: String,
        mut endpoint: String,
        token: String,
        pinned_cert_sha256: Option<[u8; 32]>,
        timing: ClientTimingConfig,
    ) -> Result<Self, DomainError> {
        let tls_cfg = build_client_tls_config(pinned_cert_sha256)?;
        let client = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .tls_backend_preconfigured(tls_cfg)
            .connect_timeout(timing.connect_timeout)
            .http2_keep_alive_interval(Some(timing.http2_keep_alive_interval))
            .http2_keep_alive_timeout(timing.http2_keep_alive_timeout)
            .http2_keep_alive_while_idle(true)
            .build()
            .map_err(|err| {
                DomainError::Transport(format!("failed building HTTP/2 client: {err}"))
            })?;

        endpoint.truncate(endpoint.trim_end_matches('/').len());
        Ok(Self {
            worker_id,
            endpoint,
            token,
            client,
        })
    }

    /// Constructs an [`HttpChunkExecutor`] from a [`PeerRecord`].
    pub fn from_peer_record(
        record: &PeerRecord,
        timing: ClientTimingConfig,
    ) -> Result<Self, DomainError> {
        let token = record.resolve_token()?;
        let pin = record.parsed_cert_pin()?;
        Self::new(
            record.worker_id.clone(),
            record.endpoint.clone(),
            token,
            pin,
            timing,
        )
    }

    /// Probes unauthenticated `GET /healthz` over TLS.
    pub async fn healthz(&self) -> Result<bool, DomainError> {
        let url = format!("{}/healthz", self.endpoint);
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|err| map_reqwest_error(&self.worker_id, &err))?;
        Ok(resp.status().is_success())
    }
}

impl ChunkExecutor for HttpChunkExecutor {
    fn worker_id(&self) -> &str {
        &self.worker_id
    }

    fn is_local(&self) -> bool {
        false
    }

    fn capabilities(&self) -> BoxFuture<'_, Result<CapabilitiesResponse, DomainError>> {
        Box::pin(async move {
            let url = format!("{}/v1/capabilities", self.endpoint);
            let resp = self
                .client
                .get(url)
                .bearer_auth(&self.token)
                .send()
                .await
                .map_err(|err| map_reqwest_error(&self.worker_id, &err))?;

            match resp.status() {
                StatusCode::OK => resp.json::<CapabilitiesResponse>().await.map_err(|err| {
                    DomainError::Transport(format!("invalid /v1/capabilities JSON: {err}"))
                }),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    Err(DomainError::AuthenticationFailed)
                },
                other => {
                    let body = resp.text().await.unwrap_or_default();
                    Err(DomainError::Transport(format!(
                        "GET /v1/capabilities returned HTTP {other}: {body}"
                    )))
                },
            }
        })
    }

    fn encode_chunk(
        &self,
        request: EncodeChunkRequest,
        payload: ChunkPayload,
        output_part_path: PathBuf,
        on_progress: ProgressCallback,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ChunkReceipt, DomainError>> {
        Box::pin(async move {
            let ChunkPayload::StagedFile {
                path,
                size_bytes,
                sha256,
            } = payload
            else {
                return Err(DomainError::InvalidInput(
                    "HttpChunkExecutor requires ChunkPayload::StagedFile".into(),
                ));
            };

            let mut req_meta = request;
            req_meta.input_bytes = size_bytes;
            req_meta.input_sha256 = sha256;

            let req_json = serde_json::to_vec(&req_meta).map_err(|err| {
                DomainError::InvalidInput(format!("serialize EncodeChunkRequest: {err}"))
            })?;

            let file = tokio::fs::File::open(&path).await.map_err(|err| {
                DomainError::Io(format!(
                    "failed opening staged chunk {}: {err}",
                    path.display()
                ))
            })?;
            let body_stream = reqwest::Body::wrap_stream(ReaderStream::new(file));

            let form = Form::new()
                .part(
                    "request",
                    Part::bytes(req_json)
                        .file_name("request.json")
                        .mime_str("application/json")
                        .expect("valid mime"),
                )
                .part(
                    "payload",
                    Part::stream_with_length(body_stream, size_bytes)
                        .file_name("in.mkv")
                        .mime_str("video/x-matroska")
                        .expect("valid mime"),
                );

            let url = format!("{}/v1/chunks/encode", self.endpoint);
            let send_fut = self
                .client
                .post(url)
                .bearer_auth(&self.token)
                .header("x-job-id", &req_meta.correlation.job_id)
                .header("x-chunk-id", req_meta.correlation.chunk_id.to_string())
                .header("x-attempt-id", req_meta.correlation.attempt_id.to_string())
                .multipart(form)
                .send();

            let resp = tokio::select! {
                () = cancel.cancelled() => return Err(DomainError::Cancelled),
                res = send_fut => res.map_err(|err| map_reqwest_error(&self.worker_id, &err))?,
            };

            match resp.status() {
                StatusCode::OK => {},
                StatusCode::TOO_MANY_REQUESTS => {
                    let hint = resp.json::<CapacityHint>().await.unwrap_or(CapacityHint {
                        free_slots: 0,
                        total_slots: 1,
                        estimated_wait_ms: 2_000,
                        ewma_fps: 0.0,
                    });
                    return Err(DomainError::WorkerSaturated(hint));
                },
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    return Err(DomainError::AuthenticationFailed);
                },
                StatusCode::PAYLOAD_TOO_LARGE => {
                    let val: serde_json::Value = resp.json().await.unwrap_or_default();
                    let limit_bytes = val
                        .get("limit_bytes")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    return Err(DomainError::PayloadTooLarge { limit_bytes });
                },
                StatusCode::SERVICE_UNAVAILABLE => {
                    let val: serde_json::Value = resp.json().await.unwrap_or_default();
                    return Err(DomainError::DiskHeadroomLow {
                        available_bytes: val
                            .get("available_bytes")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0),
                        required_bytes: val
                            .get("required_bytes")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0),
                    });
                },
                StatusCode::BAD_REQUEST => {
                    let body = resp.text().await.unwrap_or_default();
                    return Err(DomainError::InvalidInput(format!(
                        "worker rejected request (400): {body}"
                    )));
                },
                other => {
                    let body = resp.text().await.unwrap_or_default();
                    return Err(DomainError::Transport(format!(
                        "worker returned HTTP {other}: {body}"
                    )));
                },
            }

            if let Some(parent) = output_part_path.parent() {
                tokio::fs::create_dir_all(parent).await.map_err(|err| {
                    DomainError::Io(format!("failed creating part parent dir: {err}"))
                })?;
            }
            let mut out_file = tokio::fs::File::create(&output_part_path)
                .await
                .map_err(|err| {
                    DomainError::Io(format!(
                        "failed creating output part {}: {err}",
                        output_part_path.display()
                    ))
                })?;

            let mut decoder = FrameDecoder::new();
            let mut hasher = Sha256::new();
            let mut received_bytes: u64 = 0;
            let mut receipt: Option<ChunkReceipt> = None;
            let mut download_started: Option<Instant> = None;
            let mut byte_stream = resp.bytes_stream();

            loop {
                let next_chunk = tokio::select! {
                    () = cancel.cancelled() => {
                        drop(out_file);
                        let _ = tokio::fs::remove_file(&output_part_path).await;
                        return Err(DomainError::Cancelled);
                    }
                    item = byte_stream.next() => item,
                };

                let Some(chunk_res) = next_chunk else {
                    break;
                };
                let bytes = chunk_res.map_err(|err| map_reqwest_error(&self.worker_id, &err))?;
                decoder.push(&bytes);

                while let Some(frame) = decoder.next_frame()? {
                    match frame {
                        EncodeFrame::Progress(p) => {
                            on_progress(p);
                        },
                        EncodeFrame::Receipt(r) => {
                            receipt = Some(r);
                            download_started = Some(Instant::now());
                        },
                        EncodeFrame::PayloadChunk(data) => {
                            if receipt.is_none() {
                                return Err(DomainError::Transport(
                                    "received payload chunk before ChunkReceipt".into(),
                                ));
                            }
                            hasher.update(&data);
                            received_bytes = received_bytes.saturating_add(data.len() as u64);
                            out_file.write_all(&data).await.map_err(|err| {
                                DomainError::Io(format!("failed writing .part chunk: {err}"))
                            })?;
                        },
                        EncodeFrame::Error(fail) => {
                            drop(out_file);
                            let _ = tokio::fs::remove_file(&output_part_path).await;
                            return Err(DomainError::EncodeFailed {
                                exit_code: fail.exit_code,
                                stderr_tail: if fail.stderr_tail.is_empty() {
                                    fail.message
                                } else {
                                    fail.stderr_tail
                                },
                                deterministic: fail.deterministic,
                            });
                        },
                    }
                }
            }

            if decoder.has_trailing_bytes() {
                return Err(DomainError::Transport(
                    "truncated response frame at EOF".into(),
                ));
            }

            out_file
                .flush()
                .await
                .map_err(|err| DomainError::Io(format!("flush .part failed: {err}")))?;
            drop(out_file);

            let mut receipt = receipt.ok_or_else(|| {
                DomainError::Transport("stream ended without ChunkReceipt".into())
            })?;

            if received_bytes != receipt.encoded_bytes {
                return Err(DomainError::ChunkVerificationFailed {
                    chunk_id: receipt.chunk_id,
                    reason: format!(
                        "byte count mismatch: receipt expected {}, received {received_bytes}",
                        receipt.encoded_bytes
                    ),
                });
            }

            let actual_sha = hex::encode(hasher.finalize());
            if actual_sha != receipt.output_sha256 {
                return Err(DomainError::ChunkVerificationFailed {
                    chunk_id: receipt.chunk_id,
                    reason: format!(
                        "SHA-256 mismatch: receipt {}, actual {actual_sha}",
                        receipt.output_sha256
                    ),
                });
            }

            receipt.download_ms = download_started.map_or(0, |t| t.elapsed().as_millis() as u64);
            Ok(receipt)
        })
    }
}

fn map_reqwest_error(worker_id: &str, err: &reqwest::Error) -> DomainError {
    let msg = format!("{err:?}");
    if msg.contains("ApplicationVerificationFailure") || msg.contains("InvalidCertificate") {
        return DomainError::CertificatePinMismatch {
            worker_id: worker_id.to_string(),
            expected: "pinned-leaf-sha256".to_string(),
            actual: "mismatched-certificate".to_string(),
        };
    }
    DomainError::Transport(format!("worker {worker_id} transport error: {err}"))
}
