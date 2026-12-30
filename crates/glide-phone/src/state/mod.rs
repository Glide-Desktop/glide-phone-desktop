mod connection;
mod local;
mod outgoing;
mod packets;
mod pairing;
mod share_input;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{Mutex, Notify, watch};

pub use self::connection::DiscoveryNeeds;
use self::pairing::PAIRING_TIMEOUT;
use self::share_input::ShareInput;
use crate::config::PhoneConfig;
use crate::crypto::cert::IdentityCert;
use crate::input::RemoteInput;
use crate::plugins::battery::BatteryState;
use crate::plugins::connectivity::Signal;
use crate::plugins::digitizer::Digitizer;
use crate::plugins::mousepad::{Mousepad, Typist};
use crate::plugins::notifications::ActiveNotification;
use crate::plugins::phone_volume::PhoneSink;
use crate::plugins::presenter::PresenterEvent;
use crate::plugins::remote_media::RemotePlayer;
use crate::plugins::runcommand::{Commands, PhoneAction};
use crate::plugins::sms::Inbox;
use crate::plugins::telephony::Call;
use crate::protocol::identity::DeviceType;
use crate::protocol::packet::NetworkPacket;
use crate::protocol::pair::PairState;
use crate::sound::AlarmHandle;
use crate::ui::PhoneCardData;

pub type PacketSender = UnboundedSender<NetworkPacket>;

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
    pub signals: Vec<Signal>,
    /// The phone said its keyboard can't type right now (`mousepad.keyboardstate`).
    pub keyboard_off: bool,
}

impl PhoneDeviceState {
    fn new(
        id: String, name: String, device_type: DeviceType, pair_state: PairState, peer_fingerprint: Option<String>,
    ) -> Self {
        Self {
            id,
            name,
            device_type,
            pair_state,
            battery: None,
            notifications: HashMap::new(),
            seen_notifications: HashMap::new(),
            peer_fingerprint,
            connected: false,
            signals: Vec::new(),
            keyboard_off: false,
        }
    }
}

/// What the window shows beyond the protocol state, by device.
#[derive(Default)]
struct Activity {
    /// A call ringing or running on the phone.
    calls: HashMap<String, Call>,
    /// The last clipboard sync: (from the phone, seconds since the epoch).
    clipboard: HashMap<String, (bool, u64)>,
    /// When the last screenshot went to the phone (seconds since the epoch).
    screenshots: HashMap<String, u64>,
    /// Whether the phone runs Glide Phone (its identity says so) rather than KDE Connect.
    glide: HashMap<String, bool>,
}

fn says_yes(path: Option<&Path>) -> bool {
    path.and_then(|p| std::fs::read_to_string(p).ok()).is_some_and(|t| t.trim() == "yes")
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
    refused_links: HashSet<String>,
    search_until: Option<Instant>,
    clipboard: Option<(String, i64)>,
    activity: Activity,
    presenter_events: VecDeque<(String, PresenterEvent)>,
    pub commands: Commands,
    /// The virtual mouse/keyboard the phones drive (created on first use). Only the daemon
    /// turns it on ([`PhoneManager::enable_remote_input`]); tests never touch real input.
    input: Option<RemoteInput>,
    remote_input: bool,
    mousepad: Mousepad,
    typist: Option<Typist>,
    digitizer: Option<Digitizer>,
    share_input: ShareInput,
    /// When we asked each phone for its files; its login is only used shortly after.
    browse_requested: HashMap<String, Instant>,
    /// Where each phone was last connected from (for unicast rediscovery).
    last_addresses: HashMap<String, IpAddr>,
    /// The phones' text messages, by device.
    pub sms: HashMap<String, Inbox>,
    pub sms_version: u64,
    /// The phones' media players, by device.
    pub phone_media: HashMap<String, BTreeMap<String, RemotePlayer>>,
    /// The phones' own volumes (Glide only), by device.
    pub phone_volumes: HashMap<String, Vec<PhoneSink>>,
    /// What the user allows phones (both off by default).
    local: LocalSettings,
    files_allowed_path: Option<PathBuf>,
    /// Phones whose volume this computer may set (their identity accepts systemvolume.request).
    volume_receivers: HashSet<String>,
    /// The phones' own actions this computer can run (Glide only), by device.
    pub phone_actions: HashMap<String, Vec<PhoneAction>>,
    /// Phones that run actions for this computer (their identity accepts runcommand.request).
    action_receivers: HashSet<String>,
    /// Phones that share clipboard images (their identity accepts glide.clipboard.image).
    image_clipboard_peers: HashSet<String>,
    /// Phones that call a number for this computer (their identity accepts glide.telephony.dial).
    dial_receivers: HashSet<String>,
    /// Phones that send text messages for this computer (their identity accepts sms.request).
    sms_receivers: HashSet<String>,
    /// (device, number) of a message to start; the window takes it.
    pub compose_requested: Option<(String, String)>,
    /// Set when a phone asked to set commands up here; the window opens that section.
    pub commands_setup_requested: bool,
    pub notify: Arc<Notify>,
    pub network: watch::Sender<()>,
}

