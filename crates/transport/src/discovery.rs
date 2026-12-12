//! `mdns-sd` LAN service advertisement and layered peer discovery (`peers.toml`, `--peer`, mDNS).

use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;
use std::time::{Duration, Instant};

use ferris_swarm_domain::{
    BoxFuture, Codec, DiscoveredPeer, DomainError, PROTOCOL_VERSION, PeerDiscovery, PeerRecord,
    PeerSource,
};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use tracing::{debug, warn};

/// mDNS service type advertised by `ferris-swarm worker`.
pub const MDNS_SERVICE_TYPE: &str = "_ferris-swarm._tcp.local.";

/// Active mDNS advertiser handle; automatically unregisters on drop.
pub struct MdnsAdvertiser {
    daemon: ServiceDaemon,
    fullname: String,
}

impl fmt::Debug for MdnsAdvertiser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MdnsAdvertiser")
            .field("fullname", &self.fullname)
            .finish_non_exhaustive()
    }
}

impl MdnsAdvertiser {
    /// Advertises this worker over LAN mDNS with static capability metadata only (never live slot
    /// counts or credentials).
    pub fn start(worker_id: &str, port: u16, codecs: &[Codec]) -> Result<Self, DomainError> {
        let daemon = ServiceDaemon::new()
            .map_err(|err| DomainError::Transport(format!("failed starting mDNS daemon: {err}")))?;

        let short_id: String = worker_id.chars().take(12).collect();
        let instance_name = format!("ferris-swarm-{short_id}");
        let host_name = format!("{instance_name}.local.");

        let codec_list = codecs
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");

        let mut props = HashMap::new();
        props.insert("worker_id".to_string(), worker_id.to_string());
        props.insert("proto_version".to_string(), PROTOCOL_VERSION.to_string());
        props.insert("codecs".to_string(), codec_list);

        let info = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            &instance_name,
            &host_name,
            (),
            port,
            props,
        )
        .map_err(|err| DomainError::Transport(format!("failed building mDNS ServiceInfo: {err}")))?
        .enable_addr_auto();

        let fullname = info.get_fullname().to_string();
        daemon.register(info).map_err(|err| {
            DomainError::Transport(format!("failed registering mDNS service: {err}"))
        })?;

        Ok(Self { daemon, fullname })
    }
}

impl Drop for MdnsAdvertiser {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

/// Layered peer discovery merging paired `peers.toml` records, CLI `--peer` static endpoints, and
/// LAN `mdns-sd` announcements.
#[derive(Debug, Clone)]
pub struct LayeredPeerDiscovery {
    pub paired_peers: Vec<PeerRecord>,
    pub static_peers: Vec<PeerRecord>,
    pub enable_mdns: bool,
    pub mdns_browse_timeout: Duration,
}

impl LayeredPeerDiscovery {
    /// Creates a discovery instance with a 1.5s default mDNS browse window.
    pub fn new(
        paired_peers: Vec<PeerRecord>,
        static_peers: Vec<PeerRecord>,
        enable_mdns: bool,
    ) -> Self {
        Self {
            paired_peers,
            static_peers,
            enable_mdns,
            mdns_browse_timeout: Duration::from_millis(1500),
        }
    }
}

impl PeerDiscovery for LayeredPeerDiscovery {
    fn discover_peers(&self) -> BoxFuture<'_, Result<Vec<DiscoveredPeer>, DomainError>> {
        Box::pin(async move {
            let mut by_worker_id: HashMap<String, DiscoveredPeer> = HashMap::new();
            let mut extras: Vec<DiscoveredPeer> = Vec::new();

            for record in &self.paired_peers {
                by_worker_id.insert(
                    record.worker_id.clone(),
                    DiscoveredPeer {
                        worker_id: Some(record.worker_id.clone()),
                        endpoint: record.endpoint.clone(),
                        record: Some(record.clone()),
                        source: PeerSource::Paired,
                    },
                );
            }

            for record in &self.static_peers {
                by_worker_id.insert(
                    record.worker_id.clone(),
                    DiscoveredPeer {
                        worker_id: Some(record.worker_id.clone()),
                        endpoint: record.endpoint.clone(),
                        record: Some(record.clone()),
                        source: PeerSource::Static,
                    },
                );
            }

            if self.enable_mdns {
                let timeout = self.mdns_browse_timeout;
                let mdns_found = tokio::task::spawn_blocking(move || browse_mdns_sync(timeout))
                    .await
                    .unwrap_or_default();

                for (worker_id, endpoint) in mdns_found {
                    if let Some(existing) = by_worker_id.get_mut(&worker_id) {
                        if existing.source != PeerSource::Paired
                            || existing
                                .record
                                .as_ref()
                                .is_none_or(|r| r.cert_sha256.is_none())
                        {
                            continue;
                        }
                        // Refresh dynamic LAN IP/port while preserving pinned cert_sha256 & token.
                        debug!(
                            worker_id = %worker_id,
                            old_endpoint = %existing.endpoint,
                            new_endpoint = %endpoint,
                            "updated paired peer endpoint from LAN mDNS"
                        );
                        existing.endpoint.clone_from(&endpoint);
                        if let Some(rec) = existing.record.as_mut() {
                            rec.endpoint = endpoint;
                        }
                    } else {
                        // Unknown LAN worker: never transmit credentials; report as unpaired.
                        extras.push(DiscoveredPeer {
                            worker_id: Some(worker_id),
                            endpoint,
                            record: None,
                            source: PeerSource::Mdns,
                        });
                    }
                }
            }

            let mut results: Vec<DiscoveredPeer> = by_worker_id.into_values().collect();
            results.extend(extras);
            results.sort_by(|a, b| a.endpoint.cmp(&b.endpoint));
            Ok(results)
        })
    }
}

