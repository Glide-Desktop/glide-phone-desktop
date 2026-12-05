use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Mutex;

use glide_sdk::iced::widget::{column, row};
use glide_sdk::prelude::*;
use glide_sdk::widget::{Icon, Severity, Size, Tone};

use crate::client::PhoneDaemonProxyBlocking;
use crate::plugins::battery::BatteryState;
use crate::plugins::notifications::ActiveNotification;
use crate::protocol::identity::DeviceType;
use crate::protocol::pair::PairState;
use crate::state::PhoneManager;

static GLOBAL_MANAGER: OnceLock<Arc<Mutex<PhoneManager>>> = OnceLock::new();

pub fn set_global_manager(manager: Arc<Mutex<PhoneManager>>) {
    let _ = GLOBAL_MANAGER.set(manager);
}

#[must_use]
pub fn global_manager() -> Option<&'static Arc<Mutex<PhoneManager>>> {
    GLOBAL_MANAGER.get()
}

pub(crate) fn proxy() -> Option<PhoneDaemonProxyBlocking<'static>> {
    get_proxy()
}

fn get_proxy() -> Option<PhoneDaemonProxyBlocking<'static>> {
    static PROXY: OnceLock<Option<PhoneDaemonProxyBlocking<'static>>> = OnceLock::new();
    PROXY
        .get_or_init(|| {
            let conn = zbus::blocking::Connection::session().ok()?;
            PhoneDaemonProxyBlocking::new(&conn).ok()
        })
        .clone()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhoneCardData {
    pub id: String,
    pub name: String,
    pub device_type: DeviceType,
    pub pair_state: PairState,
    pub battery: Option<BatteryState>,
    pub notifications: Vec<ActiveNotification>,
    #[serde(default)]
    pub peer_fingerprint: Option<String>,
    #[serde(default)]
    pub verification_code: Option<String>,
    #[serde(default)]
    pub confirmation_sent: Option<bool>,
    #[serde(default)]
    pub update_required: bool,
    #[serde(default)]
    pub connected: bool,
    #[serde(default)]
    pub signals: Vec<crate::plugins::connectivity::Signal>,
    #[serde(default)]
    pub keyboard_off: bool,
    /// A call ringing or running on the phone.
    #[serde(default)]
    pub call: Option<crate::plugins::telephony::Call>,
    /// Where the phone connects from.
    #[serde(default)]
    pub address: Option<String>,
    /// Glide Phone (true) or KDE Connect (false), from its identity; unknown until it connects.
    #[serde(default)]
    pub glide: Option<bool>,
    /// When a paired phone was last connected (seconds since the epoch).
    #[serde(default)]
    pub last_seen: Option<u64>,
    /// Seconds left before a pairing request runs out.
    #[serde(default)]
    pub pairing_left: Option<u64>,
    /// The last clipboard sync: (from the phone, seconds since the epoch).
    #[serde(default)]
    pub clipboard_sync: Option<(bool, u64)>,
    /// When the last screenshot went to the phone (seconds since the epoch).
    #[serde(default)]
    pub screenshot_sent: Option<u64>,
}

pub struct PhoneApp {
    pub devices: Vec<PhoneCardData>,
    pub selected: Option<String>,
    pub page: Page,
    pub ringing_local: bool,
    refreshing: bool,
    pub panels: crate::panels::Panels,
    /// Replies being written, by notification id.
    reply_drafts: std::collections::HashMap<String, String>,
}

/// The window's pages, picked in the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Page {
    #[default]
    Overview,
    Messages,
    Control,
    Commands,
    Pairing,
}

#[derive(Debug, Clone)]
pub enum Message {
    SelectDevice(String),
    Open(Page),
    /// (notification id, text)
    ReplyDraft(String, String),
    /// (device, notification id)
    SendReply(String, String),
    MuteCall(String),
    CopyCode(String),
    Pair(String),
    Unpair(String),
    RingPhone(String),
    StopAlarm,
    DismissNotification(String, String),
    ClearNotifications(String),
    SendFiles(String),
    BrowseFiles(String),
    FilesChosen(String, Vec<std::path::PathBuf>),
    Panel(crate::panels::PanelMessage),
    Refresh,
    Loaded(Option<Snapshot>),
}

/// Everything the window shows, read from the daemon twice a second.
#[derive(Debug, Clone, Default)]
pub struct State {
    pub cards: Vec<PhoneCardData>,
    pub ringing: bool,
    pub commands: Vec<crate::panels::CommandRow>,
    pub setup_requested: bool,
    pub phone_media: crate::panels::PhoneMedia,
    pub phone_volumes: crate::panels::PhoneVolumes,
    pub phone_actions: crate::panels::PhoneActions,
    pub sms: std::collections::HashMap<String, crate::plugins::sms::Inbox>,
}

type Snapshot = Option<State>;

fn snapshot() -> Snapshot {
    if let Some(proxy) = get_proxy()
        && let Ok(json) = proxy.list_devices_json()
        && let Ok(cards) = serde_json::from_str::<Vec<PhoneCardData>>(&json)
    {
        return Some(State {
            cards,
            ringing: proxy.is_ringing().unwrap_or(false),
            commands: proxy
                .list_commands_json()
                .ok()
                .map(|json| crate::panels::command_rows_from_json(&json))
                .unwrap_or_default(),
            setup_requested: proxy.take_commands_setup().unwrap_or(false),
            phone_media: proxy
                .list_phone_media_json()
                .ok()
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
            sms: proxy.list_sms_json().ok().and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default(),
            phone_volumes: proxy
                .list_phone_volumes_json()
                .ok()
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
            phone_actions: proxy
                .list_phone_actions_json()
                .ok()
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
        });
    }
    let mut guard = global_manager()?.try_lock().ok()?;
    let setup_requested = std::mem::take(&mut guard.commands_setup_requested);
    Some(State {
        cards: guard.sorted_cards(),
        ringing: guard.is_ringing(),
        commands: crate::panels::command_rows(&guard.commands.entries),
        setup_requested,
        phone_media: guard.phone_media.clone(),
        phone_volumes: guard.phone_volumes.clone(),
        phone_actions: guard.phone_actions.clone(),
        sms: guard.sms.clone(),
    })
}

