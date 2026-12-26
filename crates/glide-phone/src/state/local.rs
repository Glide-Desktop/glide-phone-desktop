use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{PhoneManager, now_secs};
use crate::payload::{self, PayloadListener};
use crate::plugins::clipboard::{self, create_clipboard_packet};
use crate::plugins::presenter::PresenterEvent;
use crate::plugins::send_notifications::{self, DesktopNotification};
use crate::sound::AlarmHandle;

impl PhoneManager {
    /// Lets phones drive this computer's pointer and keyboard when `/dev/uinput` is usable.
    pub fn enable_remote_input(&mut self) {
        self.remote_input = crate::input::RemoteInput::available();
        if !self.remote_input {
            tracing::info!("/dev/uinput is not writable; phones can only send presenter keys");
        }
    }

    /// Whether new screenshots go to the phones.
    #[must_use]
    pub fn send_screenshots(&self) -> bool {
        self.local.send_screenshots
    }

    pub fn set_send_screenshots(&mut self, enabled: bool) {
        self.local.send_screenshots = enabled;
        if let Some(path) = self.config.config_path.as_ref().map(|p| p.with_file_name("send-screenshots")) {
            let _ = glide_config::write_atomic(&path, if enabled { b"yes" } else { b"no" }, 0o600);
        }
        self.notify.notify_waiters();
    }

    /// A screenshot was taken here: send it to every connected phone, if the user wants that.
    pub fn screenshot_taken(&mut self, path: &Path) {
        if !self.local.send_screenshots {
            return;
        }
        let phones: Vec<String> = self.senders.keys().filter(|id| self.is_paired(id)).cloned().collect();
        for id in phones {
            if self.share_files(&id, vec![path.to_path_buf()]).is_ok() {
                self.activity.screenshots.insert(id, now_secs());
            }
        }
        self.notify.notify_waiters();
    }

    /// Whether paired phones may browse this computer's home folder.
    #[must_use]
    pub fn computer_files_allowed(&self) -> bool {
        self.local.files_allowed
    }

    pub fn set_computer_files_allowed(&mut self, allowed: bool) {
        self.local.files_allowed = allowed;
        if let Some(path) = &self.files_allowed_path {
            let _ = glide_config::write_atomic(path, if allowed { b"yes" } else { b"no" }, 0o600);
        }
        self.notify.notify_waiters();
    }

    #[must_use]
    pub fn takes_clipboard_images(&self, device_id: &str) -> bool {
        self.is_paired(device_id) && self.image_clipboard_peers.contains(device_id)
    }

    #[must_use]
    pub fn shares_clipboard_images(&self) -> bool {
        self.senders.keys().any(|id| self.takes_clipboard_images(id))
    }

    pub fn local_clipboard_unread(&mut self) {
        clipboard::forget_image();
        self.clipboard = None;
    }

    /// This computer's clipboard now holds an image: send it to the phones that take them.
    pub fn local_clipboard_image(&mut self, mime: &'static str, bytes: Vec<u8>) {
        if !clipboard::remember_image(&bytes) {
            return; // what we just applied from the phone, or the same image again
        }
        self.clipboard = None; // the text is gone from the clipboard, so copying it again is new
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        let bytes: Arc<[u8]> = bytes.into();
        for (id, sender) in &self.senders {
            if !self.takes_clipboard_images(id) {
                continue;
            }
            let fingerprint = self.devices.get(id).and_then(|d| d.peer_fingerprint.clone());
            clipboard::send_image(sender.clone(), self.cert.clone(), fingerprint, mime, timestamp, bytes.clone());
            self.activity.clipboard.insert(id.clone(), (false, now_secs()));
        }
        self.notify.notify_waiters();
    }

    /// This computer's clipboard changed: remember it and send it to connected phones.
    pub fn local_clipboard_changed(&mut self, content: String) {
        if self.clipboard.as_ref().is_some_and(|(current, _)| *current == content) {
            return; // what we just applied from the phone, or no real change
        }
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        let packet = create_clipboard_packet(&content, timestamp);
        self.clipboard = Some((content, timestamp));
        for (id, sender) in &self.senders {
            if self.is_paired(id) {
                let _ = sender.send(packet.clone());
                self.activity.clipboard.insert(id.clone(), (false, now_secs()));
            }
        }
        self.notify.notify_waiters();
    }

    #[must_use]
    pub fn clipboard_text(&self) -> Option<String> {
        self.clipboard.as_ref().map(|(content, _)| content.clone())
    }

    /// A desktop notification for the phones; with a PNG icon it goes as a payload.
    pub fn forward_desktop_notification(&self, notification: &DesktopNotification) {
        let packet = send_notifications::packet(notification);
        let icon = notification.icon.clone().filter(|_| tokio::runtime::Handle::try_current().is_ok());
        for id in self.senders.keys().filter(|id| self.is_paired(id)) {
            let Some(sender) = self.senders.get(id).cloned() else { continue };
            let Some(path) = icon.clone() else {
                let _ = sender.send(packet.clone());
                continue;
            };
            let (cert, fingerprint) =
                (self.cert.clone(), self.devices.get(id).and_then(|d| d.peer_fingerprint.clone()));
            let mut packet = packet.clone();
            tokio::spawn(async move {
                let bytes = tokio::fs::read(&path).await.ok().filter(|b| b.len() <= 1024 * 1024);
                let listener = match &bytes {
                    Some(_) => PayloadListener::bind(&cert, fingerprint).await.ok(),
                    None => None,
                };
                if let (Some(bytes), Some(listener)) = (bytes, listener) {
                    payload::attach(&mut packet, bytes.len() as u64, listener.port());
                    if sender.send(packet).is_ok() {
                        listener
                            .serve(std::io::Cursor::new(bytes.clone()), bytes.len() as u64, payload::ACCEPT_TIMEOUT)
                            .await;
                    }
                } else {
                    let _ = sender.send(packet);
                }
            });
        }
    }

    /// Commands changed here: every connected phone gets the new list.
    fn broadcast_commands(&self) {
        self.broadcast(&self.commands.list_packet());
    }

    pub fn add_command(&mut self, name: &str, command: &str) -> Option<String> {
        if name.trim().is_empty() || command.trim().is_empty() {
            return None;
        }
        let key = self.commands.add(name, command);
        self.broadcast_commands();
        self.notify.notify_waiters();
        Some(key)
    }

    pub fn remove_command(&mut self, key: &str) -> bool {
        let removed = self.commands.remove(key);
        if removed {
            self.broadcast_commands();
            self.notify.notify_waiters();
        }
        removed
    }

    #[must_use]
    pub fn take_presenter_event(&mut self) -> Option<PresenterEvent> {
        self.presenter_events.pop_front().map(|(_, event)| event)
    }

    pub fn stop_alarm(&mut self, device_id: &str) {
        if let Some(handle) = self.alarms.remove(device_id) {
            handle.stop();
            self.notify.notify_waiters();
        }
    }

    #[must_use]
    pub fn is_ringing(&self) -> bool {
        self.alarms.values().any(AlarmHandle::is_active)
    }
}
