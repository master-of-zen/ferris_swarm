//! Streaming CSV `ffprobe` demux indexing, hardened worker input-bounds checks, encoder version
//! probing, and pre-concatenation verification.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use ferris_swarm_domain::chunk::validate_verified_chunk;
use ferris_swarm_domain::{
    ChunkPlan, Codec, ColorMetadata, DomainError, EncodeSpec, FpsMode, SourceMetadata, StaticHdr10,
    VerifiedChunkInfo,
};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::{InputBoundsConfig, MediaTools};

/// Single random-access keyframe entry in a source video index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyframeEntry {
    /// Display-order frame index of this keyframe.
    pub frame_index: u64,
    /// Presentation timestamp in microseconds.
    pub pts_us: i64,
    /// True if this keyframe is treated as open-GOP (e.g., HEVC CRA with leading skipped frames).
    pub is_open_gop: bool,
}

/// Complete compact packet/keyframe index for a source video file.
#[derive(Debug, Clone)]
pub struct SourceIndex {
    pub metadata: SourceMetadata,
    pub keyframes: Vec<KeyframeEntry>,
    /// Display-order frame PTS in microseconds (`len == total_frames`).
    pub frame_pts_us: Vec<i64>,
    /// Compressed packet byte size per frame (`len == total_frames`).
    pub frame_sizes: Vec<u64>,
}

impl SourceIndex {
    /// Finds the preceding closed-IDR keyframe for `target_frame`.
    ///
    /// If the immediately preceding keyframe is open-GOP (`CRA`), pre-rolls one additional
    /// closed keyframe back so leading skipped frames cannot corrupt display frame 0.
    pub fn enclosing_closed_idr(&self, target_frame: u64) -> KeyframeEntry {
        let mut idx = match self
            .keyframes
            .binary_search_by_key(&target_frame, |kf| kf.frame_index)
        {
            Ok(i) => i,
            Err(0) => 0,
            Err(i) => i - 1,
        };
        while idx > 0 && self.keyframes[idx].is_open_gop {
            idx -= 1;
        }
        self.keyframes.get(idx).copied().unwrap_or(KeyframeEntry {
            frame_index: 0,
            pts_us: self.frame_pts_us.first().copied().unwrap_or(0),
            is_open_gop: false,
        })
    }

    /// Computes total compressed bytes across `[start_frame .. end_frame)`.
    pub fn range_bytes(&self, start_frame: u64, end_frame: u64) -> u64 {
        let start = (start_frame as usize).min(self.frame_sizes.len());
        let end = (end_frame as usize).min(self.frame_sizes.len());
        self.frame_sizes[start..end].iter().copied().sum()
    }

    /// Returns PTS in microseconds for `frame_index`, extrapolating the exclusive end PTS when
    /// `frame_index == total_frames`.
    pub fn frame_pts_or_end(&self, frame_index: u64) -> i64 {
        let idx = frame_index as usize;
        if idx < self.frame_pts_us.len() {
            self.frame_pts_us[idx]
        } else if self.frame_pts_us.len() >= 2 {
            let last = self.frame_pts_us[self.frame_pts_us.len() - 1];
            let prev = self.frame_pts_us[self.frame_pts_us.len() - 2];
            last + (last - prev).max(1)
        } else if let Some(&first) = self.frame_pts_us.first() {
            first + (self.metadata.duration_us as i64).max(33_333)
        } else {
            0
        }
    }
}

#[derive(Debug, Deserialize)]
struct FfprobeJson {
    #[serde(default)]
    streams: Vec<FfprobeStream>,
    #[serde(default)]
    format: Option<FfprobeFormat>,
}

#[derive(Debug, Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FfprobeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    sample_aspect_ratio: Option<String>,
    pix_fmt: Option<String>,
    r_frame_rate: Option<String>,
    avg_frame_rate: Option<String>,
    nb_read_frames: Option<String>,
    nb_read_packets: Option<String>,
    nb_frames: Option<String>,
    duration: Option<String>,
    color_primaries: Option<String>,
    color_transfer: Option<String>,
    color_space: Option<String>,
    color_range: Option<String>,
    #[serde(default)]
    side_data_list: Vec<serde_json::Value>,
}