fn off_thread<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> impl Future<Output = Option<T>> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new().name("glide-phone-refresh".into()).spawn(move || {
        let _ = sender.send(job());
    });
    async move {
        spawned.ok()?;
        receiver.await.ok()
    }
}

impl PhoneApp {
    /// The phone the pages are about: the one picked in the sidebar, else the first paired one.
    fn current(&self) -> Option<&PhoneCardData> {
        let paired = |d: &&PhoneCardData| d.pair_state == PairState::Paired;
        self.devices
            .iter()
            .filter(paired)
            .find(|d| self.selected.as_ref() == Some(&d.id))
            .or_else(|| self.devices.iter().find(paired))
    }

    fn select(&mut self, id: String) {
        if self.selected.as_ref() != Some(&id) {
            self.panels.open_thread = None;
        }
        self.selected = Some(id);
        self.panels.device = self.current().filter(|d| d.connected).map(|d| d.id.clone());
        if self.page == Page::Pairing {
            self.page = Page::Overview;
        }
    }

    fn clear_notifications(&mut self, dev_id: &str) {
        let ids: Vec<String> = self
            .devices
            .iter()
            .find(|d| d.id == dev_id)
            .map(|d| d.notifications.iter().map(|n| n.id.clone()).collect())
            .unwrap_or_default();
        if let Some(dev) = self.devices.iter_mut().find(|d| d.id == dev_id) {
            dev.notifications.clear();
        }
        for notif_id in ids {
            if let Some(proxy) = get_proxy() {
                let _ = proxy.dismiss_notification(dev_id, &notif_id);
            } else if let Some(m) = global_manager() {
                let mut mgr = m.try_lock();
                if let Ok(ref mut guard) = mgr {
                    let _ = guard.dismiss_notification(dev_id, &notif_id);
                }
            }
        }
    }

    fn mute_call(device: &str, shell: &mut Shell<Message>) {
        let muted = if let Some(proxy) = get_proxy() {
            proxy.mute_call(device).unwrap_or(false)
        } else {
            global_manager().and_then(|m| m.try_lock().ok()).is_some_and(|guard| guard.mute_call(device))
        };
        if !muted {
            shell.toast(shell.t("Телефон недоступний", "The phone is not reachable"));
        }
    }

    fn send_reply(&mut self, device: &str, notification: &str, shell: &mut Shell<Message>) {
        let text = self.reply_drafts.remove(notification).unwrap_or_default();
        let sent = if let Some(proxy) = get_proxy() {
            proxy.reply_notification(device, notification, &text).unwrap_or(false)
        } else {
            global_manager()
                .and_then(|m| m.try_lock().ok())
                .is_some_and(|guard| guard.reply_to_notification(device, notification, &text))
        };
        if sent {
            shell.toast(shell.t("Відповідь надіслано", "Reply sent"));
        } else {
            self.reply_drafts.insert(notification.to_string(), text);
            shell.toast(shell.t("Не вдалося надіслати відповідь", "Couldn't send the reply"));
        }
    }

    fn pair(&self, id: &str, shell: &mut Shell<Message>) {
        let accepted = if let Some(proxy) = get_proxy() {
            proxy.accept_pair(id).unwrap_or(false)
        } else if let Some(m) = global_manager() {
            m.try_lock().is_ok_and(|mut guard| guard.accept_pair(id, String::new()).is_ok())
        } else {
            false
        };
        if !accepted {
            shell.toast(shell.t("Не вдалося надіслати запит", "Couldn't send pairing request"));
        } else if self.devices.iter().any(|device| device.id == id && !device.connected) {
            shell.toast(shell.t("Запит буде надіслано після підключення", "Pairing request queued until connected"));
        } else {
            shell.toast(shell.t("Запит на з'єднання надіслано", "Pairing request sent"));
        }
    }

    fn apply_state(&mut self, state: Option<State>, shell: &mut Shell<Message>) {
        self.refreshing = false;
        if let Some(state) = state {
            self.devices = state.cards;
            self.ringing_local = state.ringing;
            self.panels.commands = state.commands;
            self.panels.phone_media = state.phone_media;
            self.panels.phone_volumes = state.phone_volumes;
            self.panels.phone_actions = state.phone_actions;
            self.panels.sms = state.sms;
            self.panels.device_names = self.devices.iter().map(|d| (d.id.clone(), d.name.clone())).collect();
            self.panels.device = self.current().filter(|d| d.connected).map(|d| d.id.clone());
            self.panels.keyboard_off =
                self.devices.iter().filter(|d| d.connected).map(|d| (d.id.clone(), d.keyboard_off)).collect();
            self.panels.refreshed();
            if state.setup_requested {
                shell.toast(shell.t("Телефон просить налаштувати команди", "The phone asks to set up commands"));
            }
        }
    }

