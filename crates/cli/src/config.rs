use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use ferris_swarm_domain::{Codec, LocalMode, PixelFormat};
use ferris_swarm_worker::WorkerConfig;
use serde::Deserialize;

use crate::{Result, invalid};

pub const EXAMPLE: &str = include_str!("../../../config.toml");

fn user_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("ferris-swarm")
}

fn cache() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from(".cache"))
        .join("ferris-swarm")
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub client: Client,
    pub worker: Worker,
    pub media: Media,
    pub logging: Logging,
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Client {
    pub local_mode: LocalMode,
    pub work_dir: PathBuf,
    pub peers_file: PathBuf,
    pub max_chunk_retries: u32,
    pub mdns: bool,
}

impl Default for Client {
    fn default() -> Self {
        Self {
            local_mode: LocalMode::Auto,
            work_dir: cache().join("jobs"),
            peers_file: user_dir().join("peers.toml"),
            max_chunk_retries: 3,
            mdns: true,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
pub enum Slots {
    Count(u32),
    Mode(String),
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Worker {
    pub bind_address: SocketAddr,
    pub advertise_addr: Option<String>,
    pub state_dir: PathBuf,
    pub temp_dir: PathBuf,
    pub cpu_slots: Slots,
    pub min_free_disk_gib: u64,
    pub max_input_bytes: u64,
    pub stall_timeout_secs: u64,
    pub max_attempt_secs: u64,
}

impl Default for Worker {
    fn default() -> Self {
        Self {
            bind_address: ([0, 0, 0, 0], 8443).into(),
            advertise_addr: None,
            state_dir: user_dir().join("worker"),
            temp_dir: cache().join("worker"),
            cpu_slots: Slots::Mode("auto".into()),
            min_free_disk_gib: 2,
            max_input_bytes: 64 << 20,
            stall_timeout_secs: 60,
            max_attempt_secs: 3600,
        }
    }
}

impl Worker {
    pub fn engine(&self, id: String) -> Result<WorkerConfig> {
        let mut cfg = WorkerConfig::default_for_temp(id, self.temp_dir.clone());
        cfg.cpu_slots = match &self.cpu_slots {
            Slots::Mode(s) if s == "auto" => None,
            Slots::Count(n) if *n > 0 => Some(*n),
            _ => return Err(invalid("cpu_slots must be a positive integer or 'auto'")),
        };
        cfg.min_free_disk_bytes = self
            .min_free_disk_gib
            .checked_mul(1 << 30)
            .ok_or_else(|| invalid("min_free_disk_gib is too large"))?;
        if self.max_input_bytes == 0 || self.stall_timeout_secs == 0 || self.max_attempt_secs == 0 {
            return Err(invalid("worker limits must be positive"));
        }
        cfg.max_input_bytes = self.max_input_bytes;
        cfg.stall_timeout_secs = self.stall_timeout_secs;
        cfg.max_attempt_secs = self.max_attempt_secs;
        Ok(cfg)
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Media {
    pub codec: Codec,
    pub crf: f32,
    pub preset: Option<u8>,
    pub pixel_format: Option<PixelFormat>,
    pub sub_gop_max_byte_ratio: f64,
    pub sub_gop_max_frame_ratio: f64,
    pub max_merged_frames: u64,
    pub max_merged_bytes: u64,
}

impl Default for Media {
    fn default() -> Self {
        Self {
            codec: Codec::SvtAv1,
            crf: 28.0,
            preset: None,
            pixel_format: None,
            sub_gop_max_byte_ratio: 1.5,
            sub_gop_max_frame_ratio: 2.0,
            max_merged_frames: 600,
            max_merged_bytes: 64 << 20,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Logging {
    pub dir: PathBuf,
    pub level: String,
}

impl Default for Logging {
    fn default() -> Self {
        Self {
            dir: cache().join("logs"),
            level: "info".into(),
        }
    }
}

pub fn load(explicit: Option<&Path>) -> Result<Config> {
    let local = Path::new("config.toml");
    let user = user_dir().join(local);
    let path = if let Some(path) = explicit {
        path
    } else if local.try_exists()? {
        local
    } else if user.try_exists()? {
        &user
    } else {
        return Ok(Config::default());
    };
    let raw = fs::read_to_string(path)
        .map_err(|e| invalid(format!("cannot read {} ({e})", path.display())))?;
    let cfg: Config = toml::from_str(&raw).map_err(|e| {
        invalid(format!(
            "{} — {}. Use ferris-swarm init for a v1 example.",
            path.display(),
            e.message()
        ))
    })?;
    cfg.worker.engine("local".into())?;
    if !(1..=3).contains(&cfg.client.max_chunk_retries) {
        return Err(invalid("max_chunk_retries must be between 1 and 3"));
    }
    for ratio in [
        cfg.media.sub_gop_max_byte_ratio,
        cfg.media.sub_gop_max_frame_ratio,
    ] {
        if !ratio.is_finite() || ratio <= 0.0 {
            return Err(invalid("merge ratios must be positive and finite"));
        }
    }
    if cfg.media.max_merged_frames == 0 || cfg.media.max_merged_bytes == 0 {
        return Err(invalid("merge limits must be positive"));
    }
    Ok(cfg)
}