/// Parses a rational string like `"24000/1001"` into `(num, den)`.
pub fn parse_rational(raw: &str) -> Option<(u32, u32)> {
    let trimmed = raw.trim();
    if let Some((a, b)) = trimmed.split_once('/') {
        let num: u32 = a.parse().ok()?;
        let den: u32 = b.parse().ok()?;
        if num > 0 && den > 0 {
            return Some((num, den));
        }
        return None;
    }
    let val: f64 = trimmed.parse().ok()?;
    if val.is_finite() && val > 0.0 {
        let scaled = (val * 1000.0).round() as u32;
        if scaled > 0 {
            return Some((scaled, 1000));
        }
    }
    None
}

fn parse_seconds_to_us(raw: &str) -> Option<i64> {
    let secs: f64 = raw.trim().parse().ok()?;
    if secs.is_finite() {
        Some((secs * 1_000_000.0).round() as i64)
    } else {
        None
    }
}

fn clean_opt(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty() && v != "unknown" && v != "N/A")
}

fn extract_hdr10(side_data: &[serde_json::Value]) -> Option<StaticHdr10> {
    let mut hdr = StaticHdr10::default();
    let mut found = false;
    for item in side_data {
        let sd_type = item
            .get("side_data_type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if sd_type.eq_ignore_ascii_case("Content light level metadata") {
            hdr.max_cll = item
                .get("max_content")
                .and_then(serde_json::Value::as_u64)
                .map(|v| v as u32);
            hdr.max_fall = item
                .get("max_average")
                .and_then(serde_json::Value::as_u64)
                .map(|v| v as u32);
            if hdr.max_cll.is_some() || hdr.max_fall.is_some() {
                found = true;
            }
        } else if sd_type.eq_ignore_ascii_case("Mastering display metadata") {
            let red_x = item.get("red_x").and_then(serde_json::Value::as_str);
            let red_y = item.get("red_y").and_then(serde_json::Value::as_str);
            let green_x = item.get("green_x").and_then(serde_json::Value::as_str);
            let green_y = item.get("green_y").and_then(serde_json::Value::as_str);
            let blue_x = item.get("blue_x").and_then(serde_json::Value::as_str);
            let blue_y = item.get("blue_y").and_then(serde_json::Value::as_str);
            let wp_x = item
                .get("white_point_x")
                .and_then(serde_json::Value::as_str);
            let wp_y = item
                .get("white_point_y")
                .and_then(serde_json::Value::as_str);
            let min_l = item
                .get("min_luminance")
                .and_then(serde_json::Value::as_str);
            let max_l = item
                .get("max_luminance")
                .and_then(serde_json::Value::as_str);
            if let (
                Some(rx),
                Some(ry),
                Some(gx),
                Some(gy),
                Some(bx),
                Some(by),
                Some(wx),
                Some(wy),
                Some(minl),
                Some(maxl),
            ) = (
                red_x, red_y, green_x, green_y, blue_x, blue_y, wp_x, wp_y, min_l, max_l,
            ) {
                let scale = |s: &str, factor: f64| -> Option<u32> {
                    if let Some((a, b)) = s.split_once('/') {
                        let num: f64 = a.parse().ok()?;
                        let den: f64 = b.parse().ok()?;
                        if den > 0.0 {
                            return Some(((num / den) * factor).round() as u32);
                        }
                    }
                    let v: f64 = s.parse().ok()?;
                    Some((v * factor).round() as u32)
                };
                if let (
                    Some(gx),
                    Some(gy),
                    Some(bx),
                    Some(by),
                    Some(rx),
                    Some(ry),
                    Some(wx),
                    Some(wy),
                    Some(maxl),
                    Some(minl),
                ) = (
                    scale(gx, 50_000.0),
                    scale(gy, 50_000.0),
                    scale(bx, 50_000.0),
                    scale(by, 50_000.0),
                    scale(rx, 50_000.0),
                    scale(ry, 50_000.0),
                    scale(wx, 50_000.0),
                    scale(wy, 50_000.0),
                    scale(maxl, 10_000.0),
                    scale(minl, 10_000.0),
                ) {
                    hdr.mastering_display = Some(format!(
                        "G({gx},{gy})B({bx},{by})R({rx},{ry})WP({wx},{wy})L({maxl},{minl})"
                    ));
                    found = true;
                }
            }
        }
    }
    found.then_some(hdr)
}

