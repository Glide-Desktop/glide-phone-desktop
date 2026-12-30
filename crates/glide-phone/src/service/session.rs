use std::net::SocketAddr;

use super::{HANDSHAKE_TIMEOUT, PhoneService};
use crate::crypto::cert::compute_fingerprint;
use crate::link::framed::{GLIDE_PHONE_MAX_BYTES, PacketStream};
use crate::plugins::notifications::create_request_packet;
use crate::protocol::identity::IdentityBody;
use crate::protocol::packet::{
    NetworkPacket, PACKET_TYPE_IDENTITY, PACKET_TYPE_NOTIFICATION, PACKET_TYPE_SHARE_REQUEST,
};
use crate::protocol::pair::PairState;

const PROBE: tokio::time::Duration = tokio::time::Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Heartbeats {
    pub(super) every: tokio::time::Duration,
    pub(super) silence: tokio::time::Duration,
}

pub(super) const fn heartbeats(glide_protocol: Option<u32>) -> Option<Heartbeats> {
    let (every, silence) = match glide_protocol {
        None | Some(0 | 1) => return None,
        Some(2) => (10, 30),
        Some(_) => (60, 150),
    };
    Some(Heartbeats {
        every: tokio::time::Duration::from_secs(every),
        silence: tokio::time::Duration::from_secs(silence),
    })
}

pub(super) async fn send_heartbeat<S>(
    stream: &mut PacketStream<S>, last_received: tokio::time::Instant, silence: tokio::time::Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    if last_received.elapsed() >= silence {
        return Err("phone heartbeat timed out".into());
    }
    let packet = NetworkPacket::new(crate::protocol::packet::PACKET_TYPE_HEARTBEAT, serde_json::json!({}));
    stream.send_packet(&packet).await
}

struct Peer {
    addr: SocketAddr,
    id: String,
    name: String,
    fingerprint: Option<String>,
}

/// The kinds [`PhoneService::receive_payload`] fetches something for.
fn may_have_payload(packet: &NetworkPacket) -> bool {
    matches!(
        packet.packet_type.as_str(),
        PACKET_TYPE_NOTIFICATION
            | PACKET_TYPE_SHARE_REQUEST
            | crate::plugins::remote_media::PACKET_TYPE_MPRIS
            | crate::plugins::clipboard::PACKET_TYPE_CLIPBOARD_IMAGE
    )
}

impl PhoneService {
    pub(super) async fn admit(
        &self, identity: &IdentityBody, sender: crate::state::PacketSender, certificate: Vec<u8>,
    ) -> Option<(bool, String)> {
        let fingerprint = compute_fingerprint(&certificate);
        let mut mgr = self.manager.lock().await;
        // TLS pinned what was known when the handshake began; the phone may have been paired since.
        let pinned = mgr.config.paired_devices.get(&identity.device_id).map(|paired| paired.fingerprint.as_str());
        if pinned.is_some_and(|pinned| !pinned.is_empty() && pinned != fingerprint) {
            return None;
        }
        if !mgr.register_discovered(identity.device_id.clone(), &identity.device_name, identity.device_type) {
            return None;
        }
        mgr.register_connection(identity.device_id.clone(), sender, Some(fingerprint));
        mgr.set_peer_certificate(&identity.device_id, certificate);
        mgr.set_explicit_pairing(&identity.device_id, identity.glide_protocol.is_some_and(|version| version >= 2));
        mgr.set_outdated_glide_peer(&identity.device_id, identity.glide_protocol == Some(1));
        mgr.remember_app(&identity.device_id, identity.glide_protocol.is_some());
        let takes_cursor =
            identity.incoming_capabilities.iter().any(|c| c == crate::edge::PACKET_TYPE_SHAREINPUTDEVICES_REQUEST);
        mgr.remember_input_receiver(&identity.device_id, takes_cursor);
        let takes_volume = identity
            .incoming_capabilities
            .iter()
            .any(|c| c == crate::plugins::systemvolume::PACKET_TYPE_SYSTEMVOLUME_REQUEST);
        mgr.remember_volume_receiver(&identity.device_id, takes_volume);
        let runs_actions = identity
            .incoming_capabilities
            .iter()
            .any(|c| c == crate::plugins::runcommand::PACKET_TYPE_RUNCOMMAND_REQUEST);
        mgr.remember_action_receiver(&identity.device_id, runs_actions);
        let shares_images =
            identity.incoming_capabilities.iter().any(|c| c == crate::plugins::clipboard::PACKET_TYPE_CLIPBOARD_IMAGE);
        mgr.remember_image_clipboard_peer(&identity.device_id, shares_images);
        mgr.remember_call_features(&identity.device_id, &identity.incoming_capabilities);
        mgr.send_pending_pair_request(&identity.device_id);
        let device = mgr.devices.get(&identity.device_id)?;
        Some((device.pair_state == PairState::Paired, device.name.clone()))
    }

