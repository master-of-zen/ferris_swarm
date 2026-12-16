use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::Path,
    time::Duration,
};

use ferris_swarm_domain::{
    ChunkExecutor, DomainError, PROTOCOL_VERSION, PairingTokenV1, PeerRecord, PeerSource,
};
use ferris_swarm_transport::{ClientTimingConfig, HttpChunkExecutor};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::{Result, cli::Pair, invalid};

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Peers {
    #[serde(default)]
    pub peers: Vec<PeerRecord>,
}

pub fn check_endpoint(value: &str) -> Result<()> {
    let url = reqwest::Url::parse(value).map_err(|_| invalid("invalid HTTPS endpoint"))?;
    if url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid(
            "expected HTTPS endpoint without credentials, query or fragment",
        ));
    }
    Ok(())
}

pub fn read(path: &Path) -> Result<Peers> {
    if !path.try_exists()? {
        return Ok(Peers::default());
    }
    let data: Peers = toml::from_str(&fs::read_to_string(path)?).map_err(|_| {
        invalid(format!(
            "invalid peers file {} (expected [[peers]] records)",
            path.display()
        ))
    })?;
    for peer in &data.peers {
        check_endpoint(&peer.endpoint)?;
        peer.parsed_cert_pin()?;
        if peer.worker_id.trim().is_empty() || peer.token.is_some() == peer.token_env.is_some() {
            return Err(invalid(
                "each peer needs a worker_id and exactly one of token or token_env",
            ));
        }
    }
    Ok(data)
}

pub async fn run(path: &Path, args: Pair) -> Result<()> {
    let text = if let Some(uri) = args.uri {
        eprintln!(
            "Warning: command arguments may expose credentials. Prefer stdin or --token-file."
        );
        uri
    } else if let Some(file) = args.token_file {
        fs::read_to_string(file)?
    } else if io::stdin().is_terminal() {
        rpassword::prompt_password("Pairing URI (hidden): ")?
    } else {
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        line
    };
    let id = pair(path, &text, args.endpoint).await?;
    println!("Paired {id}. Check availability with ferris-swarm workers.");
    Ok(())
}

pub async fn pair(path: &Path, text: &str, endpoint: Option<String>) -> Result<String> {
    let token = PairingTokenV1::decode_uri(text)
        .map_err(|_| invalid("Invalid pairing code. Copy the entire code from the worker."))?;
    let pin = token.cert_sha256_hex();
    let endpoint = endpoint
        .or(token.endpoint_hint)
        .ok_or_else(|| invalid("This code has no address. Provide the worker's HTTPS endpoint."))?;
    check_endpoint(&endpoint)?;
    let record = PeerRecord {
        worker_id: token.worker_id,
        endpoint,
        cert_sha256: Some(pin),
        token: Some(token.token),
        token_env: None,
        source: PeerSource::Paired,
    };
    let client = HttpChunkExecutor::from_peer_record(&record, ClientTimingConfig::default())?;
    let caps = tokio::time::timeout(Duration::from_secs(15), client.capabilities())
        .await
        .map_err(|_| DomainError::Transport("pairing timed out".into()))??
        .capabilities;
    if caps.worker_id != record.worker_id || caps.proto_version != PROTOCOL_VERSION {
        return Err(invalid("worker identity or protocol mismatch"));
    }
    update(path, |data| {
        if data.peers.iter().any(|p| {
            p.source != PeerSource::Paired
                && (p.worker_id == record.worker_id || p.endpoint == record.endpoint)
        }) {
            return Err(invalid(
                "This address or worker ID belongs to a static entry in peers.toml.",
            ));
        }
        data.peers
            .retain(|p| p.worker_id != record.worker_id && p.endpoint != record.endpoint);
        data.peers.push(record);
        Ok(())
    })?;
    Ok(caps.worker_id)
}

pub fn saved(path: &Path) -> Result<()> {
    let records = read(path)?.peers;
    if records.is_empty() {
        println!("No saved workers. Run ferris-swarm pair to add one.");
    }
    for record in records {
        let kind = if record.source == PeerSource::Paired {
            "paired"
        } else {
            "static"
        };
        println!("{}  {kind}  {}", record.worker_id, record.endpoint);
    }
    Ok(())
}

pub fn unpair(path: &Path, worker_id: &str) -> Result<()> {
    forget(path, worker_id)?;
    println!("Forgot {worker_id} on this client. The worker's credentials are unchanged.");
    Ok(())
}

pub fn forget(path: &Path, worker_id: &str) -> Result<()> {
    update(path, |data| {
        let index = data
            .peers
            .iter()
            .position(|p| p.worker_id == worker_id)
            .ok_or_else(|| {
                invalid("unknown worker ID. Run ferris-swarm workers --saved to list IDs.")
            })?;
        if data.peers[index].source != PeerSource::Paired {
            return Err(invalid(format!(
                "this is a static worker. Edit {} to remove it.",
                path.display()
            )));
        }
        data.peers.remove(index);
        Ok(())
    })
}

fn update(path: &Path, edit: impl FnOnce(&mut Peers) -> Result<()>) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let lock = fs::File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path.with_extension("lock"))?;
    lock.try_lock()
        .map_err(|_| DomainError::Io("peers file is busy".into()))?;
    let mut data = read(path)?;
    edit(&mut data)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(
        toml::to_string_pretty(&data)
            .map_err(|_| invalid("failed serializing peers"))?
            .as_bytes(),
    )?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}