/// Probes source metadata and streams `v:0` packet info in compact CSV mode into a [`SourceIndex`].
pub async fn index_source(tools: &MediaTools, source: &Path) -> Result<SourceIndex, DomainError> {
    tools.ensure_available()?;

    let meta_out = Command::new(&tools.ffprobe_bin)
        .kill_on_drop(true)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(source)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|err| DomainError::MediaProbeFailed(format!("failed to spawn ffprobe: {err}")))?;

    if !meta_out.status.success() {
        let stderr = String::from_utf8_lossy(&meta_out.stderr);
        return Err(DomainError::MediaProbeFailed(format!(
            "ffprobe failed on {}: {}",
            source.display(),
            stderr.trim()
        )));
    }

    let parsed: FfprobeJson = serde_json::from_slice(&meta_out.stdout).map_err(|err| {
        DomainError::MediaProbeFailed(format!("invalid ffprobe JSON output: {err}"))
    })?;

    let video_stream = parsed
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("video"))
        .ok_or_else(|| DomainError::MediaProbeFailed("source contains no video stream".into()))?;

    let width = video_stream
        .width
        .ok_or_else(|| DomainError::MediaProbeFailed("video stream missing width".into()))?;
    let height = video_stream
        .height
        .ok_or_else(|| DomainError::MediaProbeFailed("video stream missing height".into()))?;
    let sar =
        clean_opt(video_stream.sample_aspect_ratio.clone()).unwrap_or_else(|| "1:1".to_string());
    let pixel_format =
        clean_opt(video_stream.pix_fmt.clone()).unwrap_or_else(|| "yuv420p".to_string());

    let r_fps = video_stream
        .r_frame_rate
        .as_deref()
        .and_then(parse_rational);
    let avg_fps = video_stream
        .avg_frame_rate
        .as_deref()
        .and_then(parse_rational);

    let has_audio = parsed
        .streams
        .iter()
        .any(|s| s.codec_type.as_deref() == Some("audio"));
    let has_subtitles = parsed
        .streams
        .iter()
        .any(|s| s.codec_type.as_deref() == Some("subtitle"));
    let has_attachments = parsed
        .streams
        .iter()
        .any(|s| s.codec_type.as_deref() == Some("attachment"));

    let color = ColorMetadata {
        primaries: clean_opt(video_stream.color_primaries.clone()),
        transfer: clean_opt(video_stream.color_transfer.clone()),
        matrix: clean_opt(video_stream.color_space.clone()),
        range: clean_opt(video_stream.color_range.clone()),
        hdr10: extract_hdr10(&video_stream.side_data_list),
    };

    let format_duration_us = parsed
        .format
        .as_ref()
        .and_then(|f| f.duration.as_deref())
        .and_then(parse_seconds_to_us)
        .or_else(|| {
            video_stream
                .duration
                .as_deref()
                .and_then(parse_seconds_to_us)
        })
        .unwrap_or(0)
        .max(0) as u64;

    // Stream packet CSV line-by-line: pts_time,dts_time,size,flags
    let mut pkt_child = Command::new(&tools.ffprobe_bin)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_entries",
            "packet=pts_time,dts_time,size,flags",
            "-of",
            "csv=p=0",
        ])
        .arg(source)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| {
            DomainError::MediaProbeFailed(format!("failed to spawn packet ffprobe: {err}"))
        })?;

    let stdout = pkt_child
        .stdout
        .take()
        .ok_or_else(|| DomainError::MediaProbeFailed("ffprobe stdout unavailable".into()))?;
    let mut reader = BufReader::new(stdout).lines();

    // Decode-order packets: (pts_us, size, is_key)
    let mut decode_packets: Vec<(i64, u64, bool)> = Vec::new();
    let mut fallback_pts_us: i64 = 0;
    let nominal_step_us: i64 = r_fps.map_or(33_333, |(n, d)| {
        ((f64::from(d) / f64::from(n)) * 1_000_000.0).round() as i64
    });

    while let Some(line) = reader.next_line().await.map_err(|err| {
        DomainError::MediaProbeFailed(format!("error reading ffprobe packet CSV: {err}"))
    })? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').collect();
        if cols.len() < 4 {
            continue;
        }
        let pts_us = parse_seconds_to_us(cols[0])
            .or_else(|| parse_seconds_to_us(cols[1]))
            .unwrap_or(fallback_pts_us);
        fallback_pts_us = pts_us + nominal_step_us;
        let size: u64 = cols[2].trim().parse().unwrap_or(0);
        let is_key = cols[3].contains('K');
        decode_packets.push((pts_us, size, is_key));
    }

    let status = pkt_child.wait().await.map_err(|err| {
        DomainError::MediaProbeFailed(format!("failed waiting on ffprobe packets: {err}"))
    })?;
    if !status.success() {
        return Err(DomainError::MediaProbeFailed(
            "ffprobe packet scan exited with non-zero status".into(),
        ));
    }

    if decode_packets.is_empty() {
        return Err(DomainError::MediaProbeFailed(
            "source video stream contains 0 packets".into(),
        ));
    }

    // Detect open-GOP keyframes in decode order: if a packet shortly after a keyframe has PTS
    // strictly smaller than the keyframe's PTS, mark that keyframe as open-GOP (HEVC CRA/RASL).
    let mut open_gop_pts: Vec<i64> = Vec::new();
    let mut last_kf_pts: Option<i64> = None;
    let mut packets_since_kf: usize = 0;
    for &(pts, _size, is_key) in &decode_packets {
        if is_key {
            last_kf_pts = Some(pts);
            packets_since_kf = 0;
        } else if let Some(kf_pts) = last_kf_pts {
            packets_since_kf += 1;
            if packets_since_kf <= 8 && pts < kf_pts {
                open_gop_pts.push(kf_pts);
                last_kf_pts = None;
            }
        }
    }

    // Sort into display order by PTS (stable sort preserves order on equal timestamps).
    decode_packets.sort_by_key(|&(pts, _, _)| pts);

    let mut frame_pts_us = Vec::with_capacity(decode_packets.len());
    let mut frame_sizes = Vec::with_capacity(decode_packets.len());
    let mut keyframes = Vec::new();

    for (idx, &(pts, size, is_key)) in decode_packets.iter().enumerate() {
        frame_pts_us.push(pts);
        frame_sizes.push(size);
        if is_key {
            let is_open_gop = open_gop_pts.contains(&pts);
            keyframes.push(KeyframeEntry {
                frame_index: idx as u64,
                pts_us: pts,
                is_open_gop,
            });
        }
    }

    if keyframes.is_empty() {
        keyframes.push(KeyframeEntry {
            frame_index: 0,
            pts_us: frame_pts_us[0],
            is_open_gop: false,
        });
    }

    // Determine VFR vs CFR (tolerant of ±1.5 ms Matroska 1 ms timestamp quantization).
    let fps_mode = detect_fps_mode(r_fps, avg_fps, &frame_pts_us);

    let total_frames = frame_pts_us.len() as u64;
    let duration_us = if format_duration_us > 0 {
        format_duration_us
    } else if frame_pts_us.len() >= 2 {
        let span = frame_pts_us[frame_pts_us.len() - 1] - frame_pts_us[0] + nominal_step_us;
        span.max(0) as u64
    } else {
        nominal_step_us.max(0) as u64
    };

    Ok(SourceIndex {
        metadata: SourceMetadata {
            width,
            height,
            sar,
            pixel_format,
            fps_mode,
            total_frames,
            duration_us,
            color,
            has_audio,
            has_subtitles,
            has_attachments,
        },
        keyframes,
        frame_pts_us,
        frame_sizes,
    })
}

