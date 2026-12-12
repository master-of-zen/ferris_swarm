use std::{net::SocketAddr, path::PathBuf};

use clap::{Args, Parser, Subcommand, ValueEnum};
use ferris_swarm_domain::{Codec, LocalMode, PixelFormat};

#[derive(Parser)]
#[command(
    name = "ferris-swarm",
    version,
    about = "Scene-based local and distributed video encoding"
)]
pub struct Cli {
    /// Use this TOML configuration instead of searching the current and user directories.
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,
    /// Disable LAN advertisement and discovery.
    #[arg(long, global = true)]
    pub no_mdns: bool,
    /// Directory holding resumable jobs.
    #[arg(long, global = true)]
    pub work_dir: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Encode a video and remux its non-video streams into Matroska.
    Encode(Encode),
    /// Serve authenticated HTTPS encoding requests.
    Worker(Worker),
    /// Probe workers and show compatibility and free slots.
    Workers(Pool),
    /// Verify a worker and save its credentials. Reads stdin or a hidden prompt by default.
    Pair(Pair),
    /// List saved jobs, or remove one unlocked job by its full key.
    Clean {
        #[arg(long, value_name = "KEY")]
        remove: Option<String>,
    },
    /// Create a starter config.toml without replacing an existing file.
    Init,
}

#[derive(Args)]
pub struct Pool {
    /// Use the local engine automatically, always, or never (auto, on, off).
    #[arg(long)]
    pub local: Option<LocalMode>,
    /// Limit remote candidates to these HTTPS endpoints. Repeat for multiple peers.
    #[arg(long = "peer", value_name = "HTTPS_URL")]
    pub peers: Vec<String>,
    /// Choose svt-av1, aom-av1, x265, or x264.
    #[arg(long)]
    pub codec: Option<Codec>,
    /// Override the source pixel format.
    #[arg(long, alias = "pix-fmt")]
    pub pixel_format: Option<PixelFormat>,
}

#[derive(Args)]
pub struct Encode {
    pub input: PathBuf,
    pub output: PathBuf,
    #[command(flatten)]
    pub pool: Pool,
    /// Constant rate factor (default 28).
    #[arg(long)]
    pub crf: Option<f32>,
    /// Encoder speed preset, numeric and codec-specific.
    #[arg(long)]
    pub preset: Option<u8>,
    /// Set a validated codec option. Repeat for multiple settings.
    #[arg(long = "codec-option", value_name = "KEY=VALUE")]
    pub options: Vec<String>,
    /// Continue with the settings saved in the manifest.
    #[arg(long, conflicts_with = "fresh")]
    pub resume: bool,
    /// Discard saved progress for this input and output.
    #[arg(long)]
    pub fresh: bool,
    #[arg(long, value_enum, default_value = "auto")]
    pub progress: Progress,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Progress {
    Auto,
    Plain,
    Json,
}

#[derive(Args)]
pub struct Worker {
    /// Listen address, with port. Port 0 requests an available port.
    #[arg(long, alias = "bind-address")]
    pub bind: Option<SocketAddr>,
    #[arg(long)]
    pub advertise_addr: Option<String>,
    #[arg(long)]
    pub state_dir: Option<PathBuf>,
    #[arg(long)]
    pub temp_dir: Option<PathBuf>,
    /// Maximum number of concurrent encodes on this worker.
    #[arg(long)]
    pub cpu_slots: Option<u32>,
    /// File containing the worker's raw bearer token.
    #[arg(long)]
    pub token_file: Option<PathBuf>,
}

#[derive(Args)]
pub struct Pair {
    #[arg(hide = true, conflicts_with = "token_file")]
    pub uri: Option<String>,
    /// Read a pairing URI from this file.
    #[arg(long)]
    pub token_file: Option<PathBuf>,
    /// Override the HTTPS endpoint in the pairing URI.
    #[arg(long)]
    pub endpoint: Option<String>,
}
