use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::PhoneManager;
use crate::payload::{self, PayloadListener};
use crate::plugins::clipboard::create_clipboard_packet;
use crate::plugins::find_device::create_ring_packet;
use crate::plugins::notifications::{create_action_packet, create_dismiss_packet, create_reply_packet};
use crate::plugins::phone_volume::{self, PhoneSink};
use crate::plugins::share::{self, create_share_text_packet, create_share_url_packet};
use crate::plugins::{mousepad, remote_media, runcommand, sftp, sms, telephony};
use crate::protocol::packet::{NetworkPacket, PACKET_TYPE_PING};

impl PhoneManager {
    pub fn dismiss_notification(&mut self, device_id: &str, notif_id: &str) -> Option<NetworkPacket> {
        let device = self.devices.get_mut(device_id)?;
        device.notifications.remove(notif_id)?;
        let packet = create_dismiss_packet(notif_id);
        self.send_to_device(device_id, packet.clone());
        self.notify.notify_waiters();
        Some(packet)
    }

    pub fn clear_notifications(&mut self, device_id: &str) -> usize {
        let ids: Vec<String> = if let Some(device) = self.devices.get_mut(device_id) {
            device.notifications.drain().map(|(id, _)| id).collect()
        } else {
            return 0;
        };
        let count = ids.len();
        for id in ids {
            let packet = create_dismiss_packet(&id);
            self.send_to_device(device_id, packet);
        }
        if count > 0 {
            self.notify.notify_waiters();
        }
        count
    }

    #[must_use]
    pub fn reply_notification(&self, device_id: &str, reply_id: &str, message: &str) -> NetworkPacket {
        let packet = create_reply_packet(reply_id, message);
        if self.is_paired(device_id) {
            self.send_to_device(device_id, packet.clone());
        }
        packet
    }

    /// Replies to one of the phone's notifications by its id; false when it takes no reply,
    /// the text is empty, or the phone is not paired and connected.
    #[must_use]
    pub fn reply_to_notification(&self, device_id: &str, notification_id: &str, text: &str) -> bool {
        let reply_id = self
            .devices
            .get(device_id)
            .and_then(|device| device.notifications.get(notification_id))
            .and_then(|notification| notification.request_reply_id.clone());
        let Some(reply_id) = reply_id.filter(|_| !text.trim().is_empty() && self.reachable(device_id).is_ok()) else {
            return false;
        };
        let _ = self.reply_notification(device_id, &reply_id, text);
        true
    }

    #[must_use]
    pub fn trigger_notification_action(&self, device_id: &str, key: &str, action: &str) -> NetworkPacket {
        let packet = create_action_packet(key, action);
        if self.is_paired(device_id) {
            self.send_to_device(device_id, packet.clone());
        }
        packet
    }

    pub fn ring_phone(&self, device_id: &str) -> Result<NetworkPacket, Box<dyn std::error::Error + Send + Sync>> {
        if !self.devices.contains_key(device_id) {
            return Err(format!("unknown device {device_id}").into());
        }
        if !self.is_paired(device_id) {
            return Err(format!("device is not paired: {device_id}").into());
        }
        let packet = create_ring_packet();
        self.send_to_device(device_id, packet.clone());
        self.notify.notify_waiters();
        Ok(packet)
    }

    pub fn ping(&self, device_id: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        self.send_to_device(device_id, NetworkPacket::new(PACKET_TYPE_PING, json!({})));
        Ok(())
    }

    /// Asks the phone to silence its ringing call; false if it is not reachable.
    #[must_use]
    pub fn mute_call(&self, device_id: &str) -> bool {
        if self.reachable(device_id).is_err() {
            return false;
        }
        self.send_to_device(device_id, telephony::mute_packet());
        true
    }

    #[must_use]
    pub fn can_dial(&self, device_id: &str) -> bool {
        self.reachable(device_id).is_ok() && self.dial_receivers.contains(device_id)
    }

    #[must_use]
    pub fn can_sms(&self, device_id: &str) -> bool {
        self.reachable(device_id).is_ok() && self.sms_receivers.contains(device_id)
    }

    /// Asks the phone to call a number; false if it can't or this is no number.
    #[must_use]
    pub fn dial(&self, device_id: &str, number: &str) -> bool {
        let asked = self.can_dial(device_id) && telephony::is_number(number);
        if asked {
            self.send_to_device(device_id, telephony::dial_packet(number));
        }
        asked
    }

    /// Leaves a new message to a number for the window to start; false if the phone can't send it.
    #[must_use]
    pub fn request_compose_sms(&mut self, device_id: &str, number: &str) -> bool {
        let asked = self.can_sms(device_id) && telephony::is_number(number);
        if asked {
            self.compose_requested = Some((device_id.to_string(), number.to_string()));
            self.notify.notify_waiters();
        }
        asked
    }

    /// Asks the phone for its files (they open once it answers).
    pub fn browse_phone(&mut self, device_id: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        self.browse_requested.insert(device_id.to_string(), Instant::now());
        self.send_to_device(device_id, sftp::start_browsing_packet());
        Ok(())
    }

    /// Drives the phone's pointer or keyboard (`kdeconnect.mousepad.request` to the phone).
    pub fn control_phone_input(
        &self, device_id: &str, body: Value,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        if !body.is_object() {
            return Err("not a request".into());
        }
        self.send_to_device(device_id, NetworkPacket::new(mousepad::PACKET_TYPE_MOUSEPAD_REQUEST, body));
        Ok(())
    }

