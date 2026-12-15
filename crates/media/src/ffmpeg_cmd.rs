//! Safe `EncodeSpec` -> FFmpeg argv compiler with strict protocol and demuxer locking.

use std::path::Path;

use ferris_swarm_domain::{
    ChunkPlan, Codec, DomainError, EncodeSpec, FpsMode, MAX_STDERR_TAIL_BYTES,
};
use tokio::io::AsyncReadExt;
use tokio::process::Child;
use tokio::task::JoinHandle;

/// Drain alongside a streaming stdout reader. A full diagnostic pipe would
/// otherwise block the child and both readers, even on a recoverable error.
pub fn capture_stderr(child: &mut Child) -> Result<JoinHandle<String>, DomainError> {
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| DomainError::Io("media tool stderr unavailable".into()))?;
    Ok(tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 8192];
        while let Ok(n) = stderr.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > MAX_STDERR_TAIL_BYTES * 2 {
                buf.drain(..buf.len() - MAX_STDERR_TAIL_BYTES);
            }
        }
        let start = buf.len().saturating_sub(MAX_STDERR_TAIL_BYTES);
        String::from_utf8_lossy(&buf[start..]).into_owned()
    }))
}

/// Keep command-line errors short, including the most recent diagnostic.
pub(crate) fn diagnostic(tail: &str) -> String {
    let text = tail.trim();
    let skip = text.lines().count().saturating_sub(6);
    ferris_swarm_domain::chunk::truncate_tail_utf8(
        &text.lines().skip(skip).collect::<Vec<_>>().join("\n"),
        2000,
    )
}

/// Minimum output byte ceiling (`-fs`) to protect short high-complexity chunks.
const MIN_OUTPUT_CAP_BYTES: u64 = 32 * 1024 * 1024;

/// Maximum safe `-fs` cap (2 GiB) for any single chunk.
const MAX_OUTPUT_CAP_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Microsecond margin subtracted from `trim_start_pts_us` to stay immune to ±1 ms Matroska
/// timestamp quantization without crossing into the preceding frame (safe up to 300 fps).
const MATROSKA_PTS_MARGIN_US: i64 = 1_500;

/// SVT-AV1 uses parallelism levels for `lp`. Apply the encoder's core-count
/// bands to the slot budget. Zero would let every slot size for the whole host.
/// https://gitlab.com/AOMediaCodec/SVT-AV1/-/merge_requests/2315
fn svt_parallelism_level(threads: u32) -> u32 {
    match threads {
        0..=1 => 1,
        2 => 2,
        3..=5 => 3,
        6..=11 => 4,
        12..=23 => 5,
        _ => 6,
    }
}