    #[expect(clippy::too_many_lines, reason = "the session loop keeps ownership checks and cleanup together")]
    pub(super) async fn handle_connection_stream<S>(
        &self, stream: S, peer_addr: SocketAddr, peer_cert: Option<Vec<u8>>, expected_id: &str, expected_version: i32,
        handshake: Option<tokio::sync::SemaphorePermit<'static>>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let mut packet_stream = PacketStream::new(stream);

        let (device_id, device_name) = {
            let mgr = self.manager.lock().await;
            (mgr.config.device_id.clone(), mgr.config.device_name.clone())
        };
        let my_identity = self.local_identity(device_id, device_name);
        packet_stream.send_packet(&my_identity.to_packet()?).await?;

        let Some(initial_packet) = tokio::time::timeout(HANDSHAKE_TIMEOUT, packet_stream.next_packet()).await?? else {
            return Err("EOF before secure identity".into());
        };
        if initial_packet.packet_type != PACKET_TYPE_IDENTITY {
            return Err("expected secure identity packet".into());
        }
        let peer_identity = IdentityBody::from_packet(&initial_packet)?;
        if peer_identity.device_id != expected_id || peer_identity.protocol_version != expected_version {
            return Err("secure identity does not match discovery identity".into());
        }
        let peer_cert = peer_cert.ok_or("peer did not provide a certificate")?;
        let peer_fp = Some(compute_fingerprint(&peer_cert));

        let peer_id = peer_identity.device_id.clone();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let own_sender = tx.downgrade();

        let Some((is_paired, peer_name)) = self.admit(&peer_identity, tx, peer_cert.clone()).await else {
            return Err("the device is not admitted: too many unpaired devices, an unusable id or a certificate that is not the paired one".into());
        };
        drop(handshake);
        tracing::info!(%peer_addr, %peer_id, "phone session established");
        self.manager.lock().await.remember_address(&peer_id, peer_addr.ip());

        if is_paired {
            let _ = packet_stream.send_packet(&create_request_packet()).await;
        }

        if peer_identity.glide_protocol.is_some() {
            packet_stream.limit_sent(GLIDE_PHONE_MAX_BYTES);
        }
        let (with_payload, queue) = tokio::sync::mpsc::channel(64);
        tokio::spawn(self.clone_service().handle_with_payloads(
            queue,
            Peer { addr: peer_addr, id: peer_id.clone(), name: peer_name, fingerprint: peer_fp.clone() },
            own_sender.clone(),
        ));

        let heartbeats = heartbeats(peer_identity.glide_protocol);
        let Heartbeats { every, silence } = heartbeats.unwrap_or(Heartbeats { every: PROBE, silence: PROBE });
        let mut heartbeat = tokio::time::interval(every);
        let mut network = self.manager.lock().await.network.subscribe();
        let mut last_received = tokio::time::Instant::now();
        loop {
            tokio::select! {
                _ = heartbeat.tick(), if heartbeats.is_some() => {
                    if self.is_paired(&peer_id).await
                        && let Err(err) = send_heartbeat(&mut packet_stream, last_received, silence).await
                    {
                        tracing::warn!(%peer_id, %err, "phone heartbeat failed");
                        break;
                    }
                }
                Ok(()) = network.changed(), if heartbeats.is_some() => {
                    last_received = tokio::time::Instant::now() - silence.saturating_sub(PROBE);
                    heartbeat.reset_after(PROBE);
                    if self.is_paired(&peer_id).await
                        && send_heartbeat(&mut packet_stream, last_received, silence).await.is_err()
                    {
                        break;
                    }
                }
                out = rx.recv() => {
                    match out {
                        Some(packet) => {
                            if let Err(err) = packet_stream.send_packet(&packet).await {
                                tracing::warn!(%peer_addr, %err, "phone packet send failed");
                                break;
                            }
                        }
                        None => break,
                    }
                }
                pkt = packet_stream.next_packet() => {
                    match pkt {
                        Ok(Some(packet)) => {
                            if !self.manager.lock().await.owns_connection(&peer_id, &own_sender) {
                                tracing::info!(%peer_id, "closing replaced phone session");
                                break;
                            }
                            last_received = tokio::time::Instant::now();
                            if may_have_payload(&packet) {
                                let _ = with_payload.send(packet).await;
                                continue;
                            }
                            let response = {
                                let mut mgr = self.manager.lock().await;
                                if !mgr.owns_connection(&peer_id, &own_sender) || !mgr.presents(&peer_id, peer_fp.as_deref()) {
                                    tracing::warn!(%peer_addr, %peer_id, "ignoring a packet from a replaced session");
                                    break;
                                }
                                mgr.handle_packet_with_payload(&peer_id, &packet, None)
                            };
                            let response = match response {
                                Ok(response) => response,
                                Err(err) => {
                                    tracing::warn!(%peer_addr, %err, "phone packet handling failed");
                                    break;
                                }
                            };
                            if let Some(resp) = response && packet_stream.send_packet(&resp).await.is_err() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            tracing::warn!(%peer_addr, %err, "phone packet receive failed");
                            break;
                        }
                    }
                }
            }
        }

        {
            let mut mgr = self.manager.lock().await;
            mgr.unregister_connection(&peer_id, &own_sender);
        }

        tracing::info!(%peer_addr, %peer_id, "phone session ended");
        Ok(())
    }