    /// Controls one of a phone's players (`action`, `setVolume`, `SetPosition`, ...).
    #[must_use]
    pub fn control_phone_media(&self, device_id: &str, player: &str, mut body: Value) -> bool {
        if !self.is_paired(device_id) || !self.is_connected(device_id) {
            return false;
        }
        if let Value::Object(map) = &mut body {
            map.insert("player".into(), json!(player));
        }
        self.send_to_device(device_id, remote_media::request(body));
        true
    }

    /// Runs one of the phone's actions (lock, torch, ...).
    pub fn run_phone_action(&self, device_id: &str, key: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        if !self.phone_actions.get(device_id).is_some_and(|actions| actions.iter().any(|a| a.key == key)) {
            return Err("the phone has no such action".into());
        }
        self.send_to_device(device_id, runcommand::phone_run_request(key));
        Ok(())
    }

    fn phone_sink(&mut self, device_id: &str, name: &str) -> Result<&mut PhoneSink, &'static str> {
        self.phone_volumes
            .get_mut(device_id)
            .and_then(|sinks| sinks.iter_mut().find(|s| s.name == name))
            .ok_or("the phone has no such volume")
    }

    /// Sets one of the phone's volumes (0..=its maximum).
    pub fn set_phone_volume(
        &mut self, device_id: &str, name: &str, volume: i64,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        let sink = self.phone_sink(device_id, name)?;
        sink.volume = volume.clamp(0, sink.max_volume);
        let packet = phone_volume::volume_packet(name, sink.volume);
        self.send_to_device(device_id, packet);
        Ok(())
    }

    pub fn set_phone_muted(
        &mut self, device_id: &str, name: &str, muted: bool,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        let sink = self.phone_sink(device_id, name)?;
        sink.muted = muted;
        self.send_to_device(device_id, phone_volume::mute_packet(name, muted));
        Ok(())
    }

    /// Asks the phone for its conversations (when the window shows messages).
    pub fn request_sms_conversations(&self, device_id: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        self.send_to_device(device_id, sms::request_conversations_packet());
        Ok(())
    }

    /// Asks the phone for a thread's history.
    pub fn request_sms_thread(
        &self, device_id: &str, thread: i64,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        self.send_to_device(device_id, sms::request_thread_packet(thread, 100));
        Ok(())
    }

    /// Sends a text message through the phone.
    pub fn send_sms(
        &self, device_id: &str, addresses: &[String], text: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        if addresses.is_empty() || text.trim().is_empty() {
            return Err("nothing to send".into());
        }
        let sub_id = self
            .sms
            .get(device_id)
            .and_then(|inbox| inbox.threads.values().flatten().find(|m| m.addresses == addresses))
            .map_or(-1, |m| m.sub_id);
        self.send_to_device(device_id, sms::send_packet(addresses, text.trim(), sub_id));
        Ok(())
    }

    pub fn set_clipboard(
        &mut self, device_id: &str, content: &str,
    ) -> Result<NetworkPacket, Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis().min(i64::MAX as u128) as i64;
        let packet = create_clipboard_packet(content, timestamp);
        self.clipboard = Some((content.to_string(), timestamp));
        self.send_to_device(device_id, packet.clone());
        self.notify.notify_waiters();
        Ok(packet)
    }

    pub fn share_text(
        &self, device_id: &str, text: &str,
    ) -> Result<NetworkPacket, Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        let packet = create_share_text_packet(text);
        self.send_to_device(device_id, packet.clone());
        Ok(packet)
    }

    pub fn share_url(
        &self, device_id: &str, url: &str,
    ) -> Result<NetworkPacket, Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        let packet = create_share_url_packet(url);
        self.send_to_device(device_id, packet.clone());
        Ok(packet)
    }

    /// Sends files one after another as payloads (`SharePlugin`'s batch), returning at once.
    pub fn share_files(
        &self, device_id: &str, paths: Vec<PathBuf>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        let files: Vec<(PathBuf, u64)> = paths
            .into_iter()
            .filter_map(|path| {
                std::fs::metadata(&path).ok().filter(std::fs::Metadata::is_file).map(|m| (path, m.len()))
            })
            .collect();
        if files.is_empty() {
            return Err("nothing to send".into());
        }
        let sender = self.senders.get(device_id).cloned().ok_or("device is not connected")?;
        let cert = self.cert.clone();
        let fingerprint = self.devices.get(device_id).and_then(|d| d.peer_fingerprint.clone());
        let device_name = self.devices.get(device_id).map(|d| d.name.clone()).unwrap_or_default();
        let total: u64 = files.iter().map(|(_, size)| size).sum();
        let count = files.len();
        tokio::spawn(async move {
            let mut failed = 0usize;
            for (path, size) in &files {
                let sent = async {
                    let listener = PayloadListener::bind(&cert, fingerprint.clone()).await.ok()?;
                    let file = tokio::fs::File::open(path).await.ok()?;
                    let mut packet = payload::share_file_packet(path, count, total);
                    payload::attach(&mut packet, *size, listener.port());
                    sender.send(packet).ok()?;
                    listener.serve(file, *size, payload::ACCEPT_TIMEOUT).await.then_some(())
                }
                .await;
                if sent.is_none() {
                    failed += 1;
                }
            }
            share::announce_sent(&device_name, count, failed);
        });
        Ok(())
    }
}
