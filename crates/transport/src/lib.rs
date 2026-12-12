//! TLS 1.3 HTTP/2 worker server and client, leaf-certificate SHA-256 pinning, framed response
//! streaming, and layered mDNS/static peer discovery.

pub mod client;
pub mod discovery;
pub mod framing;
pub mod server;
pub mod tls;

pub use client::{ClientTimingConfig, HttpChunkExecutor};
pub use discovery::{LayeredPeerDiscovery, MdnsAdvertiser};
pub use server::{ServerTimingConfig, WorkerHttpServer};
pub use tls::{WorkerIdentity, build_client_tls_config, install_crypto_provider};