fn detect_fps_mode(
    r_fps: Option<(u32, u32)>,
    avg_fps: Option<(u32, u32)>,
    frame_pts_us: &[i64],
) -> FpsMode {
    if let (Some((rn, rd)), Some((an, ad))) = (r_fps, avg_fps) {
        let rf = f64::from(rn) / f64::from(rd);
        let af = f64::from(an) / f64::from(ad);
        if rf > 0.0 && ((rf - af).abs() / rf) > 0.015 {
            return FpsMode::VfrPassthrough;
        }
    }

    if frame_pts_us.len() >= 4 {
        let mut deltas: Vec<i64> = frame_pts_us
            .windows(2)
            .map(|w| w[1] - w[0])
            .filter(|&d| d > 0)
            .collect();
        if !deltas.is_empty() {
            deltas.sort_unstable();
            let median = deltas[deltas.len() / 2];
            // Matroska 1ms quantization shifts CFR frame deltas by up to ±1ms (e.g. 41ms/42ms for
            // 23.976fps). Flag VFR only when >5% of frames deviate by more than 2.5ms from median.
            let outliers = deltas
                .iter()
                .filter(|&&d| (d - median).abs() > 2_500)
                .count();
            if outliers * 20 > deltas.len() {
                return FpsMode::VfrPassthrough;
            }
        }
    }

    let (num, den) = r_fps.or(avg_fps).unwrap_or((30, 1));
    FpsMode::Cfr { num, den }
}

