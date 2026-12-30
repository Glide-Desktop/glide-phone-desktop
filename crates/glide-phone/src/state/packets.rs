use std::time::{Duration, SystemTime, UNIX_EPOCH};

use glide_sdk::system::Notification;

use super::{PhoneManager, now_secs};
use crate::i18n::{self, Key};
use crate::input::RemoteInput;
use crate::plugins::battery::handle_battery_packet;
use crate::plugins::clipboard::handle_clipboard_packet;
use crate::plugins::find_device::handle_find_this_device;
use crate::plugins::notifications::{NotificationEvent, handle_notification_packet_with_payload};
use crate::plugins::presenter::{PresenterEvent, handle_presenter_packet};
use crate::plugins::share::handle_share_packet;
use crate::plugins::{
    announce, battery, clipboard, computer_files, connectivity, contacts, digitizer, mousepad, mpris, phone_volume,
    remote_media, runcommand, sftp, share, sms, systemvolume, telephony,
};
use crate::protocol::identity::IdentityBody;
use crate::protocol::packet::{
    NetworkPacket, PACKET_TYPE_BATTERY, PACKET_TYPE_CLIPBOARD, PACKET_TYPE_FINDMYPHONE_REQUEST, PACKET_TYPE_IDENTITY,
    PACKET_TYPE_NOTIFICATION, PACKET_TYPE_PAIR, PACKET_TYPE_PING, PACKET_TYPE_PRESENTER, PACKET_TYPE_SHARE_REQUEST,
};
use crate::protocol::pair::{PairBody, PairState};
use crate::sound::AlarmHandle;

impl PhoneManager {
    pub fn handle_packet(
        &mut self, device_id: &str, packet: &NetworkPacket,
    ) -> Result<Option<NetworkPacket>, Box<dyn std::error::Error + Send + Sync>> {
        self.handle_packet_with_payload(device_id, packet, None)
    }