    fn choose_files(id: String, shell: &Shell<Message>) -> Task<Message> {
        let ask = glide_sdk::chooser::Ask {
            purpose: glide_sdk::chooser::Purpose::Open,
            title: shell.t("Надіслати на телефон", "Send to phone").into(),
            accept: shell.t("Надіслати", "Send").into(),
            name: None,
            folder: None,
        };
        let chosen = glide_sdk::chooser::spawn(ask);
        Task::perform(
            async move {
                match chosen.await {
                    Ok(glide_sdk::chooser::Chosen::Paths(paths)) => paths,
                    _ => Vec::new(),
                }
            },
            move |paths| Message::FilesChosen(id, paths),
        )
    }

    fn send_files(id: &str, paths: Vec<std::path::PathBuf>, shell: &mut Shell<Message>) {
        if paths.is_empty() {
            return;
        }
        let as_strings: Vec<String> = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        let started = if let Some(proxy) = get_proxy() {
            proxy.share_files(id, as_strings).unwrap_or(false)
        } else if let Some(m) = global_manager() {
            m.try_lock().is_ok_and(|guard| guard.share_files(id, paths).is_ok())
        } else {
            false
        };
        let text = if started {
            shell.t("Надсилання розпочато", "Sending…")
        } else {
            shell.t("Телефон недоступний", "The phone is not reachable")
        };
        shell.toast(text);
    }

