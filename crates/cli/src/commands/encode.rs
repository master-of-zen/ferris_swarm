use crate::{Result, cli::Encode, config::Config, invalid, progress};
use ferris_swarm_domain::{DomainError, EncodeSpec, JobConfig, MediaPipeline, RateControl};
use ferris_swarm_media::FfmpegMediaPipeline;
use ferris_swarm_scheduler::{JobRunner, ResumePolicy};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub async fn run(cfg: &Config, args: Encode, cancel: CancellationToken) -> Result<()> {
    let media = Arc::new(FfmpegMediaPipeline::default());
    let input = args
        .input
        .canonicalize()
        .map_err(|e| DomainError::MediaProbeFailed(format!("{} ({e})", args.input.display())))?;
    let mut options = std::collections::BTreeMap::new();
    for item in args.options {
        let (key, value) = item
            .split_once('=')
            .ok_or_else(|| invalid("expected --codec-option key=value"))?;
        if options.insert(key.to_owned(), value.to_owned()).is_some() {
            return Err(invalid(format!("duplicate codec option {key}")));
        }
    }
    let (metadata, executors) = tokio::select! {
        () = cancel.cancelled() => return Err(DomainError::Cancelled),
        result = async {tokio::try_join!(media.probe_source(&input),super::workers::candidates(cfg,&args.pool))} => result?,
    };
    let spec = EncodeSpec {
        codec: args.pool.codec.unwrap_or(cfg.media.codec),
        rate_control: RateControl::from_crf_f32(args.crf.unwrap_or(cfg.media.crf))?,
        preset: args.preset.or(cfg.media.preset),
        pixel_format: match args.pool.pixel_format.or(cfg.media.pixel_format) {
            Some(format) => format,
            None => metadata.pixel_format.parse().map_err(|_| {
                invalid(format!(
                    "source pixel format {} needs an explicit --pixel-format",
                    metadata.pixel_format
                ))
            })?,
        },
        fps_mode: metadata.fps_mode,
        color: metadata.color.clone(),
        codec_options: options,
    };
    let job = JobConfig {
        source_path: input,
        output_path: args.output,
        work_dir: cfg.client.work_dir.clone(),
        spec,
        local_mode: args.pool.local.unwrap_or(cfg.client.local_mode),
        resume_policy: if args.fresh {
            ResumePolicy::Fresh
        } else if args.resume {
            ResumePolicy::UseManifestSpec
        } else {
            ResumePolicy::Safe
        },
        max_chunk_retries: cfg.client.max_chunk_retries,
        sub_gop_max_byte_ratio: cfg.media.sub_gop_max_byte_ratio,
        sub_gop_max_frame_ratio: cfg.media.sub_gop_max_frame_ratio,
        max_merged_frames: cfg.media.max_merged_frames,
        max_merged_bytes: cfg.media.max_merged_bytes,
    };
    JobRunner::new(media, executors)
        .run_with_metadata(
            job,
            progress::renderer(args.progress),
            cancel,
            Some(metadata),
        )
        .await
}