async fn until(manager: &Mutex<PhoneManager>, holds: impl Fn(&PhoneManager) -> bool) {
    let notify = manager.lock().await.notify.clone();
    loop {
        let changed = notify.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if holds(&*manager.lock().await) {
            return;
        }
        changed.await;
    }
}

pub async fn run_while<F: Future>(
    manager: Arc<Mutex<PhoneManager>>, wanted: impl Fn(&PhoneManager) -> bool, mut job: impl FnMut() -> F,
) {
    loop {
        until(&manager, &wanted).await;
        let unwanted = until(&manager, |mgr| !wanted(mgr));
        tokio::pin!(unwanted);
        tokio::select! {
            () = &mut unwanted => {}
            _ = job() => unwanted.await,
        }
    }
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
        let beside = |name: &str| config.config_path.as_ref().map(|path| path.with_file_name(name));
        let files_allowed_path = beside("phone-may-browse-files");
        let local = LocalSettings {
            files_allowed: says_yes(files_allowed_path.as_deref()),
            send_screenshots: says_yes(beside("send-screenshots").as_deref()),
        };
        let edge_path = beside("share-input-edge");
        let edge = edge_path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|name| crate::edge::Edge::parse(name.trim()));
        let share_input = ShareInput { edge, path: edge_path, ..ShareInput::default() };
        let commands = Commands::load(beside("phone-commands.json"));
        let mut devices = HashMap::new();
        for (id, paired) in &config.paired_devices {
            let fingerprint = Some(paired.fingerprint.clone());
            let device = PhoneDeviceState::new(
                id.clone(),
                paired.name.clone(),
                DeviceType::Phone,
                PairState::Paired,
                fingerprint,
            );
            devices.insert(id.clone(), device);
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
            refused_links: HashSet::new(),
            search_until: None,
            clipboard: None,
            activity: Activity::default(),
            presenter_events: VecDeque::new(),
            commands,
            commands_setup_requested: false,
            phone_media: HashMap::new(),
            phone_volumes: HashMap::new(),
            volume_receivers: HashSet::new(),
            phone_actions: HashMap::new(),
            action_receivers: HashSet::new(),
            image_clipboard_peers: HashSet::new(),
            dial_receivers: HashSet::new(),
            sms_receivers: HashSet::new(),
            compose_requested: None,
            local,
            files_allowed_path,
            sms: HashMap::new(),
            sms_version: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64),
            last_addresses: HashMap::new(),
            browse_requested: HashMap::new(),
            share_input,
            input: None,
            remote_input: false,
            mousepad: Mousepad::default(),
            typist: None,
            digitizer: None,
            notify: Arc::new(Notify::new()),
            network: watch::Sender::new(()),
        }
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
                    can_dial: self.can_dial(&s.id),
                    can_sms: self.can_sms(&s.id),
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
}