    fn view_alarm_banner(shell: &Shell<Message>) -> Element<'_, Message> {
        let paint = shell.paint();
        let stop_btn = widget::compact_button(
            paint,
            shell.t("Зупинити сигнал", "Stop Alarm"),
            Tone::Danger,
            Some(Message::StopAlarm),
        );
        widget::noted_banner(
            paint,
            Severity::Danger,
            Icon::Bell,
            shell.t("Телефон шукає цей комп'ютер!", "Phone is ringing this PC!"),
            shell.t(
                "На телефоні активовано пошук пристрою. Натисніть кнопку праворуч, щоб вимкнути звуковий сигнал.",
                "Find My Device was triggered from your phone. Click the button to silence the alarm.",
            ),
            vec![stop_btn],
        )
    }

    fn device_status_badge<'a>(dev: &'a PhoneCardData, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let (status_text, status_sev) = match dev.pair_state {
            PairState::Paired if dev.connected => (shell.t("Підключено", "Connected"), Severity::Ok),
            PairState::RequestedByPeer => (shell.t("Запит на з'єднання", "Pairing requested"), Severity::Warn),
            PairState::RequestedByLocal => (shell.t("Очікування…", "Waiting…"), Severity::Accent),
            PairState::Unpaired if dev.update_required => {
                (shell.t("Потрібне оновлення", "Update required"), Severity::Warn)
            }
            PairState::Unpaired if dev.connected => (shell.t("Доступний", "Available"), Severity::Neutral),
            PairState::Paired | PairState::Unpaired => (shell.t("Офлайн", "Offline"), Severity::Neutral),
        };
        widget::status_badge(paint, status_text, status_sev)
    }

    fn device_kind<'a>(dev: &PhoneCardData, shell: &'a Shell<Message>) -> &'a str {
        match dev.device_type {
            DeviceType::Phone => shell.t("Смартфон", "Smartphone"),
            DeviceType::Tablet => shell.t("Планшет", "Tablet"),
            DeviceType::Laptop => shell.t("Ноутбук", "Laptop"),
            DeviceType::Desktop => shell.t("Комп'ютер", "Desktop"),
            DeviceType::Tv => shell.t("Телевізор", "TV"),
            DeviceType::Unknown => shell.t("Пристрій", "Device"),
        }
    }

    fn device_subtitle(dev: &PhoneCardData, shell: &Shell<Message>) -> String {
        let kind_label = Self::device_kind(dev, shell);

        if matches!(dev.pair_state, PairState::RequestedByPeer | PairState::RequestedByLocal)
            && let Some(code) = &dev.verification_code
            && !code.is_empty()
        {
            return format!("{kind_label} · {}: {code}", shell.t("Код перевірки", "Verification key"));
        }

        let network: String = dev
            .signals
            .iter()
            .map(|s| format!(" · {}", crate::plugins::connectivity::label(s)))
            .collect::<Vec<_>>()
            .concat();
        if let Some(b) = &dev.battery
            && dev.connected
        {
            let state = if b.is_charging {
                shell.t("заряджається", "charging")
            } else if b.is_low || b.charge <= 15 {
                shell.t("низький заряд", "low battery")
            } else {
                shell.t("від батареї", "on battery")
            };
            format!("{kind_label} · {}% ({state}){network}", b.charge)
        } else if dev.connected {
            format!("{kind_label} · {}{network}", shell.t("Активне з'єднання LAN", "Active LAN session"))
        } else if let Some(seen) = dev.last_seen {
            format!(
                "{kind_label} · {} {}",
                shell.t("востаннє", "last seen"),
                glide_sdk::i18n::ago(since(seen), shell.lang())
            )
        } else {
            kind_label.to_string()
        }
    }

    /// Device type · where it connects from · which app it runs, as far as known.
    fn device_line(dev: &PhoneCardData, shell: &Shell<Message>) -> String {
        let app = dev.glide.map(|glide| if glide { "Glide Phone" } else { "KDE Connect" });
        [Some(Self::device_kind(dev, shell)), dev.address.as_deref().filter(|_| dev.connected), app]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ")
    }

    /// Calls ringing or running on the phones; the full banner says more and is for the messages page.
    fn view_call_banners<'a>(&'a self, full: bool, shell: &'a Shell<Message>) -> Vec<Element<'a, Message>> {
        use crate::plugins::telephony::Call;
        let paint = shell.paint();
        let mut banners = Vec::new();
        for dev in &self.devices {
            let (title, ringing) = match &dev.call {
                Some(Call::Ringing { caller }) => {
                    (format!("{} · {caller}", shell.t("Вхідний дзвінок", "Incoming call")), true)
                }
                Some(Call::Talking { caller }) => (format!("{} · {caller}", shell.t("Розмова", "On a call")), false),
                _ => continue,
            };
            let body = if full {
                format!(
                    "{} · {}",
                    dev.name,
                    shell.t(
                        "відтворення на комп’ютері на час дзвінка призупиняється",
                        "playback here pauses during the call"
                    )
                )
            } else {
                String::new()
            };
            let mute = ringing.then(|| {
                widget::compact_button(
                    paint,
                    shell.t("Вимкнути звук дзвінка", "Mute the ringer"),
                    Tone::Neutral,
                    Some(Message::MuteCall(dev.id.clone())),
                )
            });
            banners.push(widget::noted_banner(
                paint,
                Severity::Accent,
                Icon::Phone,
                &title,
                &body,
                mute.into_iter().collect(),
            ));
        }
        banners
    }

    fn device_prefix<'a>(dev: &PhoneCardData, paint: &Paint) -> Element<'a, Message> {
        let active = dev.pair_state == PairState::Paired && dev.connected;
        if active {
            widget::icon_tile(Icon::Phone, paint.acc_bg(), 28.0)
        } else if matches!(dev.pair_state, PairState::RequestedByPeer | PairState::RequestedByLocal) {
            widget::icon_tile(Icon::Phone, paint.warn(), 28.0)
        } else {
            container(widget::icon(Icon::Phone, 18.0, paint.fg_2())).center_x(28.0).center_y(28.0).into()
        }
    }

    /// The selected phone's header, its actions, battery and network.
    fn view_overview<'a>(&'a self, dev: &'a PhoneCardData, shell: &'a Shell<Message>) -> Vec<Element<'a, Message>> {
        let paint = shell.paint();
        let tint = if dev.connected { paint.acc_bg() } else { paint.fg_3() };
        let heading = column![
            row![text(dev.name.as_str(), TextStyle::T2), Self::device_status_badge(dev, shell)]
                .spacing(SP2)
                .align_y(Alignment::Center),
            text(Self::device_line(dev, shell), TextStyle::CALL).color(paint.fg_2()),
        ]
        .spacing(2);
        let mut sections: Vec<Element<'a, Message>> = vec![
            row![widget::icon_tile(Icon::Phone, tint, 44.0), heading].spacing(14).align_y(Alignment::Center).into(),
        ];
        if !dev.connected {
            return sections;
        }
        let action =
            |glyph, label, message| widget::glyph_button(paint, glyph, label, Tone::Tonal, Size::Small, Some(message));
        sections.push(
            row![
                action(Icon::Bell, shell.t("Знайти", "Ring"), Message::RingPhone(dev.id.clone())),
                action(Icon::Folder, shell.t("Файли телефону", "Phone files"), Message::BrowseFiles(dev.id.clone())),
                action(Icon::File, shell.t("Надіслати файли", "Send files"), Message::SendFiles(dev.id.clone())),
            ]
            .spacing(SP2)
            .wrap()
            .into(),
        );
        sections.push(self.view_tiles(dev, shell));
        sections
    }

    /// Battery, network, clipboard and screenshot tiles of a connected phone.
    fn view_tiles<'a>(&'a self, dev: &'a PhoneCardData, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let mut tiles = Vec::new();
        if let Some(battery) = &dev.battery {
            let charge = u8::try_from(battery.charge.clamp(0, 100)).unwrap_or(0);
            let low = battery.is_low || battery.charge <= 15;
            let color = if low {
                paint.danger()
            } else if battery.is_charging {
                paint.ok()
            } else {
                paint.acc_bg()
            };
            let detail = if battery.is_charging {
                shell.t("Заряджається", "Charging")
            } else if low {
                shell.t("Рекомендується підключити зарядний пристрій", "Low battery level")
            } else {
                shell.t("Працює від акумулятора", "Discharging")
            };
            tiles.push(
                widget::Glance::new(paint, widget::icon_tile(Icon::Phone, color, 28.0), shell.t("Заряд", "Battery"))
                    .headline(format!("{charge} %"))
                    .meter(f32::from(charge) / 100.0, color)
                    .detail(detail)
                    .build(),
            );
        }
        for (index, signal) in dev.signals.iter().enumerate() {
            let network = shell.t("Мережа", "Network");
            let title =
                if dev.signals.len() > 1 { format!("{network} · SIM {}", index + 1) } else { network.to_string() };
            let bars = u8::try_from(signal.strength.clamp(0, 4)).unwrap_or(0);
            tiles.push(
                widget::Glance::new(paint, widget::icon_tile(Icon::Link, paint.acc_bg(), 28.0), title)
                    .headline(signal.network_type.clone())
                    .aside(widget::signal_bars(paint, bars, 4))
                    .build(),
            );
        }
        if let Some((from_phone, at)) = dev.clipboard_sync {
            let direction = if from_phone {
                shell.t("З телефона", "From the phone")
            } else {
                shell.t("На телефон", "To the phone")
            };
            tiles.push(
                widget::Glance::new(
                    paint,
                    widget::icon_tile(Icon::Copy, paint.acc_bg(), 28.0),
                    shell.t("Буфер обміну", "Clipboard"),
                )
                .headline(direction)
                .detail(glide_sdk::i18n::ago(since(at), shell.lang()))
                .build(),
            );
        }
        let sending = self.panels.send_screenshots.unwrap_or(false);
        let state = if sending {
            shell.t("Надсилаються", "Being sent")
        } else {
            shell.t("Не надсилаються", "Not sent")
        };
        let last = dev.screenshot_sent.map(|at| {
            format!("{} — {}", shell.t("Останній", "Last one"), glide_sdk::i18n::ago(since(at), shell.lang()))
        });
        tiles.push(
            widget::Glance::new(
                paint,
                widget::icon_tile(Icon::File, paint.acc_bg(), 28.0),
                shell.t("Знімки екрана", "Screenshots"),
            )
            .headline(state)
            .detail(last.unwrap_or_else(|| shell.t("З теки «Зображення»", "From the Pictures folder").to_string()))
            .build(),
        );
        widget::grid(tiles, 2, SP3)
    }

    fn view_device_notifications<'a>(
        &'a self, dev: &'a PhoneCardData, shell: &'a Shell<Message>,
    ) -> Element<'a, Message> {
        let paint = shell.paint();
        let count = u32::try_from(dev.notifications.len()).unwrap_or(99);
        let mut notif_group = widget::Group::new(paint).title(shell.t("Сповіщення", "Notifications"));

        if dev.notifications.is_empty() {
            notif_group = notif_group.push(widget::empty_note(
                paint,
                Icon::Bell,
                shell.t("Немає нових сповіщень", "No active notifications"),
                shell.t(
                    "Нові сповіщення з вашого смартфона автоматично з'являться тут.",
                    "Notifications from your phone will appear here as they arrive.",
                ),
            ));
        } else {
            let header_suffix = row![
                widget::count_badge(paint, count),
                widget::compact_button(
                    paint,
                    shell.t("Очистити", "Clear all"),
                    Tone::Neutral,
                    Some(Message::ClearNotifications(dev.id.clone())),
                ),
            ]
            .spacing(SP2)
            .align_y(Alignment::Center);
            notif_group = notif_group.suffix(header_suffix);

            for n in &dev.notifications {
                let app_label = if n.app_name.is_empty() { "Phone" } else { n.app_name.as_str() };
                let title_line = if n.title.is_empty() {
                    app_label.to_string()
                } else if n.title == app_label {
                    n.title.clone()
                } else {
                    format!("{app_label} · {}", n.title)
                };
                let dismiss_label = shell.t("Закрити сповіщення", "Dismiss notification");
                // The picture the phone sent (a contact's avatar, else the app icon) rather
                // than a letter, the same image the desktop notification shows.
                let picture =
                    n.icon_path.as_deref().map(std::path::Path::new).filter(|path| path.is_file()).map_or_else(
                        || widget::letter_tile(paint, app_label, 28.0),
                        |path| widget::photo(path, 28.0, 8.0),
                    );
                let mut suffix = row![].spacing(SP2).align_y(Alignment::Center);
                if let Some(code) = crate::plugins::notifications::one_time_code(&format!("{} {}", n.title, n.body)) {
                    suffix = suffix.push(widget::compact_button(
                        paint,
                        shell.t("Скопіювати код", "Copy code"),
                        Tone::Tonal,
                        Some(Message::CopyCode(code)),
                    ));
                }
                if n.time > 0 {
                    suffix = suffix.push(text(clock(n.time), TextStyle::CAP).color(paint.fg_3()));
                }
                let notif_row: Element<'a, Message> = widget::ListRow::new(paint, title_line)
                    .prefix(picture)
                    .subtitle(n.body.as_str())
                    .suffix(suffix.push(widget::icon_button(
                        paint,
                        Icon::Close,
                        dismiss_label,
                        Some(Message::DismissNotification(dev.id.clone(), n.id.clone())),
                        false,
                    )))
                    .into();
                if n.request_reply_id.is_none() {
                    notif_group = notif_group.push(notif_row);
                    continue;
                }
                // The phone takes a reply to this one (a chat app's quick reply).
                let draft = self.reply_drafts.get(&n.id).map_or("", String::as_str);
                let id = n.id.clone();
                let reply = row![
                    widget::text_field(paint, shell.t("Відповідь", "Reply"), draft, move |v| {
                        Message::ReplyDraft(id.clone(), v)
                    }),
                    widget::compact_button(
                        paint,
                        shell.t("Надіслати", "Send"),
                        Tone::Tonal,
                        (dev.connected && !draft.trim().is_empty())
                            .then(|| Message::SendReply(dev.id.clone(), n.id.clone())),
                    ),
                ]
                .spacing(SP2)
                .align_y(Alignment::Center);
                notif_group = notif_group
                    .push(column![notif_row, container(reply).padding(Padding::from([0.0, 14.0]).bottom(10.0))]);
            }
        }

        notif_group.into()
    }

    /// Accept, confirm or cancel buttons for a device that is not paired yet.
    fn pair_actions<'a>(dev: &'a PhoneCardData, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let has_code = dev.verification_code.as_deref().is_some_and(|code| !code.is_empty());
        let mut actions = row![].spacing(SP2).align_y(Alignment::Center);
        match dev.pair_state {
            PairState::RequestedByPeer => {
                let accept = if has_code {
                    shell.t("Код збігається", "Codes match")
                } else {
                    shell.t("Прийняти", "Accept")
                };
                actions = actions.push(widget::compact_button(
                    paint,
                    accept,
                    Tone::Accent,
                    (dev.confirmation_sent != Some(true)).then(|| Message::Pair(dev.id.clone())),
                ));
            }
            PairState::RequestedByLocal if dev.confirmation_sent == Some(false) => {
                actions = actions.push(widget::compact_button(
                    paint,
                    shell.t("Код збігається", "Codes match"),
                    Tone::Accent,
                    Some(Message::Pair(dev.id.clone())),
                ));
            }
            PairState::RequestedByLocal => {}
            PairState::Unpaired | PairState::Paired => {
                return widget::compact_button(
                    paint,
                    shell.t("З'єднати", "Pair"),
                    Tone::Accent,
                    (!dev.update_required).then(|| Message::Pair(dev.id.clone())),
                );
            }
        }
        actions
            .push(widget::compact_button(
                paint,
                shell.t("Скасувати", "Cancel"),
                Tone::Neutral,
                Some(Message::Unpair(dev.id.clone())),
            ))
            .into()
    }

    /// A pairing request in progress: the device, the code to compare, and the answer buttons.
    fn view_request<'a>(dev: &'a PhoneCardData, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let mut body = column![].spacing(10);
        if let Some(code) = dev.verification_code.as_deref().filter(|code| !code.is_empty()) {
            let spaced = code.get(..4).zip(code.get(4..)).map_or_else(|| code.to_string(), |(a, b)| format!("{a} {b}"));
            body = body.push(text(spaced, TextStyle::T1)).push(
                text(
                    shell.t("Переконайтеся, що на телефоні той самий код", "Check that the phone shows the same code"),
                    TextStyle::CALL,
                )
                .color(paint.fg_2()),
            );
        }
        body = body.push(Self::pair_actions(dev, shell));
        let mut group = widget::Group::new(paint).title(shell.t("Запит на з'єднання", "Pairing request"));
        if let Some(left) = dev.pairing_left {
            let waits = match shell.lang() {
                Lang::Uk => format!("Чекає {left} с"),
                Lang::En => format!("Waiting {left} s"),
            };
            group = group.suffix(widget::badge(paint, waits, Severity::Warn));
        }
        group
            .push(
                widget::ListRow::new(paint, &dev.name)
                    .strong()
                    .prefix(Self::device_prefix(dev, paint))
                    .beside(Self::device_status_badge(dev, shell))
                    .subtitle(Self::device_line(dev, shell)),
            )
            .push(container(body).padding(Padding::from([10.0, 14.0])))
            .into()
    }

    /// Adding a device: requests in progress, devices found nearby, the paired ones.
    fn view_pairing<'a>(&'a self, shell: &'a Shell<Message>) -> Vec<Element<'a, Message>> {
        let paint = shell.paint();
        let mut sections = vec![page_title(
            shell.t("Додати пристрій", "Add a device"),
            shell.t(
                "Відкрийте Glide Phone або KDE Connect на телефоні в тій самій мережі Wi-Fi",
                "Open Glide Phone or KDE Connect on a phone on the same Wi-Fi network",
            ),
            paint,
        )];
        for dev in self
            .devices
            .iter()
            .filter(|d| matches!(d.pair_state, PairState::RequestedByPeer | PairState::RequestedByLocal))
        {
            sections.push(Self::view_request(dev, shell));
        }
        let mut found = widget::Group::new(paint)
            .title(shell.t("Знайдено в мережі", "Found on the network"))
            .description(shell.t(
                "Телефона немає в списку? Перевірте, що обидва пристрої в одній мережі і що мережа не ізолює клієнтів (гостьовий Wi-Fi часто ізолює).",
                "Phone not listed? Check that both are on the same network and that it doesn't isolate clients (guest Wi-Fi often does).",
            ))
            .stacked_header(true);
        let mut any = false;
        for dev in self.devices.iter().filter(|d| d.pair_state == PairState::Unpaired) {
            any = true;
            found = found.push(
                widget::ListRow::new(paint, &dev.name)
                    .strong()
                    .prefix(Self::device_prefix(dev, paint))
                    .beside(Self::device_status_badge(dev, shell))
                    .subtitle(Self::device_subtitle(dev, shell))
                    .suffix(Self::pair_actions(dev, shell)),
            );
        }
        if !any {
            found = found.push(widget::empty_note(
                paint,
                Icon::Phone,
                shell.t("Не знайдено пристроїв поблизу", "No nearby devices found"),
                shell.t(
                    "Переконайтеся, що ваш телефон підключено до тієї ж Wi-Fi мережі з відкритим додатком KDE Connect.",
                    "Make sure your phone is on the same Wi-Fi network with the KDE Connect app open.",
                ),
            ));
        }
        sections.push(found.into());
        let mut paired = widget::Group::new(paint).title(shell.t("Сполучені пристрої", "Paired devices"));
        let mut any = false;
        for dev in self.devices.iter().filter(|d| d.pair_state == PairState::Paired) {
            any = true;
            paired = paired.push(
                widget::ListRow::new(paint, &dev.name)
                    .strong()
                    .prefix(Self::device_prefix(dev, paint))
                    .beside(Self::device_status_badge(dev, shell))
                    .subtitle(Self::device_subtitle(dev, shell))
                    .suffix(widget::compact_button(
                        paint,
                        shell.t("Від'єднати", "Unpair"),
                        Tone::Neutral,
                        Some(Message::Unpair(dev.id.clone())),
                    ))
                    .on_press(Message::SelectDevice(dev.id.clone())),
            );
        }
        if any {
            sections.push(paired.into());
        }
        sections.push(crate::panels::computer_group(&self.panels, shell));
        sections
    }

    /// Devices with their status, adding one, the selected phone's pages, and settings.
    fn view_sidebar<'a>(
        &'a self, current: Option<&'a PhoneCardData>, page: Page, shell: &'a Shell<Message>,
    ) -> Element<'a, Message> {
        let paint = shell.paint();
        let mut nav = column![widget::section_title(paint, shell.t("Пристрої", "Devices"), false)].spacing(2);
        for dev in self.devices.iter().filter(|d| d.pair_state == PairState::Paired) {
            let status = match (dev.connected, &dev.battery) {
                (true, Some(battery)) => format!("{} %", battery.charge),
                (true, None) => shell.t("Підключено", "Connected").to_string(),
                (false, _) => shell.t("Офлайн", "Offline").to_string(),
            };
            let tint = if dev.connected { paint.acc_bg() } else { paint.fg_3() };
            nav = nav.push(
                widget::SidebarItem::new(paint, &dev.name)
                    .leading(widget::icon_tile(Icon::Phone, tint, 22.0))
                    .accessory(text(status, TextStyle::CAP).color(paint.fg_2()))
                    .hovered(current.is_some_and(|c| c.id == dev.id))
                    .on_press(Some(Message::SelectDevice(dev.id.clone()))),
            );
        }
        let requests = self.devices.iter().filter(|d| d.pair_state == PairState::RequestedByPeer).count();
        nav = nav.push(
            widget::SidebarItem::new(paint, shell.t("Додати пристрій", "Add a device"))
                .glyph(Icon::Plus)
                .count(requests)
                .selected(page == Page::Pairing)
                .current(page == Page::Pairing)
                .on_press(Some(Message::Open(Page::Pairing))),
        );
        if let Some(dev) = current {
            nav = nav.push(Space::new().height(SP3)).push(widget::section_title(paint, &dev.name, false));
            for (label, target) in [
                (shell.t("Огляд", "Overview"), Page::Overview),
                (shell.t("Повідомлення", "Messages"), Page::Messages),
                (shell.t("Керування телефоном", "Phone control"), Page::Control),
                (shell.t("Команди й дії", "Commands and actions"), Page::Commands),
            ] {
                let unread = if target == Page::Messages { self.panels.unread() } else { 0 };
                nav = nav.push(
                    widget::SidebarItem::new(paint, label)
                        .count(unread)
                        .selected(page == target)
                        .current(page == target)
                        .on_press(Some(Message::Open(target))),
                );
            }
        }
        let settings = widget::SidebarItem::new(paint, shell.t("Налаштування", "Settings"))
            .on_press(Some(Message::Open(Page::Pairing)));
        widget::pane(
            paint.sidebar_bg(),
            0.0,
            column![
                widget::scrollable(paint, container(nav).padding(SP2)).height(Fill),
                container(settings).padding(SP2)
            ],
        )
        .width(232.0)
        .into()
    }
}

