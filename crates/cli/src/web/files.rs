use std::{fs as stdfs, io, path::Path, process::Stdio, time::Duration};

use axum::{
    Form, Json,
    body::Body,
    extract::{Multipart, Path as RoutePath, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use ferris_swarm_domain::chunk::FileStamp;
use ferris_swarm_media::probe::swaps_dimensions;
use ferris_swarm_worker::pools::available_disk_bytes;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use tokio::{fs, io::AsyncWriteExt, process::Command};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use super::{
    Api, App, Problem,
    jobs::{Job, OUTPUT, OUTPUT_CHANGED, SOURCE, Settings, Status, Video, settings_message},
};

const STAGING_PREFIX: &str = ".ferris-stage-";
const OWNER: &str = ".ferris-swarm-owner";

/// Normally TempDir clears an interrupted operation. A hard stop can leave
/// a large partial copy, so mark the exact directories we can reclaim safely
/// after taking the exclusive dashboard lock on the next launch.
pub fn stage(root: &Path) -> io::Result<tempfile::TempDir> {
    let dir = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .tempdir_in(root)?;
    let name = dir.path().file_name().unwrap().as_encoded_bytes();
    stdfs::write(dir.path().join(OWNER), name)?;
    Ok(dir)
}

pub fn recover_staging(root: &Path) -> io::Result<()> {
    for entry in stdfs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name
            .as_encoded_bytes()
            .starts_with(STAGING_PREFIX.as_bytes())
            || !entry.file_type()?.is_dir()
        {
            continue;
        }
        let path = entry.path();
        let owner = path.join(OWNER);
        if let Ok(meta) = owner.symlink_metadata()
            && meta.is_file()
            && meta.len() == name.len() as u64
            && stdfs::read(owner).as_deref().ok() == Some(name.as_encoded_bytes())
            && let Err(error) = stdfs::remove_dir_all(&path)
        {
            tracing::warn!(%error, "unable to clear an interrupted dashboard file operation");
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Addition {
    name: String,
    settings: Settings,
    start: bool,
    size: Option<u64>,
}

impl Addition {
    fn validate(&self, app: &App) -> Api<()> {
        if app.local().is_none() {
            return Err(Problem::bad(
                "FFmpeg or ffprobe unavailable. Install both and reopen Ferris Swarm.",
            ));
        }
        if self.name.trim().is_empty()
            || self.name.len() > 512
            || self
                .name
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\'))
        {
            return Err(Problem::bad(
                "Choose a video with a simple filename and no path separators.",
            ));
        }
        if self.size == Some(0) {
            return Err(Problem::bad("This video is empty."));
        }
        self.settings
            .validate(&app.config, None)
            .map_err(|err| Problem(StatusCode::UNPROCESSABLE_ENTITY, settings_message(&err)))?;
        Ok(())
    }
}

// Let the browser report errors before sending a potentially very large body.
// The upload independently rechecks every condition before accepting the file.
pub async fn check(State(app): State<App>, Json(job): Json<Addition>) -> Api<StatusCode> {
    job.validate(&app)?;
    check_space(
        &app,
        job.size
            .ok_or_else(|| Problem::bad("Missing video size."))?,
    )?;
    Ok(StatusCode::NO_CONTENT)
}

fn check_space(app: &App, size: u64) -> Api<()> {
    let available = available_disk_bytes(&app.root);
    let reserve = app.config.worker.min_free_disk_gib.saturating_mul(1 << 30);
    if available.saturating_sub(reserve) < size {
        return Err(Problem(StatusCode::INSUFFICIENT_STORAGE,
            "Insufficient disk space for this video. Download and remove finished jobs to free space.".into()));
    }
    Ok(())
}

// Admit only standalone video containers. An uploaded playlist or concat
// script must never cause the media tools to read other files or URLs.
async fn identify(path: &Path) -> Api<Video> {
    const CONTAINERS: &str = "matroska,webm,mov,mp4,m4a,3gp,3g2,mj2,mpegts,mpeg,avi,flv,ogg,asf,mxf,h264,hevc,av1,ivf,dv,nut,yuv4mpegpipe";
    let probe = Command::new("ffprobe")
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            CONTAINERS,
            "-select_streams",
            // Count all moving video streams (excluding cover art). The
            // encoder still uses the first, including its display rotation.
            "V",
            "-show_entries",
            "stream=width,height,codec_name,pix_fmt:stream_side_data=rotation:format=duration",
            "-of",
            "json",
        ])
        .arg(path)
        .output();
    let output = tokio::time::timeout(Duration::from_secs(45), probe)
        .await
        .map_err(|_| Problem::bad("Video inspection timed out."))??;
    let invalid = || {
        Problem::bad(
            "No readable video track. Choose a standalone video such as MP4, MKV, MOV or WebM.",
        )
    };
    if !output.status.success() {
        return Err(invalid());
    }
    let data: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|_| invalid())?;
    let streams = data["streams"].as_array().ok_or_else(invalid)?;
    let stream = streams.first().ok_or_else(invalid)?;
    let dimension = |key: &str| {
        stream[key]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&size| size > 0)
            .ok_or_else(invalid)
    };
    let (mut width, mut height) = (dimension("width")?, dimension("height")?);
    if let Some(data) = stream["side_data_list"].as_array()
        && swaps_dimensions(data)
    {
        std::mem::swap(&mut width, &mut height);
    }
    Ok(Video {
        track_count: streams.len(),
        width,
        height,
        duration: data["format"]["duration"]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|n| n.is_finite() && *n > 0.0),
        codec: stream["codec_name"].as_str().unwrap_or("unknown").into(),
        format: stream["pix_fmt"].as_str().unwrap_or("unknown").into(),
    })
}