fn browse_mdns_sync(timeout: Duration) -> Vec<(String, String)> {
    let daemon = match ServiceDaemon::new() {
        Ok(d) => d,
        Err(err) => {
            warn!(error = %err, "mDNS browse unavailable; continuing with static/paired peers");
            return Vec::new();
        },
    };
    let receiver = match daemon.browse(MDNS_SERVICE_TYPE) {
        Ok(r) => r,
        Err(err) => {
            warn!(error = %err, "failed browsing mDNS services");
            let _ = daemon.shutdown();
            return Vec::new();
        },
    };

    let mut discovered: HashMap<String, String> = HashMap::new();
    let deadline = Instant::now() + timeout;

    while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
        if rem.is_zero() {
            break;
        }
        if let Ok(ServiceEvent::ServiceResolved(resolved)) =
            receiver.recv_timeout(rem.min(Duration::from_millis(200)))
        {
            let Some(worker_id) = resolved.get_property_val_str("worker_id") else {
                continue;
            };
            if let Some(ip) = pick_best_ip(resolved.get_addresses()) {
                let port = resolved.get_port();
                let endpoint = match ip {
                    IpAddr::V4(v4) => format!("https://{v4}:{port}"),
                    IpAddr::V6(v6) => format!("https://[{v6}]:{port}"),
                };
                discovered.insert(worker_id.to_string(), endpoint);
            }
        }
    }

    let _ = daemon.stop_browse(MDNS_SERVICE_TYPE);
    let _ = daemon.shutdown();
    discovered.into_iter().collect()
}

fn pick_best_ip(addrs: &std::collections::HashSet<mdns_sd::ScopedIp>) -> Option<IpAddr> {
    let mut ipv4_fallback = None;
    let mut ipv6_fallback = None;
    for scoped in addrs {
        let ip = scoped.to_ip_addr();
        if ip.is_loopback() {
            continue;
        }
        match ip {
            IpAddr::V4(v4) if !v4.is_link_local() => return Some(IpAddr::V4(v4)),
            IpAddr::V4(v4) => ipv4_fallback = Some(IpAddr::V4(v4)),
            IpAddr::V6(v6) if !v6.is_unicast_link_local() => ipv6_fallback = Some(IpAddr::V6(v6)),
            IpAddr::V6(_) => {},
        }
    }
    ipv4_fallback.or(ipv6_fallback)
}
