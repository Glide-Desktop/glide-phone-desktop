use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::PhoneManager;
use crate::config::PairedDevice;
use crate::plugins::notifications::create_request_packet;
use crate::protocol::packet::NetworkPacket;
use crate::protocol::pair::{PairBody, PairState};

pub(super) const PAIRING_TIMEOUT: Duration = Duration::from_secs(30);

fn new_pair_id() -> std::io::Result<u64> {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 8];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| std::io::Error::other("could not generate pairing identifier"))?;
    Ok(u64::from_be_bytes(bytes) >> 1)
}

impl PhoneManager {
    pub fn set_explicit_pairing(&mut self, device_id: &str, enabled: bool) {
        if enabled {
            self.explicit_pairing_peers.insert(device_id.to_string());
            if self.devices.get(device_id).is_some_and(|device| device.pair_state == PairState::RequestedByLocal)
                && self.pairing_timestamps.contains_key(device_id)
                && !self.explicit_pairings.contains_key(device_id)
            {
                if let (Ok(pair_id), Some(timestamp)) = (new_pair_id(), PairBody::request().timestamp) {
                    self.pairing_ids.insert(device_id.to_string(), pair_id);
                    self.pairing_timestamps.insert(device_id.to_string(), timestamp);
                    self.explicit_pairings.insert(device_id.to_string(), (false, false, Instant::now()));
                } else {
                    self.pairing_timestamps.remove(device_id);
                    if let Some(device) = self.devices.get_mut(device_id) {
                        device.pair_state = PairState::Unpaired;
                    }
                    tracing::error!(%device_id, "could not generate pairing identifier");
                }
            }
        } else {
            self.explicit_pairing_peers.remove(device_id);
        }
    }

    pub fn set_outdated_glide_peer(&mut self, device_id: &str, outdated: bool) {
        if outdated {
            self.outdated_glide_peers.insert(device_id.to_string());
            if let Some(device) = self.devices.get_mut(device_id)
                && device.pair_state == PairState::RequestedByLocal
            {
                device.pair_state = PairState::Unpaired;
                self.pairing_timestamps.remove(device_id);
                self.pairing_ids.remove(device_id);
                tracing::warn!(%device_id, "queued pairing cancelled: peer must be updated");
                self.notify.notify_waiters();
            }
        } else {
            self.outdated_glide_peers.remove(device_id);
        }
    }

    pub fn accept_pair(
        &mut self, device_id: &str, fingerprint: String,
    ) -> Result<NetworkPacket, Box<dyn std::error::Error + Send + Sync>> {
        if self.outdated_glide_peers.contains(device_id) && !self.is_paired(device_id) {
            return Err("update Glide Phone on the peer before pairing".into());
        }
        if self.explicit_pairing_peers.contains(device_id) {
            if !self.is_connected(device_id) {
                return Err("device is disconnected".into());
            }
            self.expire_pairings();
            if let Some((local, remote, _)) = self.explicit_pairings.get_mut(device_id) {
                if *local {
                    return Err("local confirmation already sent".into());
                }
                *local = true;
                let remote_confirmed = *remote;
                let pair_id = self.pairing_ids.get(device_id).copied().ok_or("missing pairing identifier")?;
                let packet = PairBody { pair: true, timestamp: None, pair_id: Some(pair_id) }.to_packet()?;
                self.send_to_device(device_id, packet.clone());
                tracing::info!(%device_id, "local user confirmed pairing");
                if remote_confirmed {
                    self.finish_explicit_pair(device_id)?;
                }
                self.notify.notify_waiters();
                return Ok(packet);
            }
            let device = self.devices.get(device_id).ok_or("device not found")?;
            if device.pair_state != PairState::Unpaired {
                return Err("device is not available for pairing".into());
            }
            let mut request = PairBody::request();
            let timestamp = request.timestamp.ok_or("clock unavailable")?;
            let pair_id = new_pair_id()?;
            request.pair_id = Some(pair_id);
            let peer = self.peer_certificates.get(device_id).ok_or("peer certificate unavailable")?;
            crate::protocol::pair::verification_code(&self.cert.cert_der, peer, timestamp)
                .ok_or("invalid peer certificate")?;
            self.pairing_timestamps.insert(device_id.to_string(), timestamp);
            self.pairing_ids.insert(device_id.to_string(), pair_id);
            self.explicit_pairings.insert(device_id.to_string(), (false, false, Instant::now()));
            self.devices.get_mut(device_id).unwrap().pair_state = PairState::RequestedByLocal;
            let packet = request.to_packet()?;
            self.send_to_device(device_id, packet.clone());
            tracing::info!(%device_id, "requested pairing; waiting for both confirmations");
            self.notify.notify_waiters();
            return Ok(packet);
        }
        if self.devices.get(device_id).is_some_and(|device| device.pair_state == PairState::RequestedByPeer)
            && !self.is_connected(device_id)
            && fingerprint.is_empty()
        {
            return Err("phone disconnected before pairing could be accepted".into());
        }
        let device = self.devices.get_mut(device_id).ok_or_else(|| format!("device not found: {device_id}"))?;

        let has_explicit_fp = !fingerprint.is_empty();
        let resolved_fp = if fingerprint.is_empty() {
            device.peer_fingerprint.clone().unwrap_or_default()
        } else {
            device.peer_fingerprint = Some(fingerprint.clone());
            fingerprint
        };

        let should_finalize = device.pair_state == PairState::RequestedByPeer || has_explicit_fp;
        if should_finalize && resolved_fp.is_empty() {
            return Err("the phone has not shown a certificate to pair with".into());
        }
        let pair_body = if should_finalize {
            device.pair_state = PairState::Paired;
            tracing::info!(%device_id, "accepted pairing request");
            let dev_name = device.name.clone();
            self.config.paired_devices.insert(
                device_id.to_string(),
                PairedDevice { id: device_id.to_string(), name: dev_name, fingerprint: resolved_fp, last_seen: None },
            );
            self.config.save_if_configured();
            PairBody::accept()
        } else {
            device.pair_state = PairState::RequestedByLocal;
            tracing::info!(%device_id, "requested pairing");
            let request = PairBody::request();
            if let Some(timestamp) = request.timestamp {
                self.pairing_timestamps.insert(device_id.to_string(), timestamp);
            }
            request
        };

        let is_now_paired = device.pair_state == PairState::Paired;
        let packet = pair_body.to_packet()?;
        self.send_to_device(device_id, packet.clone());
        if is_now_paired {
            self.send_to_device(device_id, create_request_packet());
            self.greet(device_id);
        }
        self.notify.notify_waiters();
        Ok(packet)
    }