impl App for PhoneApp {
    type Message = Message;

    fn new(_shell: &mut Shell<Message>) -> (Self, Task<Message>) {
        (
            Self {
                devices: Vec::new(),
                selected: None,
                page: Page::default(),
                ringing_local: false,
                refreshing: false,
                panels: crate::panels::Panels::default(),
                reply_drafts: std::collections::HashMap::new(),
            },
            Task::none(),
        )
    }

    fn title(&self, shell: &Shell<Message>) -> String {
        shell.t("Підключення телефону", "Phone Link").into()
    }

    fn subscription(&self) -> Subscription<Message> {
        glide_sdk::iced::time::every(Duration::from_millis(500)).map(|_| Message::Refresh)
    }

    fn update(&mut self, message: Message, shell: &mut Shell<Message>) -> Task<Message> {
        match message {
            Message::SelectDevice(id) => self.select(id),
            Message::Open(page) => self.page = page,
            Message::ReplyDraft(notification, text) => _ = self.reply_drafts.insert(notification, text),
            Message::SendReply(device, notification) => self.send_reply(&device, &notification, shell),
            Message::MuteCall(device) => Self::mute_call(&device, shell),
            Message::CopyCode(code) => {
                let copied = copy_text(&code);
                shell.toast(if copied {
                    shell.t("Код скопійовано", "Code copied")
                } else {
                    shell.t("Не вдалося скопіювати: потрібен wl-copy", "Couldn't copy: wl-copy is needed")
                });
            }
            Message::Pair(id) => self.pair(&id, shell),
            Message::Unpair(id) => {
                if let Some(proxy) = get_proxy() {
                    let _ = proxy.reject_pair(&id);
                } else if let Some(m) = global_manager() {
                    let mut mgr = m.try_lock();
                    if let Ok(ref mut guard) = mgr {
                        let _ = guard.reject_pair(&id);
                    }
                }
                shell.toast(shell.t("Пристрій відключено", "Device unpaired"));
            }
            Message::RingPhone(id) => {
                if let Some(proxy) = get_proxy() {
                    let _ = proxy.ring_phone(&id);
                } else if let Some(m) = global_manager() {
                    let mgr = m.try_lock();
                    if let Ok(ref guard) = mgr {
                        let _ = guard.ring_phone(&id);
                    }
                }
                let text = shell.t("Сигнал надіслано на телефон", "Ringing phone...");
                shell.toast(text);
            }
            Message::StopAlarm => {
                self.ringing_local = false;
                if let Some(proxy) = get_proxy() {
                    let _ = proxy.stop_alarm("");
                } else if let Some(m) = global_manager() {
                    let mut mgr = m.try_lock();
                    if let Ok(ref mut guard) = mgr {
                        let ids: Vec<String> = guard.devices.keys().cloned().collect();
                        for id in ids {
                            guard.stop_alarm(&id);
                        }
                    }
                }
                shell.toast(shell.t("Сигнал зупинено", "Alarm stopped"));
            }
            Message::DismissNotification(dev_id, notif_id) => {
                if let Some(dev) = self.devices.iter_mut().find(|d| d.id == dev_id) {
                    dev.notifications.retain(|n| n.id != notif_id);
                }
                if let Some(proxy) = get_proxy() {
                    let _ = proxy.dismiss_notification(&dev_id, &notif_id);
                } else if let Some(m) = global_manager() {
                    let mut mgr = m.try_lock();
                    if let Ok(ref mut guard) = mgr {
                        let _ = guard.dismiss_notification(&dev_id, &notif_id);
                    }
                }
            }
            Message::ClearNotifications(dev_id) => self.clear_notifications(&dev_id),
            Message::SendFiles(id) => return Self::choose_files(id, shell),
            Message::BrowseFiles(id) => {
                let asked = if let Some(proxy) = get_proxy() {
                    proxy.browse_phone(&id).unwrap_or(false)
                } else {
                    global_manager().and_then(|m| m.try_lock().ok()).is_some_and(|mut g| g.browse_phone(&id).is_ok())
                };
                if !asked {
                    shell.toast(shell.t("Телефон недоступний", "The phone is not reachable"));
                }
            }
            Message::FilesChosen(id, paths) => Self::send_files(&id, paths, shell),
            Message::Panel(message) => return self.panels.update(message),
            Message::Refresh => {
                if !std::mem::replace(&mut self.refreshing, true) {
                    return Task::perform(off_thread(snapshot), Message::Loaded);
                }
            }
            Message::Loaded(state) => self.apply_state(state.flatten(), shell),
        }
        Task::none()
    }