    pub fn handle_packet_with_payload(
        &mut self, device_id: &str, packet: &NetworkPacket, payload_png: Option<&[u8]>,
    ) -> Result<Option<NetworkPacket>, Box<dyn std::error::Error + Send + Sync>> {
        let Some(device) = self.devices.get(device_id) else {
            return Ok(None);
        };
        let device_name = device.name.clone();

        if device.pair_state != PairState::Paired && packet.packet_type != PACKET_TYPE_PAIR {
            let refuse = device.pair_state == PairState::Unpaired && self.refused_links.insert(device_id.to_string());
            return if refuse { Ok(Some(PairBody::reject().to_packet()?)) } else { Ok(None) };
        }

        match packet.packet_type.as_str() {
            PACKET_TYPE_CLIPBOARD | clipboard::PACKET_TYPE_CLIPBOARD_CONNECT => {
                self.handle_clipboard(device_id, packet);
            }
            clipboard::PACKET_TYPE_CLIPBOARD_IMAGE => self.handle_clipboard_image(device_id, packet, payload_png),
            mousepad::PACKET_TYPE_MOUSEPAD_REQUEST if self.remote_input => self.handle_remote_input(device_id, packet),
            PACKET_TYPE_PRESENTER | mousepad::PACKET_TYPE_MOUSEPAD_REQUEST => self.handle_presenter(device_id, packet),
            PACKET_TYPE_SHARE_REQUEST => {
                if let Ok(share) = handle_share_packet(packet) {
                    share::deliver(&device_name, share);
                }
            }
            remote_media::PACKET_TYPE_MPRIS => self.handle_phone_media(device_id, packet, payload_png),
            sms::PACKET_TYPE_SMS_MESSAGES => self.handle_sms(device_id, packet),
            contacts::PACKET_TYPE_RESPONSE_UIDS | contacts::PACKET_TYPE_RESPONSE_VCARDS => {
                self.handle_contacts(device_id, packet);
            }
            connectivity::PACKET_TYPE_CONNECTIVITY_REPORT => {
                if let Some(device) = self.devices.get_mut(device_id) {
                    device.signals = connectivity::parse(&packet.body);
                    self.notify.notify_waiters();
                }
            }
            sftp::PACKET_TYPE_SFTP => self.handle_sftp(device_id, &device_name, packet),
            telephony::PACKET_TYPE_TELEPHONY => self.handle_call(device_id, &device_name, packet),
            systemvolume::PACKET_TYPE_SYSTEMVOLUME if phone_volume::is_phone_list(packet) => {
                if let Some(sinks) = phone_volume::parse(&packet.body) {
                    self.phone_volumes.insert(device_id.to_string(), sinks);
                    self.notify.notify_waiters();
                }
            }
            systemvolume::PACKET_TYPE_SYSTEMVOLUME_REQUEST => self.handle_volume_request(device_id, packet),
            mpris::PACKET_TYPE_MPRIS_REQUEST => self.handle_media_request(device_id, packet),
            runcommand::PACKET_TYPE_RUNCOMMAND_REQUEST => {
                if self.commands.handle_request(packet, self.senders.get(device_id)) {
                    self.commands_setup_requested = true;
                    self.notify.notify_waiters();
                }
            }
            runcommand::PACKET_TYPE_RUNCOMMAND => {
                if let Some(actions) = runcommand::parse_phone_actions(&packet.body) {
                    self.phone_actions.insert(device_id.to_string(), actions);
                    self.notify.notify_waiters();
                }
            }
            computer_files::PACKET_TYPE_FILES_REQUEST => self.handle_files_request(device_id, &packet.body),
            crate::edge::PACKET_TYPE_SHAREINPUTDEVICES => self.on_input_returned(device_id, &packet.body),
            digitizer::PACKET_TYPE_DIGITIZER_SESSION if self.remote_input => {
                if let Some(session) = digitizer::parse_session(&packet.body) {
                    self.digitizer.get_or_insert_with(digitizer::Digitizer::start).session(session);
                }
            }
            digitizer::PACKET_TYPE_DIGITIZER if self.remote_input => {
                if let Some(digitizer) = &self.digitizer {
                    digitizer.pen(digitizer::parse_event(&packet.body));
                }
            }
            mousepad::PACKET_TYPE_MOUSEPAD_KEYBOARDSTATE => {
                if let Some(device) = self.devices.get_mut(device_id) {
                    device.keyboard_off =
                        !packet.body.get("state").and_then(serde_json::Value::as_bool).unwrap_or(true);
                    self.notify.notify_waiters();
                }
            }
            PACKET_TYPE_IDENTITY => self.handle_identity(device_id, packet),
            PACKET_TYPE_BATTERY => self.handle_battery(device_id, &device_name, packet),
            PACKET_TYPE_NOTIFICATION => self.handle_notification(device_id, &device_name, packet, payload_png),
            PACKET_TYPE_FINDMYPHONE_REQUEST => {
                if let Some(ringing) = self.alarms.remove(device_id).filter(AlarmHandle::is_active) {
                    ringing.stop();
                } else {
                    let alarm = handle_find_this_device(&device_name, self.notify.clone());
                    self.alarms.insert(device_id.to_string(), alarm);
                }
                self.notify.notify_waiters();
            }
            PACKET_TYPE_PING => {
                let message = packet.body.get("message").and_then(serde_json::Value::as_str);
                let summary = i18n::naming(Key::Ping, &device_name);
                announce(
                    Notification::new("glide-phone", summary)
                        .body(message.unwrap_or_else(|| i18n::t(Key::PingBody)))
                        .icon("phone-symbolic"),
                );
            }
            PACKET_TYPE_PAIR => self.handle_pair_packet(device_id, device_name, packet),
            // Including "kdeconnect.share.request.update": later files of a batch only update
            // the totals; each file arrives on its own.
            _ => {}
        }

        Ok(None)
    }

    /// Only what the phone takes now; who it is was settled by the handshake.
    fn handle_identity(&mut self, device_id: &str, packet: &NetworkPacket) {
        if let Ok(identity) = IdentityBody::from_packet(packet) {
            self.remember_call_features(device_id, &identity.incoming_capabilities);
        }
    }

    fn handle_clipboard(&mut self, device_id: &str, packet: &NetworkPacket) {
        if let Ok(clipboard) = handle_clipboard_packet(packet) {
            // On connect an unknown (0) timestamp never wins.
            let connect = packet.packet_type == clipboard::PACKET_TYPE_CLIPBOARD_CONNECT;
            if connect && clipboard.timestamp.unwrap_or(0) <= 0 {
                return;
            }
            let timestamp = clipboard.timestamp.unwrap_or(packet.id);
            // Something copied just now wins whatever the phone's clock says.
            if !connect || self.clipboard.as_ref().is_none_or(|(_, current)| timestamp >= *current) {
                if self.clipboard.as_ref().is_none_or(|(current, _)| *current != clipboard.content) {
                    clipboard::apply(&clipboard.content);
                }
                self.clipboard = Some((clipboard.content, timestamp));
                self.activity.clipboard.insert(device_id.to_string(), (true, now_secs()));
                self.notify.notify_waiters();
            }
        }
    }

    fn handle_clipboard_image(&mut self, device_id: &str, packet: &NetworkPacket, payload: Option<&[u8]>) {
        if self.takes_clipboard_images(device_id)
            && let Some(bytes) = payload
            && let Ok(mime) = clipboard::handle_image_packet(packet, bytes)
            && clipboard::remember_image(bytes)
        {
            self.clipboard = None;
            clipboard::apply_image(mime, bytes.to_vec());
            self.activity.clipboard.insert(device_id.to_string(), (true, now_secs()));
            self.notify.notify_waiters();
        }
    }