pub async fn upload(
    State(app): State<App>,
    headers: HeaderMap,
    mut form: Multipart,
) -> Api<Json<Job>> {
    let _permit = app
        .uploads
        .acquire()
        .await
        .map_err(|_| Problem::conflict("Shutting down."))?;
    let invalid = || Problem::bad("Expected job settings followed by one video.");
    let read_error = |_| Problem::bad("Upload interrupted or invalid. Try the file again.");
    let mut field = form
        .next_field()
        .await
        .map_err(read_error)?
        .ok_or_else(invalid)?;
    if field.name() != Some("job") {
        return Err(invalid());
    }
    let mut buffer = Vec::new();
    while let Some(bytes) = field.chunk().await.map_err(read_error)? {
        if buffer.len() + bytes.len() > 16 * 1024 {
            return Err(invalid());
        }
        buffer.extend_from_slice(&bytes);
    }
    // The multipart parser permits only one live field at a time.
    drop(field);
    let options: Addition = serde_json::from_slice(&buffer)
        .map_err(|_| Problem::bad("Invalid job settings. Check the codec and numeric fields."))?;
    options.validate(&app)?;
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    check_space(&app, length.max(options.size.unwrap_or(0)))?;
    let mut file = form
        .next_field()
        .await
        .map_err(read_error)?
        .ok_or_else(invalid)?;
    if file.name() != Some("video") {
        return Err(invalid());
    }
    let temp = stage(&app.root)?;
    let incoming = temp.path().join("incoming");
    fs::create_dir(&incoming).await?;
    let path = incoming.join(SOURCE);
    let mut writer =
        tokio::io::BufWriter::with_capacity(256 * 1024, fs::File::create(&path).await?);
    let mut size = 0u64;
    let mut next_check = 256 << 20;
    while let Some(bytes) = file.chunk().await.map_err(read_error)? {
        size += bytes.len() as u64;
        if size >= next_check {
            check_space(&app, length.saturating_sub(size).max(1))?;
            next_check = size + (256 << 20);
        }
        writer.write_all(&bytes).await?;
    }
    drop(file);
    if size == 0 {
        return Err(Problem::bad("This video is empty."));
    }
    if options.size.is_some_and(|declared| declared != size) {
        return Err(Problem::bad(
            "Received a different file size than expected. Choose the video again.",
        ));
    }
    if form.next_field().await.map_err(read_error)?.is_some() {
        return Err(invalid());
    }
    writer.flush().await?;
    writer.get_ref().sync_all().await?;
    drop(writer);
    let video = identify(&path).await?;
    let source = FileStamp::read(&path)?;
    let mut job = Job::new(
        options.name,
        source,
        video,
        options.settings,
        options.start,
        &app.config,
    );
    let mut queue = app.queue.lock().unwrap();
    let mut used = queue
        .jobs
        .iter()
        .map(|j| j.output_stem().to_lowercase())
        .collect();
    job.assign_label(&mut used);
    job.save(&incoming)?;
    // The temporary directory cleans up partial uploads on disconnect. Publish
    // the new directory together with its record only after a successful probe.
    stdfs::rename(incoming, app.job_dir(job.id))?;
    queue.jobs.push(job.clone());
    app.wake.notify_one();
    Ok(Json(job))
}

#[derive(Deserialize)]
pub struct Download {
    session: String,
}

pub async fn download(
    State(app): State<App>,
    RoutePath(id): RoutePath<Uuid>,
    Form(form): Form<Download>,
) -> Api<Response> {
    // A regular browser form can stream the download to disk without buffering
    // the entire result in JS or putting an access token in the URL.
    if form.session != app.session {
        return Err(Problem::denied());
    }
    let path = app.job_dir(id).join(OUTPUT);
    let (name, stamp) = {
        let mut queue = app.queue.lock().unwrap();
        let job = queue
            .jobs
            .iter_mut()
            .find(|j| j.id == id)
            .ok_or_else(Problem::missing)?;
        if job.status != Status::Finished {
            return Err(Problem::conflict("The video is not ready."));
        }
        let Some(stamp) = FileStamp::read(&path)
            .ok()
            .filter(|stamp| job.output_matches(*stamp))
        else {
            if job.error.as_deref() != Some(OUTPUT_CHANGED) {
                job.error = Some(OUTPUT_CHANGED.into());
                job.report.note(OUTPUT_CHANGED, true);
            }
            return Err(Problem::conflict(OUTPUT_CHANGED));
        };
        if job.error.as_deref() == Some(OUTPUT_CHANGED) {
            job.error = None;
            job.report.note("Saved output available again", false);
        }
        (
            format!("{}.{}.mkv", job.output_stem(), job.settings.codec),
            stamp,
        )
    };
    let file = fs::File::open(path).await?;
    let meta = file.metadata().await?;
    if !meta.is_file() || meta.len() != stamp.bytes || meta.modified()? != stamp.modified {
        return Err(Problem::conflict(OUTPUT_CHANGED));
    }
    let disposition = format!(
        "attachment; filename=\"ferris-swarm.mkv\"; filename*=UTF-8''{}",
        utf8_percent_encode(&name, NON_ALPHANUMERIC)
    );
    Ok((
        [
            (header::CONTENT_TYPE, "video/x-matroska".to_owned()),
            (header::CONTENT_LENGTH, meta.len().to_string()),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        Body::from_stream(ReaderStream::new(file)),
    )
        .into_response())
}
