use std::collections::HashSet;
use std::net::IpAddr;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::WeakUnboundedSender;

use super::{MAX_KNOWN_DEVICES, PacketSender, PhoneDeviceState, PhoneManager, now_secs, presentable, usable_id};
use crate::plugins::{
    battery, clipboard, contacts, mousepad, mpris, phone_volume, runcommand, sftp, sms, systemvolume, telephony, wol,
};
use crate::protocol::identity::DeviceType;
use crate::protocol::packet::NetworkPacket;
use crate::protocol::pair::PairState;

const CONNECTING_COOLDOWN: Duration = Duration::from_secs(5);

const SEARCH_FOR: Duration = Duration::from_secs(45);

#[derive(Debug, Default)]
pub struct DiscoveryNeeds {
    pub away: HashSet<String>,
    pub addresses: Vec<IpAddr>,
    pub searching: bool,
    pub visible: bool,
    pub expiring: bool,
}

pub(super) fn remember(devices: &mut HashSet<String>, device_id: &str, accepts: bool) {
    if accepts {
        devices.insert(device_id.to_string());
    } else {
        devices.remove(device_id);
    }
}

impl PhoneManager {
    #[must_use]
    pub fn is_connected(&self, device_id: &str) -> bool {
        self.senders.contains_key(device_id)
    }

    #[must_use]
    pub fn has_any_connection(&self) -> bool {
        !self.senders.is_empty()
    }

    #[must_use]
    pub fn has_paired_connection(&self) -> bool {
        self.senders.keys().any(|id| self.is_paired(id))
    }

    #[must_use]
    pub fn has_known_phone(&self) -> bool {
        self.has_any_connection() || self.devices.values().any(|device| device.pair_state == PairState::Paired)
    }

    pub fn search(&mut self) {
        let started = !self.is_searching();
        self.search_until = Some(Instant::now() + SEARCH_FOR);
        if started {
            self.notify.notify_waiters();
        }
    }

    fn is_searching(&self) -> bool {
        self.search_until.is_some_and(|until| Instant::now() < until)
    }

    #[must_use]
    pub fn discovery_needs(&self) -> DiscoveryNeeds {
        let away: HashSet<String> =
            self.devices.keys().filter(|id| self.is_paired(id) && !self.is_connected(id)).cloned().collect();
        let searching = self.is_searching();
        DiscoveryNeeds {
            addresses: self.away_paired_addresses(),
            searching,
            visible: searching || !away.is_empty() || !self.has_paired_connection(),
            expiring: !self.explicit_pairings.is_empty()
                || self.devices.keys().any(|id| !self.is_paired(id) && !self.is_connected(id)),
            away,
        }
    }

    #[must_use]
    pub fn is_connecting(&self, device_id: &str) -> bool {
        self.connecting.get(device_id).is_some_and(|since| since.elapsed() < CONNECTING_COOLDOWN)
    }

    pub fn answers_announcement(&mut self, device_id: &str, glide: bool) -> bool {
        if self.is_connecting(device_id) || (self.is_connected(device_id) && !glide) {
            return false;
        }
        if self.is_connected(device_id) {
            self.mark_connecting(device_id);
        }
        true
    }

    pub fn mark_connecting(&mut self, device_id: &str) {
        self.connecting.insert(device_id.to_string(), Instant::now());
    }

    pub fn clear_connecting(&mut self, device_id: &str) {
        self.connecting.remove(device_id);
    }

    pub fn register_discovered(&mut self, id: String, name: &str, device_type: DeviceType) -> bool {
        if !usable_id(&id) {
            return false;
        }
        let name = presentable(name);
        let paired_fp = self.config.paired_devices.get(&id).map(|p| p.fingerprint.clone());
        let is_paired = paired_fp.is_some();
        if !is_paired && !self.devices.contains_key(&id) && self.devices.len() >= MAX_KNOWN_DEVICES {
            return false;
        }
        self.last_discovered.insert(id.clone(), Instant::now());
        let pair_state = if is_paired { PairState::Paired } else { PairState::Unpaired };

        let new = !self.devices.contains_key(&id);
        let entry = self.devices.entry(id.clone()).or_insert_with(|| {
            PhoneDeviceState::new(id, name.clone(), device_type, pair_state, paired_fp.filter(|s| !s.is_empty()))
        });
        let changed = new
            || entry.name != name
            || entry.device_type != device_type
            || (is_paired && entry.pair_state != PairState::Paired);
        entry.name = name;
        entry.device_type = device_type;
        if is_paired {
            entry.pair_state = PairState::Paired;
        }
        if changed {
            self.notify.notify_waiters();
        }
        true
    }