    fn handle_remote_input(&mut self, device_id: &str, packet: &NetworkPacket) {
        let plan = self.mousepad.plan(&packet.body);
        let input = self.input.get_or_insert_with(RemoteInput::start);
        input.send(plan.actions);
        if let Some(text) = plan.text {
            let queue = input.clone_queue();
            self.typist.get_or_insert_with(|| mousepad::Typist::start(queue)).type_text(text);
        }
        if let Some(echo) = mousepad::echo(&packet.body) {
            self.send_to_device(device_id, echo);
        }
    }

    fn handle_presenter(&mut self, device_id: &str, packet: &NetworkPacket) {
        if let Some(event) = handle_presenter_packet(packet) {
            if let (PresenterEvent::Move { dx, dy }, Some((id, PresenterEvent::Move { dx: pending_x, dy: pending_y }))) =
                (event, self.presenter_events.back_mut())
                && id == device_id
                && *pending_x * dx >= 0.0
                && *pending_y * dy >= 0.0
            {
                *pending_x = (*pending_x + dx).clamp(-1.0, 1.0);
                *pending_y = (*pending_y + dy).clamp(-1.0, 1.0);
                self.notify.notify_waiters();
                return;
            }
            if self.presenter_events.len() >= 256 {
                if let Some(index) =
                    self.presenter_events.iter().position(|(_, event)| matches!(event, PresenterEvent::Move { .. }))
                {
                    self.presenter_events.remove(index);
                } else {
                    self.presenter_events.pop_front();
                }
            }
            self.presenter_events.push_back((device_id.to_string(), event));
            self.notify.notify_waiters();
        }
    }

    fn handle_battery(&mut self, device_id: &str, device_name: &str, packet: &NetworkPacket) {
        let Some(device) = self.devices.get_mut(device_id) else { return };
        if let Ok(battery_state) = handle_battery_packet(packet)
            && device.battery != Some(battery_state)
        {
            if battery::turned_low(device.battery, battery_state) {
                battery::announce_low(device_name, battery_state.charge);
            }
            if battery::turned_full(device.battery, battery_state) {
                battery::announce_full(device_name);
            }
            device.battery = Some(battery_state);
            self.notify.notify_waiters();
        }
    }

    fn handle_notification(
        &mut self, device_id: &str, device_name: &str, packet: &NetworkPacket, payload: Option<&[u8]>,
    ) {
        let Some(device) = self.devices.get_mut(device_id) else { return };
        if let Ok(Some(event)) = handle_notification_packet_with_payload(
            device_name,
            packet,
            payload,
            &mut device.notifications,
            &mut device.seen_notifications,
        ) {
            match event {
                NotificationEvent::Added(notification) => {
                    device.notifications.insert(notification.id.clone(), notification);
                }
                NotificationEvent::Dismissed(id) => {
                    device.notifications.remove(&id);
                }
            }
            self.notify.notify_waiters();
        }
    }

    fn handle_sftp(&mut self, device_id: &str, device_name: &str, packet: &NetworkPacket) {
        match sftp::parse(&packet.body) {
            // Only the answer to our own request; mount where the phone is connected from,
            // never a host the packet names (KDE Connect may name another interface).
            sftp::Reply::Login(mut login)
                if tokio::runtime::Handle::try_current().is_ok()
                    && self
                        .browse_requested
                        .remove(device_id)
                        .is_some_and(|asked| asked.elapsed() < Duration::from_mins(1)) =>
            {
                if let Some(ip) = self.last_addresses.get(device_id) {
                    login.ip = ip.to_string();
                }
                let (id, name) = (device_id.to_string(), device_name.to_string());
                tokio::spawn(async move { sftp::browse(&id, &name, login).await });
            }
            sftp::Reply::Error(message) => announce(
                Notification::new("glide-phone", i18n::naming(Key::BrowseFailed, device_name))
                    .body(message)
                    .icon("folder-remote-symbolic"),
            ),
            _ => {}
        }
    }