/// Hardened worker pre-encode bounds check forcing `-f matroska -protocol_whitelist file,pipe`
/// with a strict execution timeout.
pub async fn probe_input_bounds(
    tools: &MediaTools,
    chunk_path: &Path,
    bounds: InputBoundsConfig,
) -> Result<(u32, u32, u64), DomainError> {
    let fut = Command::new(&tools.ffprobe_bin)
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-f",
            "matroska",
            "-print_format",
            "json",
            "-show_streams",
            "-count_packets",
        ])
        .arg(chunk_path)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();

    let output = tokio::time::timeout(Duration::from_secs(bounds.probe_timeout_secs), fut)
        .await
        .map_err(|_| {
            DomainError::InvalidInput(format!(
                "input ffprobe timed out after {}s",
                bounds.probe_timeout_secs
            ))
        })?
        .map_err(|err| {
            DomainError::MediaProbeFailed(format!("failed to spawn worker ffprobe: {err}"))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(DomainError::InvalidInput(format!(
            "rejected non-Matroska or malformed input: {}",
            stderr.trim()
        )));
    }

    let parsed: FfprobeJson = serde_json::from_slice(&output.stdout).map_err(|err| {
        DomainError::InvalidInput(format!("failed to parse worker ffprobe JSON: {err}"))
    })?;

    let video_streams: Vec<&FfprobeStream> = parsed
        .streams
        .iter()
        .filter(|s| s.codec_type.as_deref() == Some("video"))
        .collect();
    let non_video_count = parsed.streams.len() - video_streams.len();

    if video_streams.len() != bounds.max_video_streams {
        return Err(DomainError::InvalidInput(format!(
            "expected {} video stream(s), found {}",
            bounds.max_video_streams,
            video_streams.len()
        )));
    }
    if non_video_count > bounds.max_non_video_streams {
        return Err(DomainError::InvalidInput(format!(
            "uploaded chunk contains {non_video_count} unexpected non-video stream(s)"
        )));
    }

    let vs = video_streams[0];
    let width = vs
        .width
        .ok_or_else(|| DomainError::InvalidInput("uploaded chunk missing width".into()))?;
    let height = vs
        .height
        .ok_or_else(|| DomainError::InvalidInput("uploaded chunk missing height".into()))?;
    if width == 0 || height == 0 || width > bounds.max_width || height > bounds.max_height {
        return Err(DomainError::InvalidInput(format!(
            "uploaded chunk dimensions {width}x{height} exceed limit {}x{}",
            bounds.max_width, bounds.max_height
        )));
    }

    let packets: u64 = vs
        .nb_read_packets
        .as_deref()
        .or(vs.nb_frames.as_deref())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if packets == 0 || packets > bounds.max_frames {
        return Err(DomainError::InvalidInput(format!(
            "uploaded chunk packet count {packets} outside bounds 1..={}",
            bounds.max_frames
        )));
    }

    Ok((width, height, packets))
}