/// Compiles a validated [`EncodeSpec`] and [`ChunkPlan`] into an `ffmpeg` argument list.
///
/// Always begins with `-nostdin -y -protocol_whitelist file,pipe`. When `is_local_slice` is
/// `false` (remote worker input), forces `-f matroska` before `-i` to prevent FFmpeg format
/// auto-detection from interpreting crafted playlists or concat scripts.
#[allow(clippy::too_many_arguments)]
pub fn build_encode_argv(
    input_path: &Path,
    is_local_slice: bool,
    plan: &ChunkPlan,
    spec: &EncodeSpec,
    source_sar: &str,
    threads_per_slot: u32,
    input_bytes_hint: u64,
    output_path: &Path,
) -> Result<Vec<String>, DomainError> {
    spec.validate()?;

    let threads = threads_per_slot.max(1);
    let max_output_bytes = input_bytes_hint
        .saturating_mul(4)
        .clamp(MIN_OUTPUT_CAP_BYTES, MAX_OUTPUT_CAP_BYTES);

    let mut argv = vec![
        "-nostdin".to_string(),
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "warning".to_string(),
        "-protocol_whitelist".to_string(),
        "file,pipe".to_string(),
    ];

    if is_local_slice {
        if plan.source_idr_pts_us > 0 {
            let seek_us = (plan.source_idr_pts_us - 50_000).max(0);
            // With copyts and an absolute seek, FFmpeg's accurate seek also
            // trims by the container start time (notably MPEG-TS). Only the
            // timestamp filter below should discard decoded frames.
            argv.push("-noaccurate_seek".to_string());
            argv.push("-seek_timestamp".to_string());
            argv.push("1".to_string());
            argv.push("-ss".to_string());
            argv.push(format_us_as_seconds(seek_us));
        }
        argv.push("-copyts".to_string());
        argv.push("-i".to_string());
        argv.push(input_path.to_string_lossy().into_owned());
    } else {
        argv.push("-f".to_string());
        argv.push("matroska".to_string());
        argv.push("-copyts".to_string());
        argv.push("-i".to_string());
        argv.push(input_path.to_string_lossy().into_owned());
    }

    // Build microsecond-accurate trim filter anchored to source PTS + exact frame count cap.
    let mut vf_parts = Vec::new();
    // Both paths seek 50 ms before the IDR. Stream copy can include an entire earlier GOP,
    // even when the requested scene starts exactly on the IDR.
    if plan.trim_start_pts_us > 0 {
        let start_us = (plan.trim_start_pts_us - MATROSKA_PTS_MARGIN_US).max(0);
        vf_parts.push(format!("trim=start={}", format_us_as_seconds(start_us)));
    }
    vf_parts.push("setpts=PTS-STARTPTS".to_string());
    if !source_sar.is_empty() && source_sar != "0:1" {
        let safe_sar: String = source_sar
            .chars()
            .filter(|c| c.is_ascii_digit() || *c == ':' || *c == '/')
            .collect();
        if !safe_sar.is_empty() {
            vf_parts.push(format!("setsar={}", safe_sar.replace(':', "/")));
        }
    }

    let mut setparams = Vec::new();
    if let Some(p) = &spec.color.primaries {
        setparams.push(format!("color_primaries={p}"));
    }
    if let Some(t) = &spec.color.transfer {
        setparams.push(format!("color_trc={t}"));
    }
    if let Some(m) = &spec.color.matrix {
        setparams.push(format!("colorspace={m}"));
    }
    if let Some(r) = &spec.color.range {
        setparams.push(format!("range={r}"));
    }
    if !setparams.is_empty() {
        vf_parts.push(format!("setparams={}", setparams.join(":")));
    }

    argv.push("-vf".to_string());
    argv.push(vf_parts.join(","));

    argv.push("-frames:v".to_string());
    argv.push(plan.expected_frames.to_string());

    // Use the same stream as the probe and scene detector, even if a cover
    // image or a higher-resolution alternate video is present.
    argv.extend(
        [
            "-map",
            "0:V:0",
            "-map_metadata",
            "-1",
            "-map_metadata:s",
            "-1",
            "-map_chapters",
            "-1",
        ]
        .map(str::to_owned),
    );
    argv.push("-an".to_string());
    argv.push("-sn".to_string());
    argv.push("-dn".to_string());

    // FPS mode.
    match spec.fps_mode {
        FpsMode::Cfr { num, den } => {
            argv.push("-fps_mode".to_string());
            argv.push("cfr".to_string());
            argv.push("-r".to_string());
            argv.push(format!("{num}/{den}"));
        },
        FpsMode::VfrPassthrough => {
            argv.push("-fps_mode".to_string());
            argv.push("passthrough".to_string());
            // The default encoder time base rounds to whole nominal frames
            // even in passthrough mode. Use Matroska's millisecond precision.
            argv.extend(["-enc_time_base:v", "1:1000"].map(str::to_owned));
        },
    }

    // Pixel format & colorimetry.
    argv.push("-pix_fmt".to_string());
    argv.push(spec.pixel_format.ffmpeg_name().to_string());

    if let Some(p) = &spec.color.primaries {
        argv.push("-color_primaries".to_string());
        argv.push(p.clone());
    }
    if let Some(t) = &spec.color.transfer {
        argv.push("-color_trc".to_string());
        argv.push(t.clone());
    }
    if let Some(m) = &spec.color.matrix {
        argv.push("-colorspace".to_string());
        argv.push(m.clone());
    }
    if let Some(r) = &spec.color.range {
        argv.push("-color_range".to_string());
        argv.push(r.clone());
    }

    // Codec + rate control + preset + closed-GOP + thread clamp + allowlisted codec_options.
    argv.push("-c:v".to_string());
    argv.push(spec.codec.ffmpeg_encoder_name().to_string());

    argv.push("-crf".to_string());
    argv.push(spec.rate_control.format_crf());

    let preset = spec.preset.unwrap_or_else(|| spec.codec.default_preset());

    match spec.codec {
        Codec::SvtAv1 => {
            argv.push("-preset".to_string());
            argv.push(preset.to_string());
            let mut params = vec![format!("lp={}", svt_parallelism_level(threads))];
            if !spec.codec_options.contains_key("enable-overlays") {
                params.push("enable-overlays=0".to_string());
            }
            for (k, v) in &spec.codec_options {
                params.push(format!("{k}={v}"));
            }
            if let Some(hdr) = &spec.color.hdr10 {
                if let Some(md) = &hdr.mastering_display {
                    params.push(format!("mastering-display={md}"));
                }
                if let (Some(cll), Some(fall)) = (hdr.max_cll, hdr.max_fall) {
                    params.push(format!("content-light={cll},{fall}"));
                }
            }
            argv.push("-svtav1-params".to_string());
            argv.push(params.join(":"));
        },
        Codec::AomAv1 => {
            argv.push("-b:v".to_string());
            argv.push("0".to_string());
            argv.push("-cpu-used".to_string());
            argv.push(preset.to_string());
            argv.push("-threads".to_string());
            argv.push(threads.to_string());
            argv.push("-row-mt".to_string());
            argv.push("1".to_string());
            for (k, v) in &spec.codec_options {
                argv.push(format!("-{k}"));
                argv.push(v.clone());
            }
        },
        Codec::X265 => {
            let preset_name = Codec::x26x_preset_name(preset).unwrap_or("medium");
            argv.push("-preset".to_string());
            argv.push(preset_name.to_string());
            let mut params = vec!["open-gop=0".to_string(), format!("pools={threads}")];
            for (k, v) in &spec.codec_options {
                params.push(format!("{k}={v}"));
            }
            if let Some(hdr) = &spec.color.hdr10 {
                if let Some(md) = &hdr.mastering_display {
                    params.push(format!("master-display={md}"));
                }
                if let (Some(cll), Some(fall)) = (hdr.max_cll, hdr.max_fall) {
                    params.push(format!("max-cll={cll},{fall}"));
                }
                params.push("hdr10=1".to_string());
            }
            argv.push("-x265-params".to_string());
            argv.push(params.join(":"));
        },
        Codec::X264 => {
            let preset_name = Codec::x26x_preset_name(preset).unwrap_or("medium");
            argv.push("-preset".to_string());
            argv.push(preset_name.to_string());
            argv.push("-threads".to_string());
            argv.push(threads.to_string());
            let mut params = vec!["open-gop=0".to_string()];
            for (k, v) in &spec.codec_options {
                params.push(format!("{k}={v}"));
            }
            argv.push("-x264-params".to_string());
            argv.push(params.join(":"));
        },
    }

    argv.push("-fs".to_string());
    argv.push(max_output_bytes.to_string());
    argv.push("-progress".to_string());
    argv.push("pipe:1".to_string());
    argv.push("-f".to_string());
    argv.push("matroska".to_string());
    argv.push(output_path.to_string_lossy().into_owned());

    Ok(argv)
}