    fn handle_volume_request(&self, device_id: &str, packet: &NetworkPacket) {
        if let Some(sender) = self.senders.get(device_id).cloned()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let body = packet.body.clone();
            tokio::spawn(async move { systemvolume::handle_request(&body, &sender).await });
        }
    }

    fn handle_media_request(&self, device_id: &str, packet: &NetworkPacket) {
        if let Some(sender) = self.senders.get(device_id).cloned()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let sink = mpris::Sink {
                sender,
                cert: self.cert.clone(),
                fingerprint: self.devices.get(device_id).and_then(|d| d.peer_fingerprint.clone()),
            };
            let body = packet.body.clone();
            tokio::spawn(async move {
                if let Some(conn) = mpris::session().await {
                    mpris::handle_request(&conn, &body, &sink).await;
                }
            });
        }
    }

    fn handle_phone_media(&mut self, device_id: &str, packet: &NetworkPacket, payload: Option<&[u8]>) {
        use crate::plugins::remote_media::{Update, apply, request, state_request, store_art};
        let players = self.phone_media.entry(device_id.to_string()).or_default();
        if packet.body.get("transferringAlbumArt").and_then(serde_json::Value::as_bool).unwrap_or(false) {
            let url = packet.body.get("albumArtUrl").and_then(serde_json::Value::as_str).unwrap_or_default();
            if let (Some(bytes), Some(name)) = (payload, packet.body.get("player").and_then(serde_json::Value::as_str))
                && let Some(player) = players.get_mut(name).filter(|p| p.art_url == url)
            {
                player.art_file = store_art(bytes, &format!("{device_id}/{name}"), url);
                self.notify.notify_waiters();
            }
            return;
        }
        match apply(players, &packet.body) {
            Update::Players(fresh) => {
                for name in fresh {
                    self.send_to_device(device_id, state_request(&name));
                }
            }
            Update::State { art_to_fetch: Some(url) } if !url.starts_with("http") => {
                let player = packet.body.get("player").cloned().unwrap_or_default();
                self.send_to_device(device_id, request(serde_json::json!({ "player": player, "albumArtUrl": url })));
            }
            _ => {}
        }
        self.notify.notify_waiters();
    }

    fn handle_sms(&mut self, device_id: &str, packet: &NetworkPacket) {
        let inbox = self.sms.entry(device_id.to_string()).or_default();
        let fresh = inbox.merge(&packet.body);
        self.sms_version += 1;
        inbox.synced = true; // the first packet (the conversation list) is never announced
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        for message in fresh {
            sms::announce(device_id, message, now);
        }
        self.notify.notify_waiters();
    }

    fn handle_call(&mut self, device_id: &str, device_name: &str, packet: &NetworkPacket) {
        // Name the caller from the synced address book when the phone sent only a number.
        let mut body = packet.body.clone();
        if body.get("contactName").and_then(serde_json::Value::as_str).is_none_or(str::is_empty)
            && let Some(number) = body.get("phoneNumber").and_then(serde_json::Value::as_str)
            && let Some(name) =
                contacts::names(&contacts::book_dir(device_id)).get(&contacts::number_key(number)).cloned()
            && let serde_json::Value::Object(map) = &mut body
        {
            map.insert("contactName".into(), serde_json::json!(name));
        }
        match telephony::parse(&body) {
            Some(call @ (telephony::Call::Ringing { .. } | telephony::Call::Talking { .. })) => {
                self.activity.calls.insert(device_id.to_string(), call);
            }
            Some(_) => {
                self.activity.calls.remove(device_id);
            }
            None => {}
        }
        self.notify.notify_waiters();
        telephony::handle(device_id, device_name, &body, self.senders.get(device_id).cloned());
    }

    /// Contacts sync; file work runs off the runtime and outside the manager lock.
    fn handle_contacts(&mut self, device_id: &str, packet: &NetworkPacket) {
        let dir = contacts::book_dir(device_id);
        let body = packet.body.clone();
        let is_list = packet.packet_type == contacts::PACKET_TYPE_RESPONSE_UIDS;
        let sender = self.senders.get(device_id).cloned();
        let notify = self.notify.clone();
        let work = move || {
            if is_list {
                if let (Some(request), Some(sender)) = (contacts::on_uids(&dir, &body), sender) {
                    let _ = sender.send(request);
                }
            } else if contacts::on_vcards(&dir, &body) > 0 {
                notify.notify_waiters();
            }
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::spawn_blocking(work);
        } else {
            work();
        }
    }

    /// A phone's `glide.files.request`: a folder listing, or the file sent like a share.
    fn handle_files_request(&mut self, device_id: &str, body: &serde_json::Value) {
        let path = body.get("path").and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
        let Some(root) = computer_files::root().filter(|_| self.local.files_allowed) else {
            self.send_to_device(device_id, computer_files::error_packet(&path, "off"));
            return;
        };
        if body.get("fetch").and_then(serde_json::Value::as_bool).unwrap_or(false) {
            match computer_files::resolve(&root, &path).filter(|p| p.is_file()) {
                Some(file) => {
                    if self.share_files(device_id, vec![file]).is_err() {
                        self.send_to_device(device_id, computer_files::error_packet(&path, "unreadable"));
                    }
                }
                None => self.send_to_device(device_id, computer_files::error_packet(&path, "missing")),
            }
        } else {
            self.send_to_device(device_id, computer_files::listing(&root, &path));
        }
    }
}