    pub fn send_pending_pair_request(&self, device_id: &str) {
        if self.devices.get(device_id).is_some_and(|device| device.pair_state == PairState::RequestedByLocal)
            && let Some(timestamp) = self.pairing_timestamps.get(device_id)
            && let Ok(packet) = (PairBody {
                pair: true,
                timestamp: Some(*timestamp),
                pair_id: self.pairing_ids.get(device_id).copied(),
            })
            .to_packet()
        {
            self.send_to_device(device_id, packet);
        }
    }

    pub fn reject_pair(&mut self, device_id: &str) -> Result<NetworkPacket, Box<dyn std::error::Error + Send + Sync>> {
        self.pairing_timestamps.remove(device_id);
        let pair_id = self.pairing_ids.remove(device_id);
        self.explicit_pairings.remove(device_id);
        self.presenter_events.retain(|(id, _)| id != device_id);
        if let Some(device) = self.devices.get_mut(device_id) {
            device.pair_state = PairState::Unpaired;
            device.notifications.clear();
            device.seen_notifications.clear();
        }
        self.config.paired_devices.remove(device_id);
        self.config.save_if_configured();
        let pair_body = PairBody { pair: false, timestamp: None, pair_id };
        let packet = pair_body.to_packet()?;
        self.send_to_device(device_id, packet.clone());
        self.notify.notify_waiters();
        Ok(packet)
    }

    pub(super) fn handle_pair_packet(&mut self, device_id: &str, device_name: String, packet: &NetworkPacket) {
        if self.outdated_glide_peers.contains(device_id) && !self.is_paired(device_id) {
            tracing::warn!(%device_id, "pairing requires an updated Glide Phone on the peer");
            if let Ok(rejection) = PairBody::reject().to_packet() {
                self.send_to_device(device_id, rejection);
            }
            return;
        }
        if self.explicit_pairing_peers.contains(device_id) {
            self.handle_explicit_pair_packet(device_id, packet);
            return;
        }
        let (Ok(pair), Some(device)) = (PairBody::from_packet(packet), self.devices.get_mut(device_id)) else {
            return;
        };
        if !pair.pair {
            self.pairing_timestamps.remove(device_id);
            device.pair_state = PairState::Unpaired;
            device.notifications.clear();
            device.seen_notifications.clear();
            self.presenter_events.retain(|(id, _)| id != device_id);
            self.config.paired_devices.remove(device_id);
            self.config.save_if_configured();
        } else if device.pair_state == PairState::RequestedByLocal {
            let Some(fingerprint) = device.peer_fingerprint.clone().filter(|fingerprint| !fingerprint.is_empty())
            else {
                tracing::warn!(%device_id, "a phone accepted pairing before showing a certificate");
                return;
            };
            device.pair_state = PairState::Paired;
            tracing::info!(%device_id, "peer accepted pairing");
            let paired = PairedDevice { id: device_id.to_string(), name: device_name, fingerprint, last_seen: None };
            self.config.paired_devices.insert(device_id.to_string(), paired);
            self.config.save_if_configured();
            self.send_to_device(device_id, create_request_packet());
            self.greet(device_id);
        } else if pair.timestamp.is_some()
            && !matches!(device.pair_state, PairState::Paired | PairState::RequestedByPeer)
        {
            device.pair_state = PairState::RequestedByPeer;
            if let Some(timestamp) = pair.timestamp {
                self.pairing_timestamps.insert(device_id.to_string(), timestamp);
            }
            tracing::info!(%device_id, "received pairing request");
            let summary = crate::i18n::naming(crate::i18n::Key::PairRequest, &device_name);
            crate::plugins::announce(
                glide_sdk::system::Notification::new("glide-phone", summary)
                    .body(crate::i18n::t(crate::i18n::Key::PairRequestHint))
                    .icon("phone-symbolic"),
            );
        }
        self.refresh_share_input(); // pairing or unpairing changes who may take the cursor
        self.notify.notify_waiters();
    }

