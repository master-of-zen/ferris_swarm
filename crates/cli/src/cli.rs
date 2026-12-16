use std::{net::SocketAddr, path::PathBuf};

use clap::{Args, Parser, Subcommand, ValueEnum};
use ferris_swarm_domain::{Codec, LocalMode, PixelFormat};

#[derive(Parser)]
#[command(
    name = "ferris-swarm",
    version,
    about = "Scene-based local and distributed video encoding",
    after_help = "Open the browser dashboard\n  ferris-swarm web\n\nFirst local encode (requires ffmpeg and ffprobe on PATH)\n  ferris-swarm encode input.mp4 output.mkv --local only --dry-run\n  ferris-swarm encode input.mp4 output.mkv --local only\n\nTo add a computer, run 'ferris-swarm worker' on it, then 'ferris-swarm pair' here.\nRerun an interrupted encode with the same paths to reuse verified chunks."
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
    /// Open the local control panel for encoding videos and managing workers.
    Web {
        /// Loopback port. By default the operating system picks an available port.
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Prepare the private browser shortcut without opening it.
        #[arg(long)]
        no_open: bool,
        /// Private directory for uploads, saved jobs and downloadable results.
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Encode a video and remux its non-video streams into Matroska.
    #[command(
        after_help = "Examples\n  ferris-swarm encode movie.mp4 movie.mkv\n  ferris-swarm encode input.mkv smaller.mkv --codec svt-av1 --crf 30 --preset 7\n  ferris-swarm encode input.mkv fast.mkv --codec x264 --preset 0 --local only\n\nAn interrupted encode resumes automatically with the same paths and settings.\nUse --resume to keep saved settings when they differ, or --fresh to discard saved chunks."
    )]
    Encode(Encode),
    /// Serve authenticated HTTPS encoding requests.
    Worker(Worker),
    /// Probe workers and show compatibility and free slots.
    Workers {
        #[command(flatten)]
        pool: Pool,
        /// List saved worker IDs and endpoints offline, without reading tokens from the environment.
        #[arg(long, conflicts_with_all = ["peers", "local", "codec", "pixel_format"])]
        saved: bool,
    },
    /// Verify a worker and save its credentials. Reads stdin or a hidden prompt by default.
    Pair(Pair),
    /// Forget a paired worker on this client. Find its ID with workers --saved.
    Unpair {
        /// Full worker ID to forget.
        worker_id: String,
    },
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
    /// auto prefers ready peers, on includes this machine, only stays on this machine, off requires peers.
    #[arg(long)]
    pub local: Option<LocalMode>,
    /// Limit remote candidates to these HTTPS endpoints. Repeat for multiple peers.
    #[arg(long = "peer", value_name = "HTTPS_URL")]
    pub peers: Vec<String>,
    /// Choose svt-av1 (default), aom-av1, x265, or x264.
    #[arg(long)]
    pub codec: Option<Codec>,
    /// Set yuv420p or yuv420p10le. Non-SVT codecs also accept yuv422p10le and yuv444p10le.
    #[arg(long, alias = "pix-fmt")]
    pub pixel_format: Option<PixelFormat>,
}

#[derive(Args)]
pub struct Encode {
    /// Source video file. The first video track is encoded.
    pub input: PathBuf,
    /// Destination Matroska file (.mkv), distinct from the input.
    pub output: PathBuf,
    #[command(flatten)]
    pub pool: Pool,
    /// Quality (default 28). Lower preserves more detail. AV1 integers 0–63, x264/x265 0–51.
    #[arg(long)]
    pub crf: Option<f32>,
    /// SVT 0–13 (6), AOM 0–8 (4), higher is faster. x264/x265 0–9 (5), lower is faster.
    #[arg(long)]
    pub preset: Option<u8>,
    /// Set a codec option such as keyint=120 for x265. Repeat for multiple settings.
    #[arg(long = "codec-option", value_name = "KEY=VALUE")]
    pub options: Vec<String>,
    /// Continue an existing job using its saved settings, ignoring supplied encoder settings.
    #[arg(long, conflicts_with = "fresh")]
    pub resume: bool,
    /// Discard saved progress for this input and output.
    #[arg(long)]
    pub fresh: bool,
    /// Check input, output directory, settings and workers without encoding or uploading video.
    #[arg(long)]
    pub dry_run: bool,
    /// Allow replacing an existing destination after successful remux.
    #[arg(long)]
    pub overwrite: bool,
    /// Live terminal display, plain lines, or newline-delimited JSON on stdout.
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
    /// Address clients can reach, e.g. 192.168.1.5:8443.
    #[arg(long)]
    pub advertise_addr: Option<String>,
    /// Directory for this worker's persistent identity and credentials.
    #[arg(long)]
    pub state_dir: Option<PathBuf>,
    /// Scratch directory for in-flight transfers and encodes.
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