    pub fn expire_discovered(&mut self, max_age: Duration) {
        let expired: Vec<String> = self
            .devices
            .keys()
            .filter(|id| {
                !self.is_connected(id)
                    && !self.is_paired(id)
                    && self.last_discovered.get(*id).is_none_or(|seen| seen.elapsed() >= max_age)
            })
            .cloned()
            .collect();
        for id in &expired {
            self.last_discovered.remove(id);
            self.connecting.remove(id);
            self.pairing_timestamps.remove(id);
            self.pairing_ids.remove(id);
            self.explicit_pairings.remove(id);
            self.last_addresses.remove(id);
            self.activity.glide.remove(id);
            self.action_receivers.remove(id);
            self.image_clipboard_peers.remove(id);
            self.volume_receivers.remove(id);
            self.dial_receivers.remove(id);
            self.sms_receivers.remove(id);
            self.share_input.receivers.remove(id);
            self.devices.remove(id);
            tracing::info!(device_id = %id, "expired offline discovery entry");
        }
        if !expired.is_empty() {
            self.notify.notify_waiters();
        }
    }

    pub fn register_connection(&mut self, device_id: String, sender: PacketSender, peer_fingerprint: Option<String>) {
        self.connecting.remove(&device_id);
        self.refused_links.remove(&device_id);
        let mut pairing_reset = false;
        if let Some(dev) = self.devices.get_mut(&device_id) {
            dev.connected = true;
            if let Some(fp) = peer_fingerprint.filter(|s| !s.is_empty()) {
                let swapped = dev.peer_fingerprint.as_deref().is_some_and(|known| known != fp);
                if swapped && matches!(dev.pair_state, PairState::RequestedByLocal | PairState::RequestedByPeer) {
                    tracing::warn!(%device_id, "the phone's certificate changed while pairing; pairing starts over");
                    dev.pair_state = PairState::Unpaired;
                    pairing_reset = true;
                }
                dev.peer_fingerprint = Some(fp);
            }
        }
        if pairing_reset {
            self.pairing_timestamps.remove(&device_id);
            self.pairing_ids.remove(&device_id);
            self.explicit_pairings.remove(&device_id);
        }
        if self.is_paired(&device_id) {
            for packet in self.greeting() {
                let _ = sender.send(packet);
            }
            Self::greet_async(sender.clone());
        }
        self.senders.insert(device_id, sender);
        self.notify.notify_waiters();
    }

    pub fn set_peer_certificate(&mut self, device_id: &str, certificate: Vec<u8>) {
        self.peer_certificates.insert(device_id.to_string(), certificate);
    }

    pub fn remember_address(&mut self, device_id: &str, ip: IpAddr) {
        // ::ffff:a.b.c.d from a dual-stack socket is the plain IPv4 address.
        if self.last_addresses.insert(device_id.to_string(), ip.to_canonical()) != Some(ip.to_canonical()) {
            self.notify.notify_waiters();
        }
    }

    /// Last addresses of paired phones that are not connected now.
    #[must_use]
    pub fn away_paired_addresses(&self) -> Vec<IpAddr> {
        self.last_addresses
            .iter()
            .filter(|(id, _)| self.is_paired(id) && !self.is_connected(id))
            .map(|(_, ip)| *ip)
            .collect()
    }

    /// Remembers whether a phone runs Glide Phone (its identity carries the Glide marker).
    pub fn remember_app(&mut self, device_id: &str, glide: bool) {
        self.activity.glide.insert(device_id.to_string(), glide);
    }

    /// Remembers whether a phone runs actions for this computer (its identity says so).
    pub fn remember_action_receiver(&mut self, device_id: &str, accepts: bool) {
        remember(&mut self.action_receivers, device_id, accepts);
    }

    /// Remembers whether a phone shares clipboard images (its identity says so).
    pub fn remember_image_clipboard_peer(&mut self, device_id: &str, accepts: bool) {
        remember(&mut self.image_clipboard_peers, device_id, accepts);
    }

    /// Remembers whether this computer may set a phone's volumes (its identity says so).
    pub fn remember_volume_receiver(&mut self, device_id: &str, accepts: bool) {
        remember(&mut self.volume_receivers, device_id, accepts);
    }

    /// Remembers what a phone does with numbers for this computer. Glide Phone repeats its
    /// identity when a switch or a permission changes that.
    pub fn remember_call_features(&mut self, device_id: &str, incoming: &[String]) {
        let accepts = |kind: &str| incoming.iter().any(|c| c == kind);
        remember(&mut self.dial_receivers, device_id, accepts(telephony::PACKET_TYPE_GLIDE_DIAL));
        remember(&mut self.sms_receivers, device_id, accepts(sms::PACKET_TYPE_SMS_REQUEST));
        self.notify.notify_waiters();
    }

    #[must_use]
    pub fn presents(&self, device_id: &str, fingerprint: Option<&str>) -> bool {
        let known = self.devices.get(device_id).and_then(|device| device.peer_fingerprint.as_deref());
        known.is_some() && known == fingerprint
    }

