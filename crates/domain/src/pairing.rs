//! Pairing URI schema (`fswarm://v1/...`), peer records, and discovery status types.

use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

use crate::capability::{CapacityHint, WorkerCapabilities};
use crate::error::DomainError;

const PAIRING_URI_PREFIX: &str = "fswarm://v1/";

/// Serializable payload encoded inside a worker's `fswarm://v1/<base64url>` pairing URI.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingTokenV1 {
    pub worker_id: String,
    pub cert_sha256: [u8; 32],
    pub token: String,
    pub endpoint_hint: Option<String>,
}

impl fmt::Debug for PairingTokenV1 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingTokenV1")
            .field("worker_id", &self.worker_id)
            .field("cert_sha256", &hex::encode(self.cert_sha256))
            .field("token", &"[REDACTED]")
            .field("endpoint_hint", &self.endpoint_hint)
            .finish()
    }
}

#[derive(Serialize, Deserialize)]
struct PairingTokenWire {
    worker_id: String,
    cert_sha256: String,
    token: String,
    endpoint_hint: Option<String>,
}

impl PairingTokenV1 {
    /// Encodes the pairing payload into a single-line `fswarm://v1/<base64url_no_pad>` URI.
    pub fn encode_uri(&self) -> String {
        let wire = PairingTokenWire {
            worker_id: self.worker_id.clone(),
            cert_sha256: hex::encode(self.cert_sha256),
            token: self.token.clone(),
            endpoint_hint: self.endpoint_hint.clone(),
        };
        let json = serde_json::to_vec(&wire).expect("PairingTokenWire serialization is infallible");
        format!("{PAIRING_URI_PREFIX}{}", URL_SAFE_NO_PAD.encode(json))
    }

    /// Decodes and validates a `fswarm://v1/<base64url_no_pad>` pairing URI.
    pub fn decode_uri(uri: &str) -> Result<Self, DomainError> {
        let trimmed = uri.trim();
        let encoded = trimmed.strip_prefix(PAIRING_URI_PREFIX).ok_or_else(|| {
            DomainError::InvalidEncodeSpec(format!(
                "pairing URI must start with '{PAIRING_URI_PREFIX}'"
            ))
        })?;
        let raw = URL_SAFE_NO_PAD.decode(encoded).map_err(|err| {
            DomainError::InvalidEncodeSpec(format!("invalid base64url in pairing URI: {err}"))
        })?;
        let wire: PairingTokenWire = serde_json::from_slice(&raw).map_err(|err| {
            DomainError::InvalidEncodeSpec(format!("invalid JSON in pairing URI: {err}"))
        })?;
        if wire.worker_id.trim().is_empty() || wire.token.trim().is_empty() {
            return Err(DomainError::InvalidEncodeSpec(
                "pairing URI missing worker_id or token".to_string(),
            ));
        }
        let cert_bytes = hex::decode(wire.cert_sha256.trim()).map_err(|err| {
            DomainError::InvalidEncodeSpec(format!("invalid cert_sha256 hex: {err}"))
        })?;
        let cert_sha256: [u8; 32] = cert_bytes.try_into().map_err(|_| {
            DomainError::InvalidEncodeSpec(
                "cert_sha256 must decode to exactly 32 bytes".to_string(),
            )
        })?;
        Ok(Self {
            worker_id: wire.worker_id,
            cert_sha256,
            token: wire.token,
            endpoint_hint: wire.endpoint_hint,
        })
    }

    /// Formats `cert_sha256` as lowercase hex.
    pub fn cert_sha256_hex(&self) -> String {
        hex::encode(self.cert_sha256)
    }
}

/// Origin of a discovered peer entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PeerSource {
    Local,
    Paired,
    Static,
    Mdns,
}

/// Persisted peer credentials and endpoint stored in `~/.config/ferris-swarm/peers.toml`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerRecord {
    pub worker_id: String,
    pub endpoint: String,
    /// Optional pinned leaf certificate SHA-256 hex (when `None`, standard WebPKI roots apply).
    #[serde(default)]
    pub cert_sha256: Option<String>,
    /// Inline Bearer token (optional if `token_env` is used).
    #[serde(default)]
    pub token: Option<String>,
    /// Environment variable name holding the Bearer token (for WAN/CI deployments).
    #[serde(default)]
    pub token_env: Option<String>,
    #[serde(default = "default_peer_source")]
    pub source: PeerSource,
}

const fn default_peer_source() -> PeerSource {
    PeerSource::Paired
}

impl fmt::Debug for PeerRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerRecord")
            .field("worker_id", &self.worker_id)
            .field("endpoint", &self.endpoint)
            .field("cert_sha256", &self.cert_sha256)
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("token_env", &self.token_env)
            .field("source", &self.source)
            .finish()
    }
}

impl PeerRecord {
    /// Resolves the active Bearer token from `token` or `token_env`.
    pub fn resolve_token(&self) -> Result<String, DomainError> {
        if let Some(env_name) = &self.token_env {
            let value = std::env::var(env_name).map_err(|_| DomainError::AuthenticationFailed)?;
            if value.trim().is_empty() {
                return Err(DomainError::AuthenticationFailed);
            }
            return Ok(value);
        }
        self.token
            .clone()
            .filter(|t| !t.trim().is_empty())
            .ok_or(DomainError::AuthenticationFailed)
    }

    /// Parses the optional pinned leaf certificate SHA-256 hex digest.
    pub fn parsed_cert_pin(&self) -> Result<Option<[u8; 32]>, DomainError> {
        let Some(pin_hex) = &self.cert_sha256 else {
            return Ok(None);
        };
        let decoded = hex::decode(pin_hex.trim()).map_err(|err| {
            DomainError::InvalidEncodeSpec(format!("invalid cert_sha256 hex for peer: {err}"))
        })?;
        let arr: [u8; 32] = decoded.try_into().map_err(|_| {
            DomainError::InvalidEncodeSpec("cert_sha256 must be 32 bytes".to_string())
        })?;
        Ok(Some(arr))
    }
}

/// Candidate peer returned by layered peer discovery before capability probing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub worker_id: Option<String>,
    pub endpoint: String,
    pub record: Option<PeerRecord>,
    pub source: PeerSource,
}

/// Probed operational status of a peer for diagnostics and cohort gating.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PeerStatus {
    Ready {
        capabilities: WorkerCapabilities,
        capacity: CapacityHint,
    },
    Excluded {
        reason: String,
    },
    Unpaired {
        endpoint: String,
    },
    Error {
        reason: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_uri_round_trips_and_redacts_debug() {
        let token = PairingTokenV1 {
            worker_id: "worker-abc".to_string(),
            cert_sha256: [0xAB; 32],
            token: "super-secret-bearer-token".to_string(),
            endpoint_hint: Some("https://192.168.1.42:8443".to_string()),
        };
        let uri = token.encode_uri();
        assert!(uri.starts_with("fswarm://v1/"));
        let decoded = PairingTokenV1::decode_uri(&uri).expect("decode should succeed");
        assert_eq!(decoded, token);
        let dbg = format!("{decoded:?}");
        assert!(!dbg.contains("super-secret-bearer-token"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn pairing_uri_rejects_bad_prefix_or_short_pin() {
        assert!(PairingTokenV1::decode_uri("http://example.com").is_err());
        let bad = format!(
            "fswarm://v1/{}",
            URL_SAFE_NO_PAD
                .encode(r#"{"worker_id":"w","cert_sha256":"abcd","token":"t"}"#.as_bytes())
        );
        assert!(PairingTokenV1::decode_uri(&bad).is_err());
    }
}
