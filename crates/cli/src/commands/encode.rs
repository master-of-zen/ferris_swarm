use std::{collections::BTreeMap, io::ErrorKind, path::Path, sync::Arc};

use ferris_swarm_domain::{
    DomainError, EncodeSpec, FpsMode, JobConfig, JobEvent, PixelFormat, RateControl,
    chunk::FileStamp,
};
use ferris_swarm_media::{FfmpegMediaPipeline, remux::OutputPolicy};
use ferris_swarm_scheduler::{JobEventCallback, JobRunner, ManifestStore, ResumePolicy};
use tokio_util::sync::CancellationToken;

use crate::{Result, cli::Encode, config::Config, invalid, progress};

fn check_destination(input: &Path, output: &Path) -> Result<Option<FileStamp>> {
    let existing = match output.symlink_metadata() {
        Ok(meta) if !meta.is_file() => {
            return Err(invalid(format!(
                "{} must be a regular file, not a directory or symbolic link",
                output.display()
            )));
        },
        Ok(_) if output.canonicalize()? == input => {
            return Err(invalid(
                "input and output must be different files. Choose another .mkv destination.",
            ));
        },
        Ok(_) => Some(FileStamp::read(output)?),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => {
            return Err(DomainError::Io(format!(
                "cannot inspect {} ({e})",
                output.display()
            )));
        },
    };
    if !output
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv"))
    {
        return Err(invalid(format!(
            "Ferris Swarm writes Matroska. Choose an output ending in .mkv instead of {}.",
            output.display()
        )));
    }
    Ok(existing)
}

// Final remux needs a writable sibling for atomic publication. Check the
// closest existing parent even when a preview targets a new nested folder.
fn check_output_directory(output: &Path) -> Result<()> {
    let absolute = std::path::absolute(output)?;
    for parent in absolute.ancestors().skip(1) {
        if parent.try_exists()? {
            tempfile::tempfile_in(parent).map_err(|err| {
                DomainError::Io(format!(
                    "cannot write to {} ({err}). Choose a writable output directory.",
                    parent.display()
                ))
            })?;
            return Ok(());
        }
    }
    Err(DomainError::Io(format!(
        "no parent directory for {}",
        output.display()
    )))
}

// Check user-specified settings before running the full packet scan. Source-dependent
// values are resolved and validated again once the input is indexed.
pub fn requested_spec(cfg: &Config, args: &Encode) -> Result<EncodeSpec> {
    let mut options = BTreeMap::new();
    for item in &args.options {
        let (key, value) = item
            .split_once('=')
            .ok_or_else(|| invalid("expected --codec-option key=value"))?;
        if options.insert(key.to_owned(), value.to_owned()).is_some() {
            return Err(invalid(format!("duplicate codec option {key}")));
        }
    }
    let spec = EncodeSpec {
        codec: args.pool.codec.unwrap_or(cfg.media.codec),
        rate_control: RateControl::from_crf_f32(args.crf.unwrap_or(cfg.media.crf))?,
        preset: args.preset.or(cfg.media.preset),
        pixel_format: args
            .pool
            .pixel_format
            .or(cfg.media.pixel_format)
            .unwrap_or(PixelFormat::Yuv420p),
        fps_mode: FpsMode::VfrPassthrough,
        color: ferris_swarm_domain::ColorMetadata::default(),
        codec_options: options,
    };
    spec.validate()?;
    Ok(spec)
}

pub async fn run(cfg: &Config, args: Encode, cancel: CancellationToken) -> Result<()> {
    let emit = progress::renderer(args.progress, args.dry_run);
    let result = execute(cfg, args, cancel, emit, None).await;
    if matches!(
        result,
        Err(DomainError::Cancelled
            | DomainError::Transport(_)
            | DomainError::EncodeFailed { .. }
            | DomainError::StalledEncode { .. }
            | DomainError::Io(_))
    ) {
        eprintln!(
            "Rerun the same encode command to reuse verified chunks. Omit --fresh when resuming."
        );
    }
    result
}