/// Client pre-concatenation `ffprobe` verification gate on an encoded `.part` chunk.
pub async fn verify_encoded_chunk(
    tools: &MediaTools,
    chunk_path: &Path,
    plan: &ChunkPlan,
    spec: &EncodeSpec,
    source_meta: &SourceMetadata,
) -> Result<VerifiedChunkInfo, DomainError> {
    let out = Command::new(&tools.ffprobe_bin)
        .args([
            "-v",
            "error",
            "-f",
            "matroska",
            "-count_frames",
            "-print_format",
            "json",
            "-show_streams",
            "-show_format",
        ])
        .arg(chunk_path)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|err| DomainError::ChunkVerificationFailed {
            chunk_id: plan.chunk_id,
            reason: format!("failed to run ffprobe verification: {err}"),
        })?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(DomainError::ChunkVerificationFailed {
            chunk_id: plan.chunk_id,
            reason: format!("ffprobe rejected chunk: {}", stderr.trim()),
        });
    }

    let parsed: FfprobeJson = serde_json::from_slice(&out.stdout).map_err(|err| {
        DomainError::ChunkVerificationFailed {
            chunk_id: plan.chunk_id,
            reason: format!("invalid ffprobe JSON: {err}"),
        }
    })?;

    let vs = parsed
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("video"))
        .ok_or_else(|| DomainError::ChunkVerificationFailed {
            chunk_id: plan.chunk_id,
            reason: "encoded chunk has no video stream".into(),
        })?;

    let frame_count: u64 = vs
        .nb_read_frames
        .as_deref()
        .or(vs.nb_frames.as_deref())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let duration_us = parsed
        .format
        .as_ref()
        .and_then(|f| f.duration.as_deref())
        .and_then(parse_seconds_to_us)
        .or_else(|| vs.duration.as_deref().and_then(parse_seconds_to_us))
        .unwrap_or(0)
        .max(0) as u64;

    let info = VerifiedChunkInfo {
        codec_name: vs.codec_name.clone().unwrap_or_default(),
        pixel_format: vs.pix_fmt.clone().unwrap_or_default(),
        width: vs.width.unwrap_or(0),
        height: vs.height.unwrap_or(0),
        sar: clean_opt(vs.sample_aspect_ratio.clone()).unwrap_or_else(|| "1:1".to_string()),
        frame_count,
        duration_us,
        color_primaries: clean_opt(vs.color_primaries.clone()),
        color_transfer: clean_opt(vs.color_transfer.clone()),
        color_matrix: clean_opt(vs.color_space.clone()),
    };

    validate_verified_chunk(
        plan.chunk_id,
        plan,
        spec,
        source_meta.width,
        source_meta.height,
        &info,
    )?;

    Ok(info)
}

