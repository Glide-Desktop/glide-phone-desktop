use serde::{Deserialize, Serialize};

use super::packet::{NetworkPacket, PACKET_TYPE_PAIR};

/// KDE Connect v8: SHA-256 of the two DER `SubjectPublicKeyInfo` values in
/// descending byte order, followed by the decimal request timestamp.
#[must_use]
pub fn verification_code(local_cert: &[u8], peer_cert: &[u8], timestamp: i64) -> Option<String> {
    use x509_parser::prelude::parse_x509_certificate;

    let (_, local) = parse_x509_certificate(local_cert).ok()?;
    let (_, peer) = parse_x509_certificate(peer_cert).ok()?;
    let a = local.public_key().raw;
    let b = peer.public_key().raw;
    let (first, second) = if a >= b { (a, b) } else { (b, a) };
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    hash.update(first);
    hash.update(second);
    hash.update(timestamp.to_string().as_bytes());
    let digest = hash.finish();
    let bytes = digest.as_ref();
    Some(format!("{:02X}{:02X}{:02X}{:02X}", bytes[0], bytes[1], bytes[2], bytes[3]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairBody {
    pub pair: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<i64>,
    #[serde(rename = "glidePairId", skip_serializing_if = "Option::is_none")]
    pub pair_id: Option<u64>,
}

impl PairBody {
    #[must_use]
    pub const fn new(pair: bool) -> Self {
        Self { pair, timestamp: None, pair_id: None }
    }

    #[must_use]
    pub fn request() -> Self {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok());
        Self { pair: true, timestamp, pair_id: None }
    }

    #[must_use]
    pub const fn accept() -> Self {
        Self { pair: true, timestamp: None, pair_id: None }
    }

    #[must_use]
    pub const fn reject() -> Self {
        Self { pair: false, timestamp: None, pair_id: None }
    }

    pub fn to_packet(&self) -> Result<NetworkPacket, serde_json::Error> {
        let value = serde_json::to_value(self)?;
        Ok(NetworkPacket::new(PACKET_TYPE_PAIR, value))
    }

    pub fn from_packet(packet: &NetworkPacket) -> Result<Self, serde_json::Error> {
        serde_json::from_value(packet.body.clone())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PairState {
    #[default]
    Unpaired,
    RequestedByPeer,
    RequestedByLocal,
    Paired,
}

#[cfg(test)]
mod tests {
    use super::verification_code;
    use crate::crypto::cert::IdentityCert;

    #[test]
    fn verification_code_matches_on_both_peers_and_depends_on_timestamp() {
        let a = IdentityCert::generate("peer_a").unwrap();
        let b = IdentityCert::generate("peer_b").unwrap();
        let first = verification_code(&a.cert_der, &b.cert_der, 123).unwrap();
        assert_eq!(first, verification_code(&b.cert_der, &a.cert_der, 123).unwrap());
        assert_ne!(first, verification_code(&a.cert_der, &b.cert_der, 124).unwrap());
        assert_eq!(first.len(), 8);
        assert!(verification_code(&[], &a.cert_der, 123).is_none());
    }
}