    fn handle_explicit_pair_packet(&mut self, device_id: &str, packet: &NetworkPacket) {
        let Ok(pair) = PairBody::from_packet(packet) else { return };
        if !pair.pair {
            if self.explicit_pairings.contains_key(device_id)
                && self.pairing_ids.get(device_id).copied() != pair.pair_id
            {
                tracing::warn!(%device_id, "ignored rejection for a different pairing attempt");
                return;
            }
            tracing::info!(%device_id, "peer rejected or cancelled pairing");
            self.explicit_pairings.remove(device_id);
            self.pairing_timestamps.remove(device_id);
            self.pairing_ids.remove(device_id);
            if let Some(device) = self.devices.get_mut(device_id) {
                device.pair_state = PairState::Unpaired;
                device.notifications.clear();
                device.seen_notifications.clear();
            }
            self.config.paired_devices.remove(device_id);
            self.config.save_if_configured();
            self.refresh_share_input();
            self.notify.notify_waiters();
            return;
        }
        if let Some(timestamp) = pair.timestamp {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs() as i64);
            if now.is_none_or(|now| now.abs_diff(timestamp) > 1_800)
                || pair.pair_id.is_none_or(|id| id > i64::MAX as u64)
                || self.explicit_pairings.contains_key(device_id)
                || self.is_paired(device_id)
                || self
                    .peer_certificates
                    .get(device_id)
                    .and_then(|cert| crate::protocol::pair::verification_code(&self.cert.cert_der, cert, timestamp))
                    .is_none()
            {
                tracing::warn!(%device_id, "ignored invalid or conflicting pairing request");
                return;
            }
            self.pairing_timestamps.insert(device_id.to_string(), timestamp);
            self.pairing_ids.insert(device_id.to_string(), pair.pair_id.unwrap());
            self.explicit_pairings.insert(device_id.to_string(), (false, false, Instant::now()));
            if let Some(device) = self.devices.get_mut(device_id) {
                device.pair_state = PairState::RequestedByPeer;
            }
            tracing::info!(%device_id, "received pairing request; waiting for both confirmations");
        } else if pair.pair_id.is_some()
            && self.pairing_ids.get(device_id).copied() == pair.pair_id
            && let Some((local, remote, started)) = self.explicit_pairings.get_mut(device_id)
        {
            if started.elapsed() >= PAIRING_TIMEOUT {
                self.expire_pairings();
                return;
            }
            *remote = true;
            tracing::info!(%device_id, "peer confirmed pairing");
            if *local && let Err(err) = self.finish_explicit_pair(device_id) {
                tracing::error!(%device_id, %err, "could not save pairing");
            }
        }
        self.notify.notify_waiters();
    }

    fn finish_explicit_pair(&mut self, device_id: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let device = self.devices.get(device_id).ok_or("device not found")?;
        let fingerprint =
            device.peer_fingerprint.clone().filter(|fp| !fp.is_empty()).ok_or("missing peer certificate")?;
        self.config.paired_devices.insert(
            device_id.to_string(),
            PairedDevice { id: device_id.to_string(), name: device.name.clone(), fingerprint, last_seen: None },
        );
        if let Some(path) = &self.config.config_path
            && let Err(err) = self.config.save(path)
        {
            self.config.paired_devices.remove(device_id);
            if let Some(device) = self.devices.get_mut(device_id) {
                device.pair_state = PairState::Unpaired;
            }
            self.explicit_pairings.remove(device_id);
            self.pairing_timestamps.remove(device_id);
            let pair_id = self.pairing_ids.remove(device_id);
            if let Ok(packet) = (PairBody { pair: false, timestamp: None, pair_id }).to_packet() {
                self.send_to_device(device_id, packet);
            }
            self.notify.notify_waiters();
            return Err(Box::new(err));
        }
        self.devices.get_mut(device_id).ok_or("device not found")?.pair_state = PairState::Paired;
        self.explicit_pairings.remove(device_id);
        self.pairing_timestamps.remove(device_id);
        self.pairing_ids.remove(device_id);
        self.send_to_device(device_id, create_request_packet());
        self.greet(device_id);
        tracing::info!(%device_id, "pairing completed after both confirmations");
        Ok(())
    }

    pub fn expire_pairings(&mut self) {
        let expired: Vec<String> = self
            .explicit_pairings
            .iter()
            .filter(|(_, (_, _, started))| started.elapsed() >= PAIRING_TIMEOUT)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            tracing::info!(device_id = %id, "pairing timed out");
            let _ = self.reject_pair(&id);
        }
    }
}
