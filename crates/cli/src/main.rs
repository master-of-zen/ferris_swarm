mod cli;
mod commands;
mod config;
mod logging;
mod progress;
mod web;

use std::path::Path;
use std::process::ExitCode;

use clap::Parser;
use ferris_swarm_domain::DomainError;
use tokio_util::sync::CancellationToken;

use cli::{Cli, Command};

type Result<T> = std::result::Result<T, DomainError>;

fn invalid(message: impl Into<String>) -> DomainError {
    DomainError::InvalidEncodeSpec(message.into())
}

fn parse() -> Result<Cli> {
    for arg in std::env::args_os().skip(1) {
        if arg == "--" {
            break;
        }
        let text = arg.to_string_lossy();
        match text.split('=').next() {
            Some("--slots") => {
                return Err(invalid(
                    "replace --slots with worker --cpu-slots N on the worker host",
                ));
            },
            Some("--encoder-params") => {
                return Err(invalid(
                    "replace --encoder-params with --codec, --crf, --preset and --codec-option",
                ));
            },
            _ => {},
        }
    }
    let cli = Cli::parse();
    if Path::new("nodes.toml").is_file()
        || cli
            .config
            .as_deref()
            .and_then(Path::file_name)
            .is_some_and(|n| n == "nodes.toml")
    {
        return Err(invalid(
            "move legacy nodes.toml aside and use ferris-swarm pair or peers.toml",
        ));
    }
    Ok(cli)
}

async fn run(cli: Cli) -> Result<()> {
    if matches!(cli.command, Command::Init) {
        return commands::init::run(cli.config.as_deref().unwrap_or(Path::new("config.toml")));
    }
    let mut config = config::load(cli.config.as_deref())?;
    if cli.no_mdns {
        config.client.mdns = false;
    }
    if let Some(dir) = cli.work_dir {
        config.client.work_dir = dir;
    }
    let _guard = logging::init(&config.logging)?;
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let listener = tokio::spawn(async move {
        #[cfg(unix)]
        tokio::select! {
            _ = tokio::signal::ctrl_c() => (),
            _ = term.recv() => (),
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
        stop.cancel();
    });
    tracing::info!("ferris-swarm started");
    let result = match cli.command {
        Command::Web {
            port,
            no_open,
            data_dir,
        } => web::run(config, port, no_open, data_dir, cancel).await,
        Command::Encode(args) => commands::encode::run(&config, args, cancel).await,
        Command::Workers { saved: true, .. } => commands::pair::saved(&config.client.peers_file),
        Command::Workers { pool, .. } => commands::workers::run(&config, pool, cancel).await,
        Command::Worker(args) => commands::worker::run(config, args, cancel).await,
        Command::Pair(args) => commands::pair::run(&config.client.peers_file, args).await,
        Command::Unpair { worker_id } => {
            commands::pair::unpair(&config.client.peers_file, &worker_id)
        },
        Command::Clean { remove } => {
            commands::clean::run(&config.client.work_dir, remove.as_deref())
        },
        Command::Init => unreachable!(),
    };
    listener.abort();
    tracing::info!(success = result.is_ok(), "command finished");
    result
}

#[tokio::main]
async fn main() -> ExitCode {
    let result = match parse() {
        Ok(cli) => run(cli).await,
        Err(e) => Err(e),
    };
    let Err(error) = result else {
        return ExitCode::SUCCESS;
    };
    match &error {
        DomainError::InvalidEncodeSpec(reason) | DomainError::InvalidInput(reason) => {
            eprintln!("error: {reason}");
        },
        DomainError::EncodeFailed { stderr_tail, .. } if !stderr_tail.is_empty() => {
            eprintln!("{error}");
            for line in stderr_tail
                .lines()
                .rev()
                .take(8)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                eprintln!("  {line}");
            }
        },
        _ => eprintln!("{error}"),
    }
    if let DomainError::ResumeSpecMismatch { diffs } = &error {
        for diff in diffs {
            eprintln!("  {diff}");
        }
        eprintln!("Use --resume to keep saved settings or --fresh to start over.");
    }
    ExitCode::from(error.exit_code() as u8)
}
