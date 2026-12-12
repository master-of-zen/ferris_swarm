//! Ordered concat demuxer remuxing with VFR duration preservation and atomic rename.

use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use ferris_swarm_domain::{ChunkPlan, DomainError, FpsMode, SourceMetadata};
use tempfile::NamedTempFile;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::MediaTools;
use crate::ffmpeg_cmd::format_us_as_seconds;

/// Concatenates verified chunk `.mkv` files with original non-video streams into `output_path`
/// using a sibling temporary file and atomic rename.
pub async fn remux_chunks(
    tools: &MediaTools,
    source: &Path,
    chunks: &[(ChunkPlan, PathBuf)],
    source_meta: &SourceMetadata,
    output_path: &Path,
    cancel: CancellationToken,
) -> Result<(), DomainError> {
    if chunks.is_empty() {
        return Err(DomainError::MediaProbeFailed(
            "cannot remux zero encoded chunks".into(),
        ));
    }

    let mut ordered: Vec<&(ChunkPlan, PathBuf)> = chunks.iter().collect();
    ordered.sort_by_key(|(plan, _)| plan.chunk_id);

    let parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|err| DomainError::Io(format!("failed creating output dir: {err}")))?;

    let mut concat_manifest = String::new();
    let is_vfr = matches!(source_meta.fps_mode, FpsMode::VfrPassthrough);
    for (plan, path) in &ordered {
        let abs = path.canonicalize().unwrap_or_else(|_| path.clone());
        let escaped = abs.to_string_lossy().replace('\'', "'\\''");
        writeln!(concat_manifest, "file '{escaped}'").expect("writing to String");
        if is_vfr && plan.duration_us > 0 {
            writeln!(
                concat_manifest,
                "duration {}",
                format_us_as_seconds(plan.duration_us as i64)
            )
            .expect("writing to String");
        }
    }

    let concat_file = NamedTempFile::new_in(parent)
        .map_err(|err| DomainError::Io(format!("failed creating concat list: {err}")))?;
    tokio::fs::write(concat_file.path(), concat_manifest.as_bytes())
        .await
        .map_err(|err| DomainError::Io(format!("failed writing concat list: {err}")))?;

    let tmp_out = NamedTempFile::new_in(parent)
        .map_err(|err| DomainError::Io(format!("failed creating temp output file: {err}")))?;
    let tmp_out_path = tmp_out.path().to_path_buf();

    let mut cmd = Command::new(&tools.ffmpeg_bin);
    cmd.args([
        "-nostdin",
        "-y",
        "-hide_banner",
        "-loglevel",
        "warning",
        "-protocol_whitelist",
        "file,pipe",
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
    ])
    .arg(concat_file.path());

    let has_non_video =
        source_meta.has_audio || source_meta.has_subtitles || source_meta.has_attachments;
    if has_non_video {
        cmd.arg("-i").arg(source);
        cmd.args(["-map", "0:v:0"]);
        if source_meta.has_audio {
            cmd.args(["-map", "1:a?"]);
        }
        if source_meta.has_subtitles {
            cmd.args(["-map", "1:s?"]);
        }
        if source_meta.has_attachments {
            cmd.args(["-map", "1:t?"]);
        }
        cmd.args(["-map_chapters", "1"]);
    } else {
        cmd.args(["-map", "0:v:0"]);
    }

    cmd.args(["-c", "copy", "-f", "matroska"])
        .arg(&tmp_out_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let child = cmd.spawn().map_err(|err| {
        DomainError::MediaProbeFailed(format!("failed spawning remux ffmpeg: {err}"))
    })?;

    let out = tokio::select! {
        () = cancel.cancelled() => {
            return Err(DomainError::Cancelled);
        }
        res = child.wait_with_output() => {
            res.map_err(|err| DomainError::Io(format!("remux ffmpeg wait failed: {err}")))?
        }
    };

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(DomainError::MediaProbeFailed(format!(
            "remux ffmpeg failed: {}",
            stderr.trim()
        )));
    }

    // Sync temp output and atomically replace destination path.
    let f = std::fs::File::open(&tmp_out_path)
        .map_err(|err| DomainError::Io(format!("failed opening remuxed temp file: {err}")))?;
    f.sync_all()
        .map_err(|err| DomainError::Io(format!("failed syncing remuxed temp file: {err}")))?;
    drop(f);

    tmp_out.persist(output_path).map_err(|err| {
        DomainError::Io(format!(
            "failed atomically persisting final output {}: {}",
            output_path.display(),
            err.error
        ))
    })?;

    Ok(())
}