    /// Fetches payloads beside the session, so a slow one holds up neither input nor heartbeats.
    /// One at a time and in order: a notification must not land after its own cancellation.
    async fn handle_with_payloads(
        self, mut queue: tokio::sync::mpsc::Receiver<NetworkPacket>, peer: Peer,
        sender: tokio::sync::mpsc::WeakUnboundedSender<NetworkPacket>,
    ) {
        while let Some(packet) = queue.recv().await {
            let payload = if self.is_paired(&peer.id).await {
                self.receive_payload(peer.addr, &peer.id, &peer.name, &packet).await
            } else {
                None
            };
            let mut mgr = self.manager.lock().await;
            if !mgr.owns_connection(&peer.id, &sender) || !mgr.presents(&peer.id, peer.fingerprint.as_deref()) {
                return;
            }
            match mgr.handle_packet_with_payload(&peer.id, &packet, payload.as_deref()) {
                Ok(Some(response)) => mgr.send_to_device(&peer.id, response),
                Ok(None) => {}
                Err(err) => tracing::warn!(peer_id = %peer.id, %err, "phone packet handling failed"),
            }
        }
    }

    async fn is_paired(&self, peer_id: &str) -> bool {
        self.manager.lock().await.devices.get(peer_id).is_some_and(|device| device.pair_state == PairState::Paired)
    }
}