pub async fn execute(
    cfg: &Config,
    args: Encode,
    cancel: CancellationToken,
    emit: JobEventCallback,
    session: Option<super::workers::Session<'_>>,
) -> Result<()> {
    for path in [&args.input, &args.output, &cfg.client.work_dir] {
        if path.to_str().is_none() {
            return Err(invalid(format!(
                "Use a UTF-8 filename for {} so progress and saved jobs can record it.",
                path.display()
            )));
        }
    }
    if cfg.client.work_dir.to_string_lossy().contains(['\r', '\n']) {
        return Err(invalid(
            "Use a --work-dir without line breaks for the FFmpeg concat list.",
        ));
    }
    let input = args
        .input
        .canonicalize()
        .map_err(|e| DomainError::MediaProbeFailed(format!("{} ({e})", args.input.display())))?;
    if !input.is_file() {
        return Err(DomainError::MediaProbeFailed(format!(
            "{} is not a video file",
            args.input.display()
        )));
    }
    let existing = check_destination(&input, &args.output)?;
    let resume_policy = if args.fresh {
        ResumePolicy::Fresh
    } else if args.resume {
        ResumePolicy::UseManifestSpec
    } else {
        ResumePolicy::Safe
    };
    let saved = if args.fresh && (args.overwrite || existing.is_none()) {
        None
    } else if args.resume || args.dry_run || existing.is_some() {
        ManifestStore::preview(&cfg.client.work_dir, &input, &args.output, resume_policy)?
    } else {
        None
    };
    let policy = match existing {
        _ if args.overwrite => OutputPolicy::Replace,
        None => OutputPolicy::Create,
        Some(stamp) if saved.as_ref().and_then(|s| s.published_output) == Some(stamp) => {
            OutputPolicy::IfUnchanged(stamp)
        },
        Some(_) => {
            return Err(invalid(format!(
                "{} already exists. Choose another output or use --overwrite to replace it after a successful encode.",
                args.output.display()
            )));
        },
    };
    let mut spec = if args.resume {
        saved.as_ref().ok_or_else(|| invalid(
            "no saved job for these paths. Check --work-dir or omit --resume to start a new job.",
        ))?.spec.clone()
    } else {
        requested_spec(cfg, &args)?
    };
    check_output_directory(&args.output)?;
    emit(JobEvent::Preparing {
        input_path: args.input,
        output_path: args.output.clone(),
    });
    let (prepared, executors) = tokio::select! {
        () = cancel.cancelled() => return Err(DomainError::Cancelled),
        result = async {
            tokio::try_join!(
                FfmpegMediaPipeline::default().prepare(&input, policy),
                super::workers::candidates(cfg, &args.pool, spec.codec, session.is_none(), session),
            )
        } => result?,
    };
    let (media, metadata) = prepared;
    if !args.resume {
        if args.pool.pixel_format.or(cfg.media.pixel_format).is_none() {
            spec.pixel_format = metadata.pixel_format.parse().map_err(|_| invalid(format!(
                "source format {} requires conversion. Try --pixel-format yuv420p or yuv420p10le.",
                metadata.pixel_format
            )))?;
        }
        spec.fps_mode = metadata.fps_mode;
        spec.color = metadata.color.clone();
    }
    spec.validate()?;
    spec.validate_dimensions(metadata.width, metadata.height)?;
    emit(JobEvent::EncodePlan {
        width: metadata.width,
        height: metadata.height,
        total_frames: metadata.total_frames,
        source_format: metadata.pixel_format.clone(),
        spec: Box::new(spec.clone()),
        timed_text_tracks: metadata.remux.mov_text_subtitles.len(),
        video_tracks: metadata.remux.video_tracks,
    });
    let local_mode = args.pool.local.unwrap_or(cfg.client.local_mode);
    let runner = JobRunner::new(Arc::new(media), executors);
    if args.dry_run {
        let prior = saved.filter(|_| !args.fresh);
        if let Some(job) = &prior {
            let diffs = job.spec.diff(&spec);
            if !diffs.is_empty() {
                return Err(DomainError::ResumeSpecMismatch { diffs });
            }
        }
        let locked = prior.as_ref().and_then(|s| s.compatibility_hash.as_deref());
        tokio::select! {
            () = cancel.cancelled() => return Err(DomainError::Cancelled),
            result = runner.inspect_pool_for_spec(&spec, local_mode, locked, emit.clone()) => result?,
        };
        emit(JobEvent::DryRunComplete {
            saved_chunks: prior.map_or(0, |job| job.committed),
        });
        return Ok(());
    }
    let job = JobConfig {
        source_path: input,
        output_path: args.output,
        work_dir: cfg.client.work_dir.clone(),
        spec,
        local_mode,
        resume_policy,
        max_chunk_retries: cfg.client.max_chunk_retries,
        sub_gop_max_byte_ratio: cfg.media.sub_gop_max_byte_ratio,
        sub_gop_max_frame_ratio: cfg.media.sub_gop_max_frame_ratio,
        max_merged_frames: cfg.media.max_merged_frames,
        max_merged_bytes: cfg.media.max_merged_bytes,
    };
    runner
        .run_with_metadata(job, emit, cancel, Some(metadata))
        .await
}