/// Probes the local `ffmpeg` version string (first token after `"ffmpeg version "`).
pub async fn probe_ffmpeg_version(tools: &MediaTools) -> Result<String, DomainError> {
    let out = Command::new(&tools.ffmpeg_bin)
        .kill_on_drop(true)
        .arg("-version")
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|err| DomainError::MediaProbeFailed(format!("failed to run ffmpeg: {err}")))?;
    if !out.status.success() {
        return Err(DomainError::MediaProbeFailed(
            "ffmpeg -version exited with non-zero status".into(),
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first_line = stdout.lines().next().unwrap_or("");
    let ver = first_line
        .strip_prefix("ffmpeg version ")
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or("unknown");
    Ok(ver.to_string())
}

/// Probes available v1 CPU encoders and their runtime library version strings using a 1-frame null
/// encode so compatibility hashes reflect real encoder library builds (not just `ffmpeg -version`).
pub async fn probe_encoder_versions(
    tools: &MediaTools,
    ffmpeg_version: &str,
) -> BTreeMap<Codec, String> {
    let mut versions = BTreeMap::new();
    for codec in Codec::ALL {
        let mut cmd = Command::new(&tools.ffmpeg_bin);
        cmd.kill_on_drop(true);
        cmd.args([
            "-nostdin",
            "-hide_banner",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=64x64:d=0.04",
            "-frames:v",
            "1",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            codec.ffmpeg_encoder_name(),
        ]);
        // Keep null-encode probe fast for slow encoders like libaom-av1.
        if codec == Codec::AomAv1 {
            cmd.args(["-cpu-used", "8"]);
        } else if codec == Codec::SvtAv1 {
            cmd.args(["-preset", "12"]);
        } else {
            cmd.args(["-preset", "ultrafast"]);
        }
        cmd.args(["-f", "null", "-"]).stdin(Stdio::null());

        if let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(10), cmd.output()).await
            && out.status.success()
        {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let parsed = parse_encoder_banner(codec, &stderr)
                .unwrap_or_else(|| format!("ffmpeg-{ffmpeg_version}"));
            versions.insert(codec, parsed);
        }
    }
    versions
}

fn parse_encoder_banner(codec: Codec, stderr: &str) -> Option<String> {
    for line in stderr.lines() {
        let trimmed = line.trim();
        match codec {
            Codec::SvtAv1 => {
                if let Some(idx) = trimmed.find("SVT-AV1 Encoder Lib ") {
                    let rest = &trimmed[idx + "SVT-AV1 Encoder Lib ".len()..];
                    return rest.split_whitespace().next().map(str::to_string);
                }
            },
            Codec::X265 => {
                if let Some(idx) = trimmed.find("HEVC encoder version ") {
                    let rest = &trimmed[idx + "HEVC encoder version ".len()..];
                    return rest.split_whitespace().next().map(str::to_string);
                }
            },
            Codec::X264 => {
                if let Some(idx) = trimmed.find("x264 - core ") {
                    let rest = &trimmed[idx + "x264 - core ".len()..];
                    return rest.split_whitespace().next().map(|v| format!("core-{v}"));
                }
            },
            Codec::AomAv1 => {
                if let Some(idx) = trimmed.find("libaom-av1")
                    && trimmed.contains('v')
                {
                    let rest = &trimmed[idx..];
                    if let Some(tok) = rest
                        .split_whitespace()
                        .find(|t| t.starts_with('v') && t.len() > 2)
                    {
                        return Some(tok.to_string());
                    }
                }
            },
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_fps_mode_tolerates_matroska_1ms_quantization() {
        // 23.976 fps quantized to 1ms alternates 41ms / 42ms.
        let mut pts = Vec::new();
        for i in 0..100 {
            let exact_ms = (f64::from(i) * 1001.0 / 24.0).round() as i64;
            pts.push(exact_ms * 1000);
        }
        assert_eq!(
            detect_fps_mode(Some((24000, 1001)), Some((24000, 1001)), &pts),
            FpsMode::Cfr {
                num: 24000,
                den: 1001
            }
        );
    }

    #[test]
    fn detect_fps_mode_identifies_vfr() {
        let mut pts = Vec::new();
        let mut cur = 0_i64;
        for i in 0..40 {
            pts.push(cur);
            cur += if i % 2 == 0 { 16_667 } else { 50_000 };
        }
        assert_eq!(
            detect_fps_mode(Some((60, 1)), Some((30, 1)), &pts),
            FpsMode::VfrPassthrough
        );
    }

    #[test]
    fn enclosing_closed_idr_prerolls_past_open_gop() {
        let index = SourceIndex {
            metadata: SourceMetadata {
                width: 1920,
                height: 1080,
                sar: "1:1".into(),
                pixel_format: "yuv420p".into(),
                fps_mode: FpsMode::Cfr { num: 24, den: 1 },
                total_frames: 200,
                duration_us: 8_333_333,
                color: ColorMetadata::default(),
                has_audio: false,
                has_subtitles: false,
                has_attachments: false,
            },
            keyframes: vec![
                KeyframeEntry {
                    frame_index: 0,
                    pts_us: 0,
                    is_open_gop: false,
                },
                KeyframeEntry {
                    frame_index: 60,
                    pts_us: 2_500_000,
                    is_open_gop: true,
                },
            ],
            frame_pts_us: (0..200).map(|i| i * 41_667).collect(),
            frame_sizes: vec![1000; 200],
        };
        assert_eq!(index.enclosing_closed_idr(80).frame_index, 0);
    }
}
