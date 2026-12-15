//! FFmpeg/ffprobe media indexing, incremental `av-scenechange` splitting, safe argv compilation,
//! pre-concatenation verification, and atomic remuxing.

pub mod ffmpeg_cmd;
pub mod probe;
pub mod remux;
pub mod splitter;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ferris_swarm_domain::traits::{BoxFuture, ChunkPlanCallback, MediaPipeline, SplitOptions};
use ferris_swarm_domain::{ChunkPlan, DomainError, EncodeSpec, SourceMetadata, VerifiedChunkInfo};
use tokio_util::sync::CancellationToken;

/// Configurable paths for external FFmpeg/ffprobe binaries (injectable for deterministic tests).
#[derive(Debug, Clone)]
pub struct MediaTools {
    pub ffmpeg_bin: PathBuf,
    pub ffprobe_bin: PathBuf,
}

impl Default for MediaTools {
    fn default() -> Self {
        Self {
            ffmpeg_bin: PathBuf::from("ffmpeg"),
            ffprobe_bin: PathBuf::from("ffprobe"),
        }
    }
}

impl MediaTools {
    /// Checks that both `ffmpeg` and `ffprobe` are resolvable in `PATH` or as explicit files.
    pub fn ensure_available(&self) -> Result<(), DomainError> {
        if !self.ffmpeg_bin.is_file() && which::which(&self.ffmpeg_bin).is_err() {
            return Err(DomainError::MediaProbeFailed(format!(
                "could not find {}. Install FFmpeg and put ffmpeg and ffprobe on PATH.",
                self.ffmpeg_bin.display()
            )));
        }
        if !self.ffprobe_bin.is_file() && which::which(&self.ffprobe_bin).is_err() {
            return Err(DomainError::MediaProbeFailed(format!(
                "could not find {}. Install FFmpeg with ffprobe and put both tools on PATH.",
                self.ffprobe_bin.display()
            )));
        }
        Ok(())
    }
}

/// Hard security bounds enforced by workers before encoding an uploaded chunk.
#[derive(Debug, Clone, Copy)]
pub struct InputBoundsConfig {
    pub max_video_streams: usize,
    pub max_non_video_streams: usize,
    pub max_width: u32,
    pub max_height: u32,
    pub max_frames: u64,
    pub probe_timeout_secs: u64,
}

impl Default for InputBoundsConfig {
    fn default() -> Self {
        Self {
            max_video_streams: 1,
            max_non_video_streams: 0,
            max_width: 8192,
            max_height: 4320,
            max_frames: 2000,
            probe_timeout_secs: 15,
        }
    }
}

/// Concrete [`MediaPipeline`] implementation backed by `ffmpeg`, `ffprobe`, and `av-scenechange`.
#[derive(Debug, Clone, Default)]
pub struct FfmpegMediaPipeline {
    pub tools: MediaTools,
    prepared: Option<(PathBuf, Arc<probe::SourceIndex>)>,
    output_policy: remux::OutputPolicy,
}

impl FfmpegMediaPipeline {
    /// Creates a pipeline using explicit FFmpeg/ffprobe binary paths.
    pub fn new(tools: MediaTools) -> Self {
        Self {
            tools,
            ..Self::default()
        }
    }

    /// Prepare one job, reusing its packet index for scene detection instead
    /// of reading the whole source a second time before dispatch.
    pub async fn prepare(
        mut self,
        source: &Path,
        policy: remux::OutputPolicy,
    ) -> Result<(Self, SourceMetadata), DomainError> {
        let stamp = ferris_swarm_domain::chunk::FileStamp::read(source)?;
        let mut index = probe::index_source(&self.tools, source).await?;
        index.metadata.remux.source_stamp = Some(stamp);
        index.metadata.check_source(source)?;
        let metadata = index.metadata.clone();
        self.prepared = Some((source.to_owned(), Arc::new(index)));
        self.output_policy = policy;
        Ok((self, metadata))
    }
}

impl MediaPipeline for FfmpegMediaPipeline {
    fn probe_source<'a>(
        &'a self,
        source: &'a Path,
    ) -> BoxFuture<'a, Result<SourceMetadata, DomainError>> {
        Box::pin(async move {
            let index = probe::index_source(&self.tools, source).await?;
            Ok(index.metadata)
        })
    }

    fn run_incremental_split<'a>(
        &'a self,
        source: &'a Path,
        options: SplitOptions,
        on_chunk: ChunkPlanCallback,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<u32, DomainError>> {
        Box::pin(async move {
            if let Some((path, index)) = &self.prepared
                && path == source
            {
                return splitter::split_indexed(
                    &self.tools,
                    source,
                    index,
                    options,
                    on_chunk,
                    cancel,
                )
                .await;
            }
            splitter::run_incremental_split(&self.tools, source, options, on_chunk, cancel).await
        })
    }

    fn stage_chunk_slice<'a>(
        &'a self,
        source: &'a Path,
        plan: &'a ChunkPlan,
        dest_path: &'a Path,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<(u64, String), DomainError>> {
        Box::pin(async move {
            splitter::stage_chunk_slice(&self.tools, source, plan, dest_path, cancel).await
        })
    }

    fn verify_encoded_chunk<'a>(
        &'a self,
        chunk_path: &'a Path,
        plan: &'a ChunkPlan,
        spec: &'a EncodeSpec,
        source_meta: &'a SourceMetadata,
    ) -> BoxFuture<'a, Result<VerifiedChunkInfo, DomainError>> {
        Box::pin(async move {
            probe::verify_encoded_chunk(&self.tools, chunk_path, plan, spec, source_meta).await
        })
    }

    fn remux_chunks<'a>(
        &'a self,
        source: &'a Path,
        chunks: &'a [(ChunkPlan, PathBuf)],
        source_meta: &'a SourceMetadata,
        output_path: &'a Path,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<(), DomainError>> {
        Box::pin(async move {
            remux::remux_with_policy(
                &self.tools,
                source,
                chunks,
                source_meta,
                output_path,
                self.output_policy,
                cancel,
            )
            .await
        })
    }
}
