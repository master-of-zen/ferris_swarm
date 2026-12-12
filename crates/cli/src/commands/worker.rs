use ferris_swarm_domain::DomainError;
use ferris_swarm_transport::{
    MdnsAdvertiser, ServerTimingConfig, WorkerHttpServer, WorkerIdentity,
    tls::resolve_lan_endpoint_hint,
};
use ferris_swarm_worker::WorkerEngine;
use std::{io::Write, sync::Arc};
use tokio_util::sync::CancellationToken;

use crate::{
    Result,
    cli::Worker,
    config::{Config, Slots},
    invalid,
};

pub async fn run(mut config: Config, args: Worker, cancel: CancellationToken) -> Result<()> {
    let settings = &mut config.worker;
    if let Some(dir) = args.temp_dir {
        settings.temp_dir = dir;
    }
    if let Some(n) = args.cpu_slots {
        settings.cpu_slots = Slots::Count(n);
    }
    let token = match args.token_file {
        Some(path) => Some(std::fs::read_to_string(path)?),
        None => std::env::var("FERRIS_SWARM_TOKEN").ok(),
    };
    if token.as_ref().is_some_and(|s| s.trim().is_empty()) {
        return Err(invalid("empty worker token"));
    }
    let identity = WorkerIdentity::load_or_create(
        &args.state_dir.unwrap_or_else(|| settings.state_dir.clone()),
        token,
    )?;
    if identity.worker_id.is_empty()
        || !identity
            .worker_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        || identity.token.is_empty()
    {
        return Err(invalid("invalid worker identity"));
    }
    let engine =
        Arc::new(WorkerEngine::initialize(settings.engine(identity.worker_id.clone())?).await?);
    let bind = args.bind.unwrap_or(settings.bind_address);
    let (server, handle) = WorkerHttpServer::bind_and_serve(
        bind,
        &identity,
        engine.clone(),
        ServerTimingConfig::default(),
        cancel.clone(),
    )
    .await?;
    let address = server.local_addr();
    let hint = resolve_lan_endpoint_hint(
        address,
        args.advertise_addr
            .or_else(|| settings.advertise_addr.clone())
            .as_deref(),
    );
    super::pair::check_endpoint(&hint)?;
    let caps = engine.capabilities();
    let _advertisement = if config.client.mdns {
        let codecs: Vec<_> = caps.capabilities.encoder_versions.keys().copied().collect();
        MdnsAdvertiser::start(&identity.worker_id, address.port(), &codecs)
            .map_err(|error| eprintln!("mDNS unavailable ({error})"))
            .ok()
    } else {
        None
    };
    eprintln!(
        "Worker {} listening at {hint} with {} CPU slots. Keep the pairing URI private.",
        identity.worker_id, caps.capacity.total_slots
    );
    println!("{}", identity.pairing_token(Some(hint)).encode_uri());
    std::io::stdout().flush()?;
    handle.await.map_err(std::io::Error::other)?;
    Err(DomainError::Cancelled)
}