/// Redacts host filesystem paths from `argv` for safe inclusion in [`ferris_swarm_domain::ChunkReceipt`].
pub fn sanitize_argv(argv: &[String], input_path: &Path, output_path: &Path) -> Vec<String> {
    let in_str = input_path.to_string_lossy();
    let out_str = output_path.to_string_lossy();
    argv.iter()
        .map(|arg| {
            if arg == in_str.as_ref() {
                "<input>".to_string()
            } else if arg == out_str.as_ref() {
                "<output>".to_string()
            } else {
                arg.clone()
            }
        })
        .collect()
}

/// Redacts absolute host filesystem paths from FFmpeg stderr tails.
pub fn redact_host_paths(stderr: &str, sensitive_dirs: &[&Path]) -> String {
    let mut out = stderr.to_string();
    for dir in sensitive_dirs {
        let s = dir.to_string_lossy();
        if !s.is_empty() {
            out = out.replace(s.as_ref(), "<workdir>");
        }
    }
    out
}

/// Formats microseconds as decimal seconds with 6 fractional digits.
pub fn format_us_as_seconds(us: i64) -> String {
    let neg = us < 0;
    let abs = us.unsigned_abs();
    let secs = abs / 1_000_000;
    let frac = abs % 1_000_000;
    if neg {
        format!("-{secs}.{frac:06}")
    } else {
        format!("{secs}.{frac:06}")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ferris_swarm_domain::{ColorMetadata, PixelFormat, RateControl};

    use super::*;

    #[test]
    fn svt_parallelism_scales_with_slot_budget() {
        let budgets = [0, 1, 2, 3, 5, 6, 7, 11, 12, 14, 23, 24, u32::MAX];
        assert_eq!(
            budgets.map(svt_parallelism_level),
            [1, 1, 2, 3, 3, 4, 4, 4, 5, 5, 5, 6, 6]
        );
    }

    #[test]
    fn remote_argv_forces_matroska_and_protocol_whitelist() {
        let plan = ChunkPlan {
            chunk_id: 1,
            start_frame: 48,
            end_frame: 96,
            source_idr_pts_us: 1_000_000,
            trim_start_pts_us: 2_000_000,
            trim_end_pts_us: 4_000_000,
            duration_us: 2_000_000,
            expected_frames: 48,
            estimated_bytes: 500_000,
            is_merged_sub_gop: false,
            merge_count: 1,
        };
        let spec = EncodeSpec {
            codec: Codec::X264,
            rate_control: RateControl::CrfTenths(230),
            preset: Some(5),
            pixel_format: PixelFormat::Yuv420p,
            color: ColorMetadata::default(),
            fps_mode: FpsMode::Cfr { num: 24, den: 1 },
            codec_options: BTreeMap::new(),
        };
        let argv = build_encode_argv(
            Path::new("/tmp/lease/in.mkv"),
            false,
            &plan,
            &spec,
            "1:1",
            4,
            500_000,
            Path::new("/tmp/lease/out.mkv"),
        )
        .expect("valid argv");

        assert_eq!(argv[0], "-nostdin");
        assert!(
            argv.windows(2)
                .any(|w| w == ["-protocol_whitelist", "file,pipe"])
        );
        assert!(argv.windows(2).any(|w| w == ["-f", "matroska"]));
        assert!(argv.iter().any(|a| a.contains("trim=start=1.998500")));
        assert!(argv.windows(2).any(|w| w == ["-frames:v", "48"]));
    }

    #[test]
    fn local_slice_uses_fast_input_seek() {
        let plan = ChunkPlan {
            chunk_id: 3,
            start_frame: 120,
            end_frame: 168,
            source_idr_pts_us: 5_000_000,
            trim_start_pts_us: 5_000_000,
            trim_end_pts_us: 7_000_000,
            duration_us: 2_000_000,
            expected_frames: 48,
            estimated_bytes: 500_000,
            is_merged_sub_gop: false,
            merge_count: 1,
        };
        let spec = EncodeSpec {
            codec: Codec::SvtAv1,
            rate_control: RateControl::CrfTenths(280),
            preset: Some(6),
            pixel_format: PixelFormat::Yuv420p10le,
            color: ColorMetadata::default(),
            fps_mode: FpsMode::VfrPassthrough,
            codec_options: BTreeMap::new(),
        };
        let argv = build_encode_argv(
            Path::new("/data/movie.mkv"),
            true,
            &plan,
            &spec,
            "1:1",
            7,
            500_000,
            Path::new("/tmp/out.mkv"),
        )
        .expect("valid local argv");

        assert!(argv.windows(2).any(|w| w == ["-ss", "4.950000"]));
        assert!(argv.iter().any(|arg| arg == "-noaccurate_seek"));
        assert!(argv.windows(2).any(|w| w == ["-seek_timestamp", "1"]));
        assert!(
            argv.windows(2)
                .any(|w| w == ["-svtav1-params", "lp=4:enable-overlays=0"])
        );
        assert!(argv.iter().any(|arg| arg.contains("trim=start=4.998500")));
        assert!(argv.iter().any(|arg| arg == "-copyts"));
        assert!(argv.windows(2).any(|w| w == ["-fps_mode", "passthrough"]));
        assert!(argv.windows(2).any(|w| w == ["-enc_time_base:v", "1:1000"]));
    }
}