    fn view<'a>(&'a self, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let current = self.current();
        let page = if current.is_some() { self.page } else { Page::Pairing };

        let mut list_col = column![].spacing(SP4);
        if self.ringing_local {
            list_col = list_col.push(Self::view_alarm_banner(shell));
        }
        if page != Page::Messages {
            list_col = list_col.extend(self.view_call_banners(false, shell));
        }
        let sections = match (page, current) {
            (Page::Overview, Some(dev)) => {
                let mut sections = self.view_overview(dev, shell);
                sections.push(self.view_device_notifications(dev, shell));
                sections.extend(self.panels.overview(shell));
                sections
            }
            (Page::Messages, Some(dev)) => {
                let mut sections =
                    vec![page_title(shell.t("Повідомлення", "Messages"), format!("SMS · {}", dev.name), paint)];
                sections.extend(self.view_call_banners(true, shell));
                sections.push(crate::panels::messages_group(&self.panels, shell));
                sections.push(
                    text(
                        shell.t(
                            "Лише SMS, без MMS. Імена беруться з контактів телефону, коли передачу контактів увімкнено.",
                            "SMS only, no MMS. Names come from the phone's contacts when contact sharing is on.",
                        ),
                        TextStyle::CAP,
                    )
                    .color(paint.fg_3())
                    .into(),
                );
                sections
            }
            (Page::Control, Some(dev)) => {
                let note = match shell.lang() {
                    Lang::Uk => format!("Миша, клавіатура й дії {} з цього комп’ютера", dev.name),
                    Lang::En => format!("Mouse, keyboard and actions of {} from this computer", dev.name),
                };
                let mut sections = vec![page_title(shell.t("Керування телефоном", "Phone control"), note, paint)];
                if !dev.connected {
                    sections.push(widget::empty_note(
                        paint,
                        Icon::Phone,
                        shell.t("Телефон не в мережі", "The phone is offline"),
                        shell.t(
                            "Керувати можна, коли телефон підключено.",
                            "Control works while the phone is connected.",
                        ),
                    ));
                }
                sections.extend(self.panels.control(shell));
                sections
            }
            (Page::Commands, Some(_)) => vec![
                page_title(
                    shell.t("Команди й дії", "Commands and actions"),
                    shell.t("Телефон запускає їх на цьому комп’ютері", "The phone runs them on this computer"),
                    paint,
                ),
                crate::panels::commands_group(&self.panels, shell),
            ],
            _ => self.view_pairing(shell),
        };
        list_col = list_col.extend(sections);

