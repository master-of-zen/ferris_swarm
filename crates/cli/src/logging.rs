use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;

use crate::{Result, config::Logging, invalid};

pub fn init(config: &Logging) -> Result<WorkerGuard> {
    let filter = EnvFilter::try_new(&config.level)
        .map_err(|e| invalid(format!("invalid logging level ({e})")))?;
    let file = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("ferris-swarm.log")
        .build(&config.dir)
        .map_err(|e| {
            std::io::Error::other(format!(
                "cannot open log directory {} ({e})",
                config.dir.display()
            ))
        })?;
    let (writer, guard) = tracing_appender::non_blocking(file);
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(writer)
        .init();
    Ok(guard)
}
