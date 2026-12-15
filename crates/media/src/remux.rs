//! Ordered concat demuxer remuxing with VFR duration preservation and atomic rename.

use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use ferris_swarm_domain::chunk::FileStamp;
use ferris_swarm_domain::{ChunkPlan, DomainError, SourceMetadata};
use tempfile::NamedTempFile;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::MediaTools;
use crate::ffmpeg_cmd::format_us_as_seconds;

/// Control publication separately from discarding resumable chunks.
#[derive(Clone, Copy, Debug, Default)]
pub enum OutputPolicy {
    #[default]
    Replace,
    Create,
    IfUnchanged(FileStamp),
}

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
    remux_with_policy(
        tools,
        source,
        chunks,
        source_meta,
        output_path,
        OutputPolicy::Replace,
        cancel,
    )
    .await
}

pub(crate) async fn remux_with_policy(
    tools: &MediaTools,
    source: &Path,
    chunks: &[(ChunkPlan, PathBuf)],
    source_meta: &SourceMetadata,
    output_path: &Path,
    policy: OutputPolicy,
    cancel: CancellationToken,
) -> Result<(), DomainError> {
    if chunks.is_empty() {
        return Err(DomainError::MediaProbeFailed(
            "cannot remux zero encoded chunks".into(),
        ));
    }
    source_meta.check_source(source)?;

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
    for (plan, path) in &ordered {
        let abs = path.canonicalize().unwrap_or_else(|_| path.clone());
        if abs.to_string_lossy().contains(['\r', '\n']) {
            return Err(DomainError::InvalidInput(
                "use a --work-dir without line breaks for the FFmpeg concat list".into(),
            ));
        }
        let escaped = abs.to_string_lossy().replace('\'', "'\\''");
        writeln!(concat_manifest, "file '{escaped}'").expect("writing to String");
        // Use the original cut boundaries even at constant frame rates. Summing
        // rounded Matroska durations causes cumulative drift at e.g. 24000/1001 fps.
        if plan.duration_us > 0 {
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
    ]);
    let metadata = &source_meta.remux;
    if metadata.video_offset_us != 0 {
        cmd.arg("-itsoffset")
            .arg(format_us_as_seconds(metadata.video_offset_us));
    }
    // Even video-only sources may carry chapters, a title and track metadata.
    cmd.arg("-i")
        .arg(concat_file.path())
        .args(["-protocol_whitelist", "file,pipe", "-i"])
        .arg(source)
        .args([
            "-map", "0:v:0", "-map", "1:a?", "-map", "1:s?", "-map", "1:t?",
        ]);
    cmd.args(["-map_metadata", "1", "-map_chapters", "1", "-c", "copy"]);
    // Explicit stream metadata mappings turn off automatic tag copying on *all*
    // streams. Restore just the new video's tags and leave language and attachment
    // metadata on the copied tracks intact.
    for (name, value) in [
        ("title", &metadata.video_title),
        ("language", &metadata.video_language),
    ] {
        if let Some(value) = value {
            cmd.arg("-metadata:s:v:0").arg(format!("{name}={value}"));
        }
    }
    // Copy native subtitle tracks, including bitmap subtitles. MP4 timed text
    // cannot be stream-copied into Matroska, so convert only those tracks.
    for ordinal in &metadata.mov_text_subtitles {
        cmd.arg(format!("-c:s:{ordinal}")).arg("srt");
    }
    // Mapping an attached picture directly creates an extra video track in
    // Matroska. Copy its packet verbatim and reattach it as an image instead.
    let mut covers = Vec::new();
    for (i, cover) in metadata.covers.iter().enumerate() {
        let image = NamedTempFile::new_in(parent)?;
        let mut extract = Command::new(&tools.ffmpeg_bin);
        extract
            .kill_on_drop(true)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-protocol_whitelist",
                "file,pipe",
                "-i",
            ])
            .arg(source)
            .arg("-map")
            .arg(format!("0:{}", cover.stream_index))
            .args(["-c", "copy", "-frames:v", "1", "-f", "data"])
            .arg(image.path());
        let result = tokio::select! {
            () = cancel.cancelled() => return Err(DomainError::Cancelled),
            result = extract.output() => result?,
        };
        if !result.status.success() || image.as_file().metadata()?.len() == 0 {
            return Err(DomainError::MediaProbeFailed(format!(
                "could not copy cover image from stream {}: {}",
                cover.stream_index,
                String::from_utf8_lossy(&result.stderr).trim()
            )));
        }
        let tag = format!("-metadata:s:t:{}", metadata.attachment_count + i);
        cmd.arg("-attach")
            .arg(image.path())
            .arg(&tag)
            .arg(format!("mimetype={}", cover.mime_type))
            .arg(tag)
            .arg(format!("filename={}", cover.filename));
        covers.push(image);
    }
    cmd.args(["-f", "matroska"])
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

    if cancel.is_cancelled() {
        return Err(DomainError::Cancelled);
    }
    source_meta.check_source(source)?;
    let published = match policy {
        OutputPolicy::Create => tmp_out.persist_noclobber(output_path),
        OutputPolicy::IfUnchanged(stamp) if FileStamp::read(output_path).ok() != Some(stamp) => {
            return Err(DomainError::Io(format!(
                "{} changed during encoding. Saved chunks are available. Check the file before using --overwrite.",
                output_path.display()
            )));
        },
        OutputPolicy::Replace | OutputPolicy::IfUnchanged(_) => tmp_out.persist(output_path),
    };
    published.map_err(|err| {
        if err.error.kind() == std::io::ErrorKind::AlreadyExists {
            return DomainError::Io(format!(
                "{} appeared during encoding. Check the file before using --overwrite.",
                output_path.display()
            ));
        }
        DomainError::Io(format!(
            "failed atomically persisting final output {}: {}",
            output_path.display(),
            err.error
        ))
    })?;

    Ok(())
}
