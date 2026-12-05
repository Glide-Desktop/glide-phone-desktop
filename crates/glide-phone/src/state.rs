use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedSender, WeakUnboundedSender};

use crate::config::{PairedDevice, PhoneConfig};
use crate::crypto::cert::IdentityCert;
use crate::plugins::battery::{BatteryState, handle_battery_packet};
use crate::plugins::clipboard::{create_clipboard_packet, handle_clipboard_packet};
use crate::plugins::find_device::handle_find_this_device;
use crate::plugins::notifications::{
    ActiveNotification, NotificationEvent, create_action_packet, create_dismiss_packet, create_reply_packet,
    create_request_packet, handle_notification_packet_with_payload,
};
use crate::plugins::presenter::{PresenterEvent, handle_presenter_packet};
use crate::plugins::share::{create_share_text_packet, create_share_url_packet, handle_share_packet};
use crate::plugins::telephony::Call;
use crate::protocol::identity::DeviceType;
use crate::protocol::packet::{
    NetworkPacket, PACKET_TYPE_BATTERY, PACKET_TYPE_CLIPBOARD, PACKET_TYPE_FINDMYPHONE_REQUEST,
    PACKET_TYPE_NOTIFICATION, PACKET_TYPE_PAIR, PACKET_TYPE_PING, PACKET_TYPE_PRESENTER, PACKET_TYPE_SHARE_REQUEST,
};
use crate::protocol::pair::{PairBody, PairState};
use crate::sound::AlarmHandle;
use crate::ui::PhoneCardData;

pub type PacketSender = UnboundedSender<NetworkPacket>;

const CONNECTING_COOLDOWN: Duration = Duration::from_secs(5);
const PAIRING_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_KNOWN_DEVICES: usize = 64;
pub const MAX_DEVICE_NAME_CHARS: usize = 64;
const MAX_DEVICE_ID_BYTES: usize = 128;

fn usable_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_DEVICE_ID_BYTES && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn presentable(name: &str) -> String {
    let visible: String = name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let name: String =
        visible.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(MAX_DEVICE_NAME_CHARS).collect();
    if name.is_empty() { "Device".to_string() } else { name }
}