    #[must_use]
    pub fn owns_connection(&self, device_id: &str, sender: &WeakUnboundedSender<NetworkPacket>) -> bool {
        sender
            .upgrade()
            .is_some_and(|sender| self.senders.get(device_id).is_some_and(|current| current.same_channel(&sender)))
    }

    pub fn unregister_connection(&mut self, device_id: &str, sender: &WeakUnboundedSender<NetworkPacket>) {
        if !self.owns_connection(device_id, sender) {
            return;
        }
        self.senders.remove(device_id);
        self.peer_certificates.remove(device_id);
        self.pairing_timestamps.remove(device_id);
        self.pairing_ids.remove(device_id);
        self.explicit_pairings.remove(device_id);
        self.explicit_pairing_peers.remove(device_id);
        self.outdated_glide_peers.remove(device_id);
        self.connecting.remove(device_id);
        self.phone_media.remove(device_id);
        self.phone_volumes.remove(device_id);
        self.phone_actions.remove(device_id);
        if self.share_input.target.as_deref() == Some(device_id) {
            self.end_share_input(); // a phone that went away can't give the cursor back
        }
        self.refresh_share_input();
        // A drag or pen stroke the phone was in the middle of would otherwise never end.
        if let Some(input) = &self.input {
            input.send(vec![crate::input::Action::Release(crate::input::BTN_LEFT)]);
        }
        if let Some(digitizer) = &self.digitizer {
            digitizer.session(crate::plugins::digitizer::Session::End);
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            let id = device_id.to_string();
            tokio::spawn(async move { tokio::join!(sftp::unmount(&id), telephony::link_lost(&id)) });
        }
        self.presenter_events.retain(|(id, _)| id != device_id);
        self.activity.calls.remove(device_id);
        if let Some(paired) = self.config.paired_devices.get_mut(device_id) {
            paired.last_seen = Some(now_secs());
            self.config.save_if_configured();
        }
        if let Some(dev) = self.devices.get_mut(device_id) {
            dev.connected = false;
            dev.signals.clear();
            if matches!(dev.pair_state, PairState::RequestedByPeer | PairState::RequestedByLocal) {
                tracing::info!(%device_id, "pairing cancelled because the connection closed");
                dev.pair_state = PairState::Unpaired;
            }
        }
        self.notify.notify_waiters();
    }

    #[must_use]
    pub fn sender_for(&self, device_id: &str) -> Option<PacketSender> {
        self.is_paired(device_id).then(|| self.senders.get(device_id).cloned()).flatten()
    }

    pub fn send_to_device(&self, device_id: &str, packet: NetworkPacket) {
        if let Some(sender) = self.senders.get(device_id) {
            let _ = sender.send(packet);
        }
    }

    /// Sends `packet` to every connected, paired phone.
    pub fn broadcast(&self, packet: &NetworkPacket) {
        for (id, sender) in &self.senders {
            if self.is_paired(id) {
                let _ = sender.send(packet.clone());
            }
        }
    }

    /// What our plugins send when a paired phone connects (their `onCreate` in KDE Connect).
    fn greeting(&self) -> Vec<NetworkPacket> {
        let mut packets = vec![
            self.commands.list_packet(),
            mousepad::keyboard_state_packet(self.remote_input),
            contacts::request_uids_packet(),
            wol::packet(&wol::local_macs()),
            // The phone pushes new text messages only once it was asked for them.
            sms::request_conversations_packet(),
        ];
        // Only paired phones are greeted, so the battery never reaches a stranger.
        packets.extend(battery::local_battery_packet());
        if let Some((content, timestamp)) = &self.clipboard
            && *timestamp > 0
        {
            packets.push(clipboard::create_connect_packet(content, *timestamp));
        }
        packets
    }

    pub fn greet(&self, device_id: &str) {
        for packet in self.greeting() {
            self.send_to_device(device_id, packet);
        }
        if self.volume_receivers.contains(device_id) {
            self.send_to_device(device_id, phone_volume::request_packet());
        }
        if self.action_receivers.contains(device_id) {
            self.send_to_device(device_id, runcommand::phone_list_request());
        }
        if let Some(sender) = self.senders.get(device_id) {
            Self::greet_async(sender.clone());
        }
    }

    /// The part of the greeting that needs the session bus (the player list).
    fn greet_async(sender: PacketSender) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        tokio::spawn(async move {
            if let Some(conn) = mpris::session().await {
                let names = mpris::refresh(&conn).await;
                let _ = sender.send(mpris::list_packet(&names));
            }
            let sinks = systemvolume::sinks().await;
            if !sinks.is_empty() {
                let _ = sender.send(systemvolume::sink_list_packet(&sinks));
            }
        });
    }
}