        let clamp =
            container(list_col.max_width(760.0)).padding(Padding::from([24.0, 32.0]).bottom(48.0)).center_x(Fill);
        let content = widget::pane(paint.win_bg(), 0.0, widget::overlay_scrollable(paint, clamp).height(Fill));
        row![self.view_sidebar(current, page, shell), widget::vertical_separator(paint), content].into()
    }
}

/// A page's heading and the line under it.
fn page_title<'a>(title: &'a str, note: impl Into<String>, paint: &Paint) -> Element<'a, Message> {
    column![text(title, TextStyle::T2), text(note.into(), TextStyle::CALL).color(paint.fg_2())].spacing(2).into()
}

/// Seconds since a moment (seconds since the epoch), never negative.
fn since(at: u64) -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |now| now.as_secs().saturating_sub(at))
}

/// "14:31" today, "05.12" on another day (local time).
fn clock(millis: i64) -> String {
    let seconds = u64::try_from(millis / 1000).unwrap_or(0);
    let (Some(then), Some(today)) = (glide_config::local_time_at(seconds), glide_config::local_time()) else {
        return String::new();
    };
    if (then.year, then.month, then.day) == (today.year, today.month, today.day) {
        format!("{:02}:{:02}", then.hour, then.minute)
    } else {
        format!("{:02}.{:02}", then.day, then.month)
    }
}

/// Puts text on this computer's clipboard with wl-copy; the text goes through stdin, so it
/// never shows in the process list.
fn copy_text(text: &str) -> bool {
    use std::io::Write as _;
    let Ok(mut child) = std::process::Command::new("wl-copy")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    let written = child.stdin.take().is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
    // wl-copy forks to keep serving the clipboard; the parent exits once stdin is closed.
    child.wait().is_ok_and(|status| status.success()) && written
}