fn new_pair_id() -> std::io::Result<u64> {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 8];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| std::io::Error::other("could not generate pairing identifier"))?;
    Ok(u64::from_be_bytes(bytes) >> 1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoneDeviceState {
    pub id: String,
    pub name: String,
    pub device_type: DeviceType,
    pub pair_state: PairState,
    pub battery: Option<BatteryState>,
    pub notifications: HashMap<String, ActiveNotification>,
    pub seen_notifications: HashMap<String, (String, String)>,
    pub peer_fingerprint: Option<String>,
    pub connected: bool,
    pub signals: Vec<crate::plugins::connectivity::Signal>,
    /// The phone said its keyboard can't type right now (`mousepad.keyboardstate`).
    pub keyboard_off: bool,
}

/// What the window shows beyond the protocol state, by device.
#[derive(Default)]
struct Activity {
    /// A call ringing or running on the phone.
    calls: HashMap<String, crate::plugins::telephony::Call>,
    /// The last clipboard sync: (from the phone, seconds since the epoch).
    clipboard: HashMap<String, (bool, u64)>,
    /// When the last screenshot went to the phone (seconds since the epoch).
    screenshots: HashMap<String, u64>,
    /// Whether the phone runs Glide Phone (its identity says so) rather than KDE Connect.
    glide: HashMap<String, bool>,
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Glide-only things the user turns on for the phones.
#[derive(Default)]
struct LocalSettings {
    /// Paired phones may browse this computer's home folder.
    files_allowed: bool,
    /// New screenshots go to the phones.
    send_screenshots: bool,
}

/// The cursor going over to a phone at a screen edge (`shareinputdevices`).
#[derive(Default)]
struct ShareInput {
    edge: Option<crate::edge::Edge>,
    path: Option<std::path::PathBuf>,
    /// Set by the daemon; the strip's events arrive here.
    events: Option<tokio::sync::mpsc::UnboundedSender<crate::edge::Captured>>,
    capture: Option<crate::edge::EdgeCapture>,
    /// The phone that has the cursor now.
    target: Option<String>,
    translator: crate::edge::Translator,
    /// Phones that accept `shareinputdevices.request` (from their identity).
    receivers: std::collections::HashSet<String>,
}

pub struct PhoneManager {
    pub config: PhoneConfig,
    pub cert: IdentityCert,
    pub devices: HashMap<String, PhoneDeviceState>,
    alarms: HashMap<String, AlarmHandle>,
    senders: HashMap<String, PacketSender>,
    connecting: HashMap<String, Instant>,
    last_discovered: HashMap<String, Instant>,
    peer_certificates: HashMap<String, Vec<u8>>,
    pairing_timestamps: HashMap<String, i64>,
    pairing_ids: HashMap<String, u64>,
    explicit_pairing_peers: HashSet<String>,
    outdated_glide_peers: HashSet<String>,
    explicit_pairings: HashMap<String, (bool, bool, Instant)>,
    clipboard: Option<(String, i64)>,
    activity: Activity,
    presenter_events: VecDeque<(String, PresenterEvent)>,
    pub commands: crate::plugins::runcommand::Commands,
    /// The virtual mouse/keyboard the phones drive (created on first use). Only the daemon
    /// turns it on ([`PhoneManager::enable_remote_input`]); tests never touch real input.
    input: Option<crate::input::RemoteInput>,
    remote_input: bool,
    mousepad: crate::plugins::mousepad::Mousepad,
    typist: Option<crate::plugins::mousepad::Typist>,
    digitizer: Option<crate::plugins::digitizer::Digitizer>,
    share_input: ShareInput,
    /// When we asked each phone for its files; its login is only used shortly after.
    browse_requested: HashMap<String, Instant>,
    /// Where each phone was last connected from (for unicast rediscovery).
    last_addresses: HashMap<String, std::net::IpAddr>,
    /// The phones' text messages, by device.
    pub sms: HashMap<String, crate::plugins::sms::Inbox>,
    /// The phones' media players, by device.
    pub phone_media: HashMap<String, std::collections::BTreeMap<String, crate::plugins::remote_media::RemotePlayer>>,
    /// The phones' own volumes (Glide only), by device.
    pub phone_volumes: HashMap<String, Vec<crate::plugins::phone_volume::PhoneSink>>,
    /// What the user allows phones (both off by default).
    local: LocalSettings,
    files_allowed_path: Option<std::path::PathBuf>,
    /// Phones whose volume this computer may set (their identity accepts systemvolume.request).
    volume_receivers: std::collections::HashSet<String>,
    /// The phones' own actions this computer can run (Glide only), by device.
    pub phone_actions: HashMap<String, Vec<crate::plugins::runcommand::PhoneAction>>,
    /// Phones that run actions for this computer (their identity accepts runcommand.request).
    action_receivers: std::collections::HashSet<String>,
    /// Phones that share clipboard images (their identity accepts glide.clipboard.image).
    image_clipboard_peers: std::collections::HashSet<String>,
    /// Set when a phone asked to set commands up here; the window opens that section.
    pub commands_setup_requested: bool,
    pub notify: Arc<Notify>,
}

impl PhoneManager {
    #[must_use]
    pub fn new(mut config: PhoneConfig, cert: IdentityCert) -> Self {
        config.paired_devices.retain(|id, paired| {
            let pinned = !paired.fingerprint.is_empty();
            if !pinned {
                tracing::warn!(%id, "a paired phone was saved without its certificate; it has to be paired again");
            }
            pinned
        });
        let commands_path = config.config_path.as_ref().map(|path| path.with_file_name("phone-commands.json"));
        let files_allowed_path = config.config_path.as_ref().map(|p| p.with_file_name("phone-may-browse-files"));
        let screenshots_enabled = config
            .config_path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p.with_file_name("send-screenshots")).ok())
            .is_some_and(|t| t.trim() == "yes");
        let share_input = {
            let path = config.config_path.as_ref().map(|p| p.with_file_name("share-input-edge"));
            let edge = path
                .as_ref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .and_then(|name| crate::edge::Edge::parse(name.trim()));
            ShareInput { edge, path, ..ShareInput::default() }
        };
        let mut devices = HashMap::new();
        for (id, paired) in &config.paired_devices {
            devices.insert(
                id.clone(),
                PhoneDeviceState {
                    id: id.clone(),
                    name: paired.name.clone(),
                    device_type: DeviceType::Phone,
                    pair_state: PairState::Paired,
                    battery: None,
                    notifications: HashMap::new(),
                    seen_notifications: HashMap::new(),
                    peer_fingerprint: Some(paired.fingerprint.clone()),
                    connected: false,
                    signals: Vec::new(),
                    keyboard_off: false,
                },
            );
        }
        Self {
            config,
            cert,
            devices,
            alarms: HashMap::new(),
            senders: HashMap::new(),
            connecting: HashMap::new(),
            last_discovered: HashMap::new(),
            peer_certificates: HashMap::new(),
            pairing_timestamps: HashMap::new(),
            pairing_ids: HashMap::new(),
            explicit_pairing_peers: HashSet::new(),
            outdated_glide_peers: HashSet::new(),
            explicit_pairings: HashMap::new(),
            clipboard: None,
            activity: Activity::default(),
            presenter_events: VecDeque::new(),
            commands: crate::plugins::runcommand::Commands::load(commands_path),
            commands_setup_requested: false,
            phone_media: HashMap::new(),
            phone_volumes: HashMap::new(),
            volume_receivers: std::collections::HashSet::new(),
            phone_actions: HashMap::new(),
            action_receivers: std::collections::HashSet::new(),
            image_clipboard_peers: std::collections::HashSet::new(),
            local: LocalSettings {
                files_allowed: files_allowed_path
                    .as_ref()
                    .and_then(|p| std::fs::read_to_string(p).ok())
                    .is_some_and(|t| t.trim() == "yes"),
                send_screenshots: screenshots_enabled,
            },
            files_allowed_path,
            sms: HashMap::new(),
            last_addresses: HashMap::new(),
            browse_requested: HashMap::new(),
            share_input,
            input: None,
            remote_input: false,
            mousepad: crate::plugins::mousepad::Mousepad::default(),
            typist: None,
            digitizer: None,
            notify: Arc::new(Notify::new()),
        }
    }

    #[must_use]
    pub fn is_connected(&self, device_id: &str) -> bool {
        self.senders.contains_key(device_id)
    }

    #[must_use]
    pub fn has_any_connection(&self) -> bool {
        !self.senders.is_empty()
    }

    #[must_use]
    pub fn is_connecting(&self, device_id: &str) -> bool {
        self.connecting.get(device_id).is_some_and(|since| since.elapsed() < CONNECTING_COOLDOWN)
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

        let entry = self.devices.entry(id.clone()).or_insert_with(|| PhoneDeviceState {
            id,
            name: name.clone(),
            device_type,
            pair_state,
            battery: None,
            notifications: HashMap::new(),
            seen_notifications: HashMap::new(),
            peer_fingerprint: paired_fp.filter(|s| !s.is_empty()),
            connected: false,
            signals: Vec::new(),
            keyboard_off: false,
        });
        let changed = entry.name != name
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
            self.devices.remove(id);
            tracing::info!(device_id = %id, "expired offline discovery entry");
        }
        if !expired.is_empty() {
            self.notify.notify_waiters();
        }
    }

    pub fn register_connection(&mut self, device_id: String, sender: PacketSender, peer_fingerprint: Option<String>) {
        self.connecting.remove(&device_id);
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

    pub fn remember_address(&mut self, device_id: &str, ip: std::net::IpAddr) {
        // ::ffff:a.b.c.d from a dual-stack socket is the plain IPv4 address.
        self.last_addresses.insert(device_id.to_string(), ip.to_canonical());
    }

    /// Last addresses of paired phones that are not connected now.
    #[must_use]
    pub fn away_paired_addresses(&self) -> Vec<std::net::IpAddr> {
        self.last_addresses
            .iter()
            .filter(|(id, _)| self.is_paired(id) && !self.is_connected(id))
            .map(|(_, ip)| *ip)
            .collect()
    }

    /// Lets phones drive this computer's pointer and keyboard when `/dev/uinput` is usable.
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
    pub fn screenshot_taken(&mut self, path: &std::path::Path) {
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

    /// Remembers whether a phone runs Glide Phone (its identity carries the Glide marker).
    pub fn remember_app(&mut self, device_id: &str, glide: bool) {
        self.activity.glide.insert(device_id.to_string(), glide);
    }

    /// Asks the phone to silence its ringing call; false if it is not reachable.
    #[must_use]
    pub fn mute_call(&self, device_id: &str) -> bool {
        if self.reachable(device_id).is_err() {
            return false;
        }
        self.send_to_device(device_id, crate::plugins::telephony::mute_packet());
        true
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

    /// A phone's `glide.files.request`: a folder listing, or the file sent like a share.
    fn handle_files_request(&mut self, device_id: &str, body: &serde_json::Value) {
        use crate::plugins::computer_files;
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

    /// Remembers whether a phone runs actions for this computer (its identity says so).
    pub fn remember_action_receiver(&mut self, device_id: &str, accepts: bool) {
        if accepts {
            self.action_receivers.insert(device_id.to_string());
        } else {
            self.action_receivers.remove(device_id);
        }
    }

    /// Remembers whether a phone shares clipboard images (its identity says so).
    pub fn remember_image_clipboard_peer(&mut self, device_id: &str, accepts: bool) {
        if accepts {
            self.image_clipboard_peers.insert(device_id.to_string());
        } else {
            self.image_clipboard_peers.remove(device_id);
        }
    }

    #[must_use]
    pub fn takes_clipboard_images(&self, device_id: &str) -> bool {
        self.is_paired(device_id) && self.image_clipboard_peers.contains(device_id)
    }

    /// This computer's clipboard now holds an image: send it to the phones that take them.
    pub fn local_clipboard_image(&mut self, mime: &'static str, bytes: Vec<u8>) {
        if !crate::plugins::clipboard::remember_image(&bytes) {
            return; // what we just applied from the phone, or the same image again
        }
        self.clipboard = None; // the text is gone from the clipboard, so copying it again is new
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        let bytes: Arc<[u8]> = bytes.into();
        for (id, sender) in self.senders.iter().filter(|(id, _)| self.takes_clipboard_images(id)) {
            let fingerprint = self.devices.get(id).and_then(|d| d.peer_fingerprint.clone());
            crate::plugins::clipboard::send_image(
                sender.clone(),
                self.cert.clone(),
                fingerprint,
                mime,
                timestamp,
                bytes.clone(),
            );
        }
        let sent: Vec<String> = self.senders.keys().filter(|id| self.takes_clipboard_images(id)).cloned().collect();
        for id in sent {
            self.activity.clipboard.insert(id, (false, now_secs()));
        }
        self.notify.notify_waiters();
    }

    /// Runs one of the phone's actions (lock, torch, ...).
    pub fn run_phone_action(&self, device_id: &str, key: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        if !self.phone_actions.get(device_id).is_some_and(|actions| actions.iter().any(|a| a.key == key)) {
            return Err("the phone has no such action".into());
        }
        self.send_to_device(device_id, crate::plugins::runcommand::phone_run_request(key));
        Ok(())
    }

    /// Remembers whether this computer may set a phone's volumes (its identity says so).
    pub fn remember_volume_receiver(&mut self, device_id: &str, accepts: bool) {
        if accepts {
            self.volume_receivers.insert(device_id.to_string());
        } else {
            self.volume_receivers.remove(device_id);
        }
    }

    /// Sets one of the phone's volumes (0..=its maximum).
    pub fn set_phone_volume(
        &mut self, device_id: &str, name: &str, volume: i64,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        let sink = self
            .phone_volumes
            .get_mut(device_id)
            .and_then(|sinks| sinks.iter_mut().find(|s| s.name == name))
            .ok_or("the phone has no such volume")?;
        sink.volume = volume.clamp(0, sink.max_volume);
        let packet = crate::plugins::phone_volume::volume_packet(name, sink.volume);
        self.send_to_device(device_id, packet);
        Ok(())
    }

    pub fn set_phone_muted(
        &mut self, device_id: &str, name: &str, muted: bool,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        let sink = self
            .phone_volumes
            .get_mut(device_id)
            .and_then(|sinks| sinks.iter_mut().find(|s| s.name == name))
            .ok_or("the phone has no such volume")?;
        sink.muted = muted;
        self.send_to_device(device_id, crate::plugins::phone_volume::mute_packet(name, muted));
        Ok(())
    }

    /// Remembers whether a phone takes the cursor at a screen edge (its identity says so).
    pub fn remember_input_receiver(&mut self, device_id: &str, accepts: bool) {
        if accepts {
            self.share_input.receivers.insert(device_id.to_string());
        } else {
            self.share_input.receivers.remove(device_id);
        }
        self.refresh_share_input();
    }

    /// The screen edge the phone sits on, when sharing the cursor is on.
    #[must_use]
    pub fn share_input_edge(&self) -> Option<crate::edge::Edge> {
        self.share_input.edge
    }

    /// Turns sharing the cursor on at `edge` (or off) and remembers it.
    /// Returns false (and keeps the old setting) when the strip can't be shown.
    pub fn set_share_input_edge(&mut self, edge: Option<crate::edge::Edge>) -> bool {
        let previous = self.share_input.edge;
        self.share_input.edge = edge;
        self.apply_share_input();
        if self.wants_strip() && self.share_input.capture.is_none() {
            self.share_input.edge = previous;
            self.apply_share_input();
            return false;
        }
        if let Some(path) = &self.share_input.path {
            let text = edge.map_or("", crate::edge::Edge::name);
            let _ = glide_config::write_atomic(path, text.as_bytes(), 0o600);
        }
        self.notify.notify_waiters();
        true
    }

    /// A phone that can take the cursor is here: only then is the strip on the edge, so a
    /// touch of that edge never grabs the pointer and keyboard for nobody.
    fn wants_strip(&self) -> bool {
        self.share_input.edge.is_some()
            && self.share_input.events.is_some()
            && self.share_input.receivers.iter().any(|id| self.senders.contains_key(id) && self.is_paired(id))
    }

    /// Shows or removes the strip as phones come and go.
    fn refresh_share_input(&mut self) {
        match (self.wants_strip(), self.share_input.capture.is_some()) {
            (true, false) => self.apply_share_input(),
            (false, true) => {
                self.end_share_input();
                self.share_input.capture = None;
            }
            _ => {}
        }
    }

    /// The daemon's side: strip events go to `events` (the window never starts a strip).
    pub fn enable_share_input(&mut self, events: tokio::sync::mpsc::UnboundedSender<crate::edge::Captured>) {
        self.share_input.events = Some(events);
        self.apply_share_input();
    }

    fn apply_share_input(&mut self) {
        self.end_share_input();
        self.share_input.capture = None; // removes the old strip
        if !self.wants_strip() {
            return;
        }
        let (Some(edge), Some(events)) = (self.share_input.edge, self.share_input.events.clone()) else { return };
        self.share_input.capture = crate::edge::EdgeCapture::start(edge, move |event| {
            let _ = events.send(event);
        });
        if self.share_input.capture.is_some() {
            tracing::info!(edge = edge.name(), "the cursor strip is on the screen edge");
        }
        if self.share_input.capture.is_none() {
            tracing::warn!(
                "cannot put the cursor strip on the screen edge (needs layer-shell and pointer constraints)"
            );
        }
    }

    /// Something happened at the strip: forward it to the phone that has the cursor.
    pub fn on_captured(&mut self, event: &crate::edge::Captured) {
        let Some(edge) = self.share_input.edge else { return };
        if let crate::edge::Captured::Entered { along } = event {
            // The phone that had it last, else the first connected one that takes it.
            let usable = |id: &String| self.senders.contains_key(id) && self.is_paired(id);
            let target = self
                .share_input
                .target
                .clone()
                .filter(usable)
                .or_else(|| self.share_input.receivers.iter().filter(|id| usable(id)).min().cloned());
            let Some(target) = target else {
                // Nobody to take it: give the cursor straight back.
                if let Some(capture) = &self.share_input.capture {
                    capture.release(*along);
                }
                return;
            };
            tracing::info!(%target, along, "the cursor went over to the phone");
            self.share_input.target = Some(target);
        }
        if matches!(event, crate::edge::Captured::TakenBack) {
            self.share_input.target = None;
            return;
        }
        let Some(target) = self.share_input.target.clone() else { return };
        for packet in self.share_input.translator.packets(event, edge) {
            self.send_to_device(&target, packet);
        }
    }

    /// The phone gave the cursor back (`kdeconnect.shareinputdevices`).
    fn on_input_returned(&mut self, device_id: &str, body: &serde_json::Value) {
        if self.share_input.target.as_deref() != Some(device_id) {
            return;
        }
        self.share_input.target = None;
        let key = if matches!(self.share_input.edge, Some(crate::edge::Edge::Left | crate::edge::Edge::Right)) {
            "releaseDeltay"
        } else {
            "releaseDeltax"
        };
        let along = body.get(key).and_then(serde_json::Value::as_i64).unwrap_or(0);
        tracing::info!(%device_id, along, "the phone gave the cursor back");
        if let Some(capture) = &self.share_input.capture {
            capture.release(i32::try_from(along.clamp(0, 100_000)).unwrap_or(0));
        }
    }

    /// Hands the cursor back to this computer if a phone has it.
    fn end_share_input(&mut self) {
        if self.share_input.target.take().is_some()
            && let Some(capture) = &self.share_input.capture
        {
            capture.release(0);
        }
    }

    pub fn enable_remote_input(&mut self) {
        self.remote_input = crate::input::RemoteInput::available();
        if !self.remote_input {
            tracing::info!("/dev/uinput is not writable; phones can only send presenter keys");
        }
    }

    /// What our plugins send when a paired phone connects (their `onCreate` in KDE Connect).
    fn greeting(&self) -> Vec<NetworkPacket> {
        let mut packets = vec![
            self.commands.list_packet(),
            crate::plugins::mousepad::keyboard_state_packet(self.remote_input),
            crate::plugins::contacts::request_uids_packet(),
            crate::plugins::wol::packet(&crate::plugins::wol::local_macs()),
            // The phone pushes new text messages only once it was asked for them.
            crate::plugins::sms::request_conversations_packet(),
        ];
        // Only paired phones are greeted, so the battery never reaches a stranger.
        packets.extend(crate::plugins::battery::local_battery_packet());
        if let Some((content, timestamp)) = &self.clipboard
            && *timestamp > 0
        {
            packets.push(crate::plugins::clipboard::create_connect_packet(content, *timestamp));
        }
        packets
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

    pub fn greet(&self, device_id: &str) {
        for packet in self.greeting() {
            self.send_to_device(device_id, packet);
        }
        if self.volume_receivers.contains(device_id) {
            self.send_to_device(device_id, crate::plugins::phone_volume::request_packet());
        }
        if self.action_receivers.contains(device_id) {
            self.send_to_device(device_id, crate::plugins::runcommand::phone_list_request());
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
            if let Some(conn) = crate::plugins::mpris::session().await {
                let names = crate::plugins::mpris::refresh(&conn).await;
                let _ = sender.send(crate::plugins::mpris::list_packet(&names));
            }
            let sinks = crate::plugins::systemvolume::sinks().await;
            if !sinks.is_empty() {
                let _ = sender.send(crate::plugins::systemvolume::sink_list_packet(&sinks));
            }
        });
    }

    /// A desktop notification for the phones; with a PNG icon it goes as a payload.
    pub fn forward_desktop_notification(&self, notification: &crate::plugins::send_notifications::DesktopNotification) {
        let packet = crate::plugins::send_notifications::packet(notification);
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
                    Some(_) => crate::payload::PayloadListener::bind(&cert, fingerprint).await.ok(),
                    None => None,
                };
                if let (Some(bytes), Some(listener)) = (bytes, listener) {
                    crate::payload::attach(&mut packet, bytes.len() as u64, listener.port());
                    if sender.send(packet).is_ok() {
                        listener
                            .serve(
                                std::io::Cursor::new(bytes.clone()),
                                bytes.len() as u64,
                                crate::payload::ACCEPT_TIMEOUT,
                            )
                            .await;
                    }
                } else {
                    let _ = sender.send(packet);
                }
            });
        }
    }

    /// Drives the phone's pointer or keyboard (`kdeconnect.mousepad.request` to the phone).
    pub fn control_phone_input(
        &self, device_id: &str, body: serde_json::Value,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        if !body.is_object() {
            return Err("not a request".into());
        }
        self.send_to_device(
            device_id,
            NetworkPacket::new(crate::plugins::mousepad::PACKET_TYPE_MOUSEPAD_REQUEST, body),
        );
        Ok(())
    }

    pub fn ping(&self, device_id: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        self.send_to_device(device_id, NetworkPacket::new(PACKET_TYPE_PING, serde_json::json!({})));
        Ok(())
    }

    /// Asks the phone for its files (they open once it answers).
    pub fn browse_phone(&mut self, device_id: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        self.browse_requested.insert(device_id.to_string(), Instant::now());
        self.send_to_device(device_id, crate::plugins::sftp::start_browsing_packet());
        Ok(())
    }

    /// Sends `packet` to every connected, paired phone.
    pub fn broadcast(&self, packet: &NetworkPacket) {
        for (id, sender) in &self.senders {
            if self.is_paired(id) {
                let _ = sender.send(packet.clone());
            }
        }
    }

    /// Commands changed here: every connected phone gets the new list.
    fn broadcast_commands(&self) {
        let packet = self.commands.list_packet();
        for (id, sender) in &self.senders {
            if self.is_paired(id) {
                let _ = sender.send(packet.clone());
            }
        }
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
        if tokio::runtime::Handle::try_current().is_ok() {
            let id = device_id.to_string();
            tokio::spawn(async move { crate::plugins::sftp::unmount(&id).await });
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
            return Ok(None);
        }

        if self.handle_aux_packet(device_id, packet, &device_name, payload_png) {
            return Ok(None);
        }

        let Some(device) = self.devices.get_mut(device_id) else {
            return Ok(None);
        };

        match packet.packet_type.as_str() {
            PACKET_TYPE_BATTERY => {
                if let Ok(battery_state) = handle_battery_packet(packet)
                    && device.battery != Some(battery_state)
                {
                    if crate::plugins::battery::turned_low(device.battery, battery_state) {
                        crate::plugins::battery::announce_low(&device_name, battery_state.charge);
                    }
                    if crate::plugins::battery::turned_full(device.battery, battery_state) {
                        crate::plugins::battery::announce_full(&device_name);
                    }
                    device.battery = Some(battery_state);
                    self.notify.notify_waiters();
                }
            }
            PACKET_TYPE_NOTIFICATION => {
                if let Ok(Some(event)) = handle_notification_packet_with_payload(
                    &device_name,
                    packet,
                    payload_png,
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
            PACKET_TYPE_FINDMYPHONE_REQUEST => {
                if let Some(ringing) = self.alarms.remove(device_id).filter(AlarmHandle::is_active) {
                    ringing.stop();
                } else {
                    self.alarms.insert(device_id.to_string(), handle_find_this_device(&device_name));
                }
                self.notify.notify_waiters();
            }
            PACKET_TYPE_PING => {
                let message = packet.body.get("message").and_then(serde_json::Value::as_str);
                let summary = crate::i18n::naming(crate::i18n::Key::Ping, &device_name);
                crate::plugins::announce(
                    glide_sdk::system::Notification::new("glide-phone", summary)
                        .body(message.unwrap_or_else(|| crate::i18n::t(crate::i18n::Key::PingBody)))
                        .icon("phone-symbolic"),
                );
            }
            PACKET_TYPE_PAIR => self.handle_pair_packet(device_id, device_name, packet),
            _ => {}
        }

        Ok(None)
    }

    fn handle_pair_packet(&mut self, device_id: &str, device_name: String, packet: &NetworkPacket) {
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

    /// Controls one of a phone's players (`action`, `setVolume`, `SetPosition`, ...).
    #[must_use]
    pub fn control_phone_media(&self, device_id: &str, player: &str, mut body: serde_json::Value) -> bool {
        if !self.is_paired(device_id) || !self.is_connected(device_id) {
            return false;
        }
        if let serde_json::Value::Object(map) = &mut body {
            map.insert("player".into(), serde_json::json!(player));
        }
        self.send_to_device(device_id, crate::plugins::remote_media::request(body));
        true
    }

    fn handle_sms(&mut self, device_id: &str, packet: &NetworkPacket) {
        let inbox = self.sms.entry(device_id.to_string()).or_default();
        let fresh = inbox.merge(&packet.body);
        inbox.synced = true; // the first packet (the conversation list) is never announced
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        for message in fresh {
            crate::plugins::sms::announce(device_id, message, now);
        }
        self.notify.notify_waiters();
    }

    /// Asks the phone for its conversations (when the window shows messages).
    pub fn request_sms_conversations(&self, device_id: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        self.send_to_device(device_id, crate::plugins::sms::request_conversations_packet());
        Ok(())
    }

    /// Asks the phone for a thread's history.
    pub fn request_sms_thread(
        &self, device_id: &str, thread: i64,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        self.send_to_device(device_id, crate::plugins::sms::request_thread_packet(thread, 100));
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
        self.send_to_device(device_id, crate::plugins::sms::send_packet(addresses, text.trim(), sub_id));
        Ok(())
    }

    fn handle_call(&mut self, device_id: &str, device_name: &str, packet: &NetworkPacket) {
        // Name the caller from the synced address book when the phone sent only a number.
        let mut body = packet.body.clone();
        if body.get("contactName").and_then(serde_json::Value::as_str).is_none_or(str::is_empty)
            && let Some(number) = body.get("phoneNumber").and_then(serde_json::Value::as_str)
            && let Some(name) = crate::plugins::contacts::names(&crate::plugins::contacts::book_dir(device_id))
                .get(&crate::plugins::contacts::number_key(number))
                .cloned()
            && let serde_json::Value::Object(map) = &mut body
        {
            map.insert("contactName".into(), serde_json::json!(name));
        }
        match crate::plugins::telephony::parse(&body) {
            Some(call @ (Call::Ringing { .. } | Call::Talking { .. })) => {
                self.activity.calls.insert(device_id.to_string(), call);
            }
            Some(_) => {
                self.activity.calls.remove(device_id);
            }
            None => {}
        }
        self.notify.notify_waiters();
        crate::plugins::telephony::handle(device_id, device_name, &body, self.senders.get(device_id).cloned());
    }

    /// Packets of the plugins beyond the original set (run command, media, volume, calls).
    /// Drawing tablet, keyboard state and share batch updates.
    fn handle_input_packet(&mut self, device_id: &str, packet: &NetworkPacket) -> bool {
        match packet.packet_type.as_str() {
            crate::plugins::runcommand::PACKET_TYPE_RUNCOMMAND => {
                if let Some(actions) = crate::plugins::runcommand::parse_phone_actions(&packet.body) {
                    self.phone_actions.insert(device_id.to_string(), actions);
                    self.notify.notify_waiters();
                }
                true
            }
            crate::plugins::computer_files::PACKET_TYPE_FILES_REQUEST => {
                let body = packet.body.clone();
                self.handle_files_request(device_id, &body);
                true
            }
            crate::edge::PACKET_TYPE_SHAREINPUTDEVICES => {
                self.on_input_returned(device_id, &packet.body);
                true
            }
            crate::plugins::digitizer::PACKET_TYPE_DIGITIZER_SESSION if self.remote_input => {
                if let Some(session) = crate::plugins::digitizer::parse_session(&packet.body) {
                    self.digitizer.get_or_insert_with(crate::plugins::digitizer::Digitizer::start).session(session);
                }
                true
            }
            crate::plugins::digitizer::PACKET_TYPE_DIGITIZER if self.remote_input => {
                if let Some(digitizer) = &self.digitizer {
                    digitizer.pen(crate::plugins::digitizer::parse_event(&packet.body));
                }
                true
            }
            crate::plugins::mousepad::PACKET_TYPE_MOUSEPAD_KEYBOARDSTATE => {
                if let Some(device) = self.devices.get_mut(device_id) {
                    device.keyboard_off =
                        !packet.body.get("state").and_then(serde_json::Value::as_bool).unwrap_or(true);
                    self.notify.notify_waiters();
                }
                true
            }
            // Later files of a batch only update the totals; each file arrives on its own.
            "kdeconnect.share.request.update" => true,
            _ => false,
        }
    }

    /// Contacts sync; file work runs off the runtime and outside the manager lock.
    fn handle_contacts(&mut self, device_id: &str, packet: &NetworkPacket) {
        use crate::plugins::contacts;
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

    fn handle_feature_packet(
        &mut self, device_id: &str, packet: &NetworkPacket, device_name: &str, payload: Option<&[u8]>,
    ) -> bool {
        match packet.packet_type.as_str() {
            crate::plugins::remote_media::PACKET_TYPE_MPRIS => {
                self.handle_phone_media(device_id, packet, payload);
                true
            }
            crate::plugins::sms::PACKET_TYPE_SMS_MESSAGES => {
                self.handle_sms(device_id, packet);
                true
            }
            crate::plugins::contacts::PACKET_TYPE_RESPONSE_UIDS
            | crate::plugins::contacts::PACKET_TYPE_RESPONSE_VCARDS => {
                self.handle_contacts(device_id, packet);
                true
            }
            crate::plugins::connectivity::PACKET_TYPE_CONNECTIVITY_REPORT => {
                if let Some(device) = self.devices.get_mut(device_id) {
                    device.signals = crate::plugins::connectivity::parse(&packet.body);
                    self.notify.notify_waiters();
                }
                true
            }
            crate::plugins::sftp::PACKET_TYPE_SFTP => {
                match crate::plugins::sftp::parse(&packet.body) {
                    // Only the answer to our own request; mount where the phone is connected from,
                    // never a host the packet names (KDE Connect may name another interface).
                    crate::plugins::sftp::Reply::Login(mut login)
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
                        tokio::spawn(async move { crate::plugins::sftp::browse(&id, &name, login).await });
                    }
                    crate::plugins::sftp::Reply::Error(message) => crate::plugins::announce(
                        glide_sdk::system::Notification::new(
                            "glide-phone",
                            crate::i18n::naming(crate::i18n::Key::BrowseFailed, device_name),
                        )
                        .body(message)
                        .icon("folder-remote-symbolic"),
                    ),
                    _ => {}
                }
                true
            }
            crate::plugins::telephony::PACKET_TYPE_TELEPHONY => {
                self.handle_call(device_id, device_name, packet);
                true
            }
            crate::plugins::systemvolume::PACKET_TYPE_SYSTEMVOLUME
                if crate::plugins::phone_volume::is_phone_list(packet) =>
            {
                if let Some(sinks) = crate::plugins::phone_volume::parse(&packet.body) {
                    self.phone_volumes.insert(device_id.to_string(), sinks);
                    self.notify.notify_waiters();
                }
                true
            }
            crate::plugins::systemvolume::PACKET_TYPE_SYSTEMVOLUME_REQUEST => {
                if let Some(sender) = self.senders.get(device_id).cloned()
                    && tokio::runtime::Handle::try_current().is_ok()
                {
                    let body = packet.body.clone();
                    tokio::spawn(async move { crate::plugins::systemvolume::handle_request(&body, &sender).await });
                }
                true
            }
            crate::plugins::mpris::PACKET_TYPE_MPRIS_REQUEST => {
                if let Some(sender) = self.senders.get(device_id).cloned()
                    && tokio::runtime::Handle::try_current().is_ok()
                {
                    let sink = crate::plugins::mpris::Sink {
                        sender,
                        cert: self.cert.clone(),
                        fingerprint: self.devices.get(device_id).and_then(|d| d.peer_fingerprint.clone()),
                    };
                    let body = packet.body.clone();
                    tokio::spawn(async move {
                        if let Some(conn) = crate::plugins::mpris::session().await {
                            crate::plugins::mpris::handle_request(&conn, &body, &sink).await;
                        }
                    });
                }
                true
            }
            crate::plugins::runcommand::PACKET_TYPE_RUNCOMMAND_REQUEST => {
                if self.commands.handle_request(packet, self.senders.get(device_id)) {
                    self.commands_setup_requested = true;
                    self.notify.notify_waiters();
                }
                true
            }
            _ => self.handle_input_packet(device_id, packet),
        }
    }

    fn handle_aux_packet(
        &mut self, device_id: &str, packet: &NetworkPacket, device_name: &str, payload: Option<&[u8]>,
    ) -> bool {
        match packet.packet_type.as_str() {
            PACKET_TYPE_CLIPBOARD | crate::plugins::clipboard::PACKET_TYPE_CLIPBOARD_CONNECT => {
                if let Ok(clipboard) = handle_clipboard_packet(packet) {
                    // On connect an unknown (0) timestamp never wins.
                    let connect = packet.packet_type == crate::plugins::clipboard::PACKET_TYPE_CLIPBOARD_CONNECT;
                    if connect && clipboard.timestamp.unwrap_or(0) <= 0 {
                        return true;
                    }
                    let timestamp = clipboard.timestamp.unwrap_or(packet.id);
                    if self.clipboard.as_ref().is_none_or(|(_, current)| timestamp >= *current) {
                        if self.clipboard.as_ref().is_none_or(|(current, _)| *current != clipboard.content) {
                            crate::plugins::clipboard::apply(&clipboard.content);
                        }
                        self.clipboard = Some((clipboard.content, timestamp));
                        self.activity.clipboard.insert(device_id.to_string(), (true, now_secs()));
                        self.notify.notify_waiters();
                    }
                }
                true
            }
            crate::plugins::clipboard::PACKET_TYPE_CLIPBOARD_IMAGE => {
                if self.takes_clipboard_images(device_id)
                    && let Some(bytes) = payload
                    && let Ok(mime) = crate::plugins::clipboard::handle_image_packet(packet, bytes)
                    && crate::plugins::clipboard::remember_image(bytes)
                {
                    self.clipboard = None;
                    crate::plugins::clipboard::apply_image(mime, bytes.to_vec());
                    self.activity.clipboard.insert(device_id.to_string(), (true, now_secs()));
                    self.notify.notify_waiters();
                }
                true
            }
            crate::plugins::mousepad::PACKET_TYPE_MOUSEPAD_REQUEST if self.remote_input => {
                let plan = self.mousepad.plan(&packet.body);
                let input = self.input.get_or_insert_with(crate::input::RemoteInput::start);
                input.send(plan.actions);
                if let Some(text) = plan.text {
                    let queue = input.clone_queue();
                    self.typist.get_or_insert_with(|| crate::plugins::mousepad::Typist::start(queue)).type_text(text);
                }
                if let Some(echo) = crate::plugins::mousepad::echo(&packet.body) {
                    self.send_to_device(device_id, echo);
                }
                true
            }
            PACKET_TYPE_PRESENTER | "kdeconnect.mousepad.request" => {
                if let Some(event) = handle_presenter_packet(packet) {
                    if let (
                        PresenterEvent::Move { dx, dy },
                        Some((id, PresenterEvent::Move { dx: pending_x, dy: pending_y })),
                    ) = (event, self.presenter_events.back_mut())
                        && id == device_id
                        && *pending_x * dx >= 0.0
                        && *pending_y * dy >= 0.0
                    {
                        *pending_x = (*pending_x + dx).clamp(-1.0, 1.0);
                        *pending_y = (*pending_y + dy).clamp(-1.0, 1.0);
                        self.notify.notify_waiters();
                        return true;
                    }
                    if self.presenter_events.len() >= 256 {
                        if let Some(index) = self
                            .presenter_events
                            .iter()
                            .position(|(_, event)| matches!(event, PresenterEvent::Move { .. }))
                        {
                            self.presenter_events.remove(index);
                        } else {
                            self.presenter_events.pop_front();
                        }
                    }
                    self.presenter_events.push_back((device_id.to_string(), event));
                    self.notify.notify_waiters();
                }
                true
            }
            PACKET_TYPE_SHARE_REQUEST => {
                if let Ok(share) = handle_share_packet(packet) {
                    crate::plugins::share::deliver(device_name, share);
                }
                true
            }
            _ => self.handle_feature_packet(device_id, packet, device_name, payload),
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
    pub fn sorted_cards(&self) -> Vec<PhoneCardData> {
        let mut cards: Vec<PhoneCardData> = self
            .devices
            .values()
            .map(|s| {
                let mut notifications: Vec<ActiveNotification> = s.notifications.values().cloned().collect();
                notifications.sort_by(|a, b| b.seq.cmp(&a.seq).then_with(|| a.id.cmp(&b.id)));
                PhoneCardData {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    device_type: s.device_type,
                    pair_state: s.pair_state,
                    battery: s.battery,
                    notifications,
                    peer_fingerprint: s.peer_fingerprint.clone(),
                    verification_code: self.pairing_timestamps.get(&s.id).and_then(|timestamp| {
                        self.peer_certificates.get(&s.id).and_then(|peer| {
                            crate::protocol::pair::verification_code(&self.cert.cert_der, peer, *timestamp)
                        })
                    }),
                    confirmation_sent: self.explicit_pairings.get(&s.id).map(|(local, _, _)| *local),
                    update_required: self.outdated_glide_peers.contains(&s.id) && s.pair_state != PairState::Paired,
                    connected: s.connected,
                    signals: s.signals.clone(),
                    keyboard_off: s.keyboard_off,
                    call: self.activity.calls.get(&s.id).cloned(),
                    address: self.last_addresses.get(&s.id).map(ToString::to_string),
                    glide: self.activity.glide.get(&s.id).copied(),
                    last_seen: self.config.paired_devices.get(&s.id).and_then(|paired| paired.last_seen),
                    pairing_left: self
                        .explicit_pairings
                        .get(&s.id)
                        .filter(|_| matches!(s.pair_state, PairState::RequestedByPeer | PairState::RequestedByLocal))
                        .map(|(_, _, started)| PAIRING_TIMEOUT.saturating_sub(started.elapsed()).as_secs()),
                    clipboard_sync: self.activity.clipboard.get(&s.id).copied(),
                    screenshot_sent: self.activity.screenshots.get(&s.id).copied(),
                }
            })
            .collect();
        cards.sort_by(|a, b| {
            let rank = |d: &PhoneCardData| match (d.pair_state, d.connected) {
                (PairState::Paired, true) => 0,
                (PairState::RequestedByPeer, _) => 1,
                (PairState::RequestedByLocal, _) => 2,
                (PairState::Paired, false) => 3,
                (PairState::Unpaired, _) => 4,
            };
            rank(a).cmp(&rank(b)).then_with(|| a.name.cmp(&b.name)).then_with(|| a.id.cmp(&b.id))
        });
        cards
    }

    fn is_paired(&self, device_id: &str) -> bool {
        self.devices.get(device_id).is_some_and(|device| device.pair_state == PairState::Paired)
    }

    fn reachable(&self, device_id: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if !self.is_paired(device_id) {
            return Err(format!("device is not paired: {device_id}").into());
        }
        if !self.is_connected(device_id) {
            return Err(format!("device is not connected: {device_id}").into());
        }
        Ok(())
    }

    pub fn ring_phone(&self, device_id: &str) -> Result<NetworkPacket, Box<dyn std::error::Error + Send + Sync>> {
        if !self.devices.contains_key(device_id) {
            return Err(format!("unknown device {device_id}").into());
        }
        if !self.is_paired(device_id) {
            return Err(format!("device is not paired: {device_id}").into());
        }
        let packet = crate::plugins::find_device::create_ring_packet();
        self.send_to_device(device_id, packet.clone());
        self.notify.notify_waiters();
        Ok(packet)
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

    #[must_use]
    pub fn clipboard_text(&self) -> Option<String> {
        self.clipboard.as_ref().map(|(content, _)| content.clone())
    }

    #[must_use]
    pub fn take_presenter_event(&mut self) -> Option<PresenterEvent> {
        self.presenter_events.pop_front().map(|(_, event)| event)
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
        &self, device_id: &str, paths: Vec<std::path::PathBuf>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.reachable(device_id)?;
        let files: Vec<(std::path::PathBuf, u64)> = paths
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
                    let listener = crate::payload::PayloadListener::bind(&cert, fingerprint.clone()).await.ok()?;
                    let file = tokio::fs::File::open(path).await.ok()?;
                    let mut packet = crate::payload::share_file_packet(path, count, total);
                    crate::payload::attach(&mut packet, *size, listener.port());
                    sender.send(packet).ok()?;
                    listener.serve(file, *size, crate::payload::ACCEPT_TIMEOUT).await.then_some(())
                }
                .await;
                if sent.is_none() {
                    failed += 1;
                }
            }
            crate::plugins::share::announce_sent(&device_name, count, failed);
        });
        Ok(())
    }
}
