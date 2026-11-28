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
}

pub struct PhoneApp {
    pub devices: Vec<PhoneCardData>,
    pub selected: Option<String>,
    pub ringing_local: bool,
    refreshing: bool,
    pub panels: crate::panels::Panels,
}

#[derive(Debug, Clone)]
pub enum Message {
    SelectDevice(String),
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
            self.panels.reachable = self
                .devices
                .iter()
                .filter(|d| d.connected && d.pair_state == PairState::Paired)
                .map(|d| d.id.clone())
                .collect();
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

    fn device_subtitle(dev: &PhoneCardData, shell: &Shell<Message>) -> String {
        let kind_label = match dev.device_type {
            DeviceType::Phone => shell.t("Смартфон", "Smartphone"),
            DeviceType::Tablet => shell.t("Планшет", "Tablet"),
            DeviceType::Laptop => shell.t("Ноутбук", "Laptop"),
            DeviceType::Desktop => shell.t("Комп'ютер", "Desktop"),
            DeviceType::Tv => shell.t("Телевізор", "TV"),
            DeviceType::Unknown => shell.t("Пристрій", "Device"),
        };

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
        } else {
            kind_label.to_string()
        }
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

    fn view_paired_device<'a>(dev: &'a PhoneCardData, shell: &'a Shell<Message>) -> Vec<Element<'a, Message>> {
        let paint = shell.paint();
        let mut actions = row![].spacing(SP2).align_y(Alignment::Center);

        if dev.connected {
            actions = actions.push(widget::glyph_button(
                paint,
                Icon::Folder,
                shell.t("Файли телефону", "Phone files"),
                Tone::Tonal,
                Size::Small,
                Some(Message::BrowseFiles(dev.id.clone())),
            ));
            actions = actions.push(widget::glyph_button(
                paint,
                Icon::File,
                shell.t("Надіслати файли", "Send files"),
                Tone::Tonal,
                Size::Small,
                Some(Message::SendFiles(dev.id.clone())),
            ));
            actions = actions.push(widget::glyph_button(
                paint,
                Icon::Bell,
                shell.t("Знайти", "Ring"),
                Tone::Tonal,
                Size::Small,
                Some(Message::RingPhone(dev.id.clone())),
            ));
        }
        actions = actions.push(widget::compact_button(
            paint,
            shell.t("Від'єднати", "Unpair"),
            Tone::Neutral,
            Some(Message::Unpair(dev.id.clone())),
        ));

        let main_row: Element<'a, Message> = widget::ListRow::new(paint, &dev.name)
            .strong()
            .prefix(Self::device_prefix(dev, paint))
            .beside(Self::device_status_badge(dev, shell))
            .subtitle(Self::device_subtitle(dev, shell))
            .suffix(actions)
            .into();

        let mut rows = vec![main_row];

        if let Some(battery) = &dev.battery {
            let clamped = u8::try_from(battery.charge.clamp(0, 100)).unwrap_or(0);
            let ratio = f32::from(clamped) / 100.0;
            let (batt_sev, batt_color) = if battery.is_low || battery.charge <= 15 {
                (Severity::Danger, paint.danger())
            } else if battery.is_charging {
                (Severity::Ok, paint.ok())
            } else {
                (Severity::Neutral, paint.acc_bg())
            };
            let charge_str =
                if battery.is_charging { format!("{}% ⚡", battery.charge) } else { format!("{}%", battery.charge) };
            let batt_sub = if battery.is_charging {
                shell.t("Підключено до живлення", "Plugged in and charging")
            } else if battery.is_low || battery.charge <= 15 {
                shell.t("Рекомендується підключити зарядний пристрій", "Low battery level")
            } else {
                shell.t("Працює від акумулятора", "Discharging")
            };
            let bar_and_badge = row![
                container(widget::usage_bar(paint, &[(ratio, batt_color)], 6.0)).width(120.0),
                widget::badge(paint, charge_str, batt_sev),
            ]
            .spacing(SP2)
            .align_y(Alignment::Center);

            let batt_row: Element<'a, Message> = widget::ListRow::new(paint, shell.t("Заряд батареї", "Battery"))
                .subtitle(batt_sub)
                .suffix(bar_and_badge)
                .into();
            rows.push(batt_row);
        }

        let mut group = widget::Group::new(paint).title(shell.t("Підключений пристрій", "Connected Device"));
        for r in rows {
            group = group.push(r);
        }

        vec![group.into(), Self::view_device_notifications(dev, shell)]
    }

    fn view_device_notifications<'a>(dev: &'a PhoneCardData, shell: &'a Shell<Message>) -> Element<'a, Message> {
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
                let notif_row: Element<'a, Message> = widget::ListRow::new(paint, title_line)
                    .prefix(picture)
                    .subtitle(n.body.as_str())
                    .suffix(widget::icon_button(
                        paint,
                        Icon::Close,
                        dismiss_label,
                        Some(Message::DismissNotification(dev.id.clone(), n.id.clone())),
                        false,
                    ))
                    .into();
                notif_group = notif_group.push(notif_row);
            }
        }

        notif_group.into()
    }

    fn view_available_device_row<'a>(dev: &'a PhoneCardData, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let mut actions = row![].spacing(SP2).align_y(Alignment::Center);
        match dev.pair_state {
            PairState::RequestedByPeer => {
                actions = actions.push(widget::compact_button(
                    paint,
                    shell.t("Прийняти", "Accept"),
                    Tone::Accent,
                    (dev.confirmation_sent != Some(true)).then(|| Message::Pair(dev.id.clone())),
                ));
                actions = actions.push(widget::compact_button(
                    paint,
                    shell.t("Відхилити", "Reject"),
                    Tone::Neutral,
                    Some(Message::Unpair(dev.id.clone())),
                ));
            }
            PairState::RequestedByLocal => {
                if dev.confirmation_sent == Some(false) {
                    actions = actions.push(widget::compact_button(
                        paint,
                        shell.t("Код збігається", "Codes match"),
                        Tone::Accent,
                        Some(Message::Pair(dev.id.clone())),
                    ));
                }
                actions = actions.push(widget::compact_button(
                    paint,
                    shell.t("Скасувати", "Cancel"),
                    Tone::Neutral,
                    Some(Message::Unpair(dev.id.clone())),
                ));
            }
            PairState::Unpaired | PairState::Paired => {
                actions = actions.push(widget::compact_button(
                    paint,
                    shell.t("З'єднати", "Pair"),
                    Tone::Accent,
                    (!dev.update_required).then(|| Message::Pair(dev.id.clone())),
                ));
            }
        }

        widget::ListRow::new(paint, &dev.name)
            .strong()
            .prefix(Self::device_prefix(dev, paint))
            .beside(Self::device_status_badge(dev, shell))
            .subtitle(Self::device_subtitle(dev, shell))
            .suffix(actions)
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
                ringing_local: false,
                refreshing: false,
                panels: crate::panels::Panels::default(),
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
            Message::SelectDevice(id) => {
                self.selected = Some(id);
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
            Message::ClearNotifications(dev_id) => {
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
                        let _ = proxy.dismiss_notification(&dev_id, &notif_id);
                    } else if let Some(m) = global_manager() {
                        let mut mgr = m.try_lock();
                        if let Ok(ref mut guard) = mgr {
                            let _ = guard.dismiss_notification(&dev_id, &notif_id);
                        }
                    }
                }
            }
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

        let header = widget::page_header(
            paint,
            widget::icon_tile(Icon::Phone, paint.acc_bg(), 44.0),
            Some(shell.t("ПРИСТРОЇ", "DEVICES")),
            shell.t("Підключення телефону", "Phone Link"),
            Some(shell.t(
                "Синхронізація батареї, сповіщень, кодів 2FA та пошук пристроїв у локальній мережі",
                "Battery sync, notifications, 2FA auto-copy, and Find My Device over LAN",
            )),
            None,
        );

        let mut list_col = column![header].spacing(SP4);

        if self.ringing_local {
            list_col = list_col.push(Self::view_alarm_banner(shell));
        }

        if self.devices.is_empty() {
            let empty = widget::empty_note(
                paint,
                Icon::Phone,
                shell.t("Не знайдено пристроїв поблизу", "No nearby devices found"),
                shell.t(
                    "Переконайтеся, що ваш телефон підключено до тієї ж Wi-Fi мережі з відкритим додатком KDE Connect.",
                    "Make sure your phone is on the same Wi-Fi network with the KDE Connect app open.",
                ),
            );
            list_col = list_col.push(widget::Group::new(paint).title(shell.t("Пристрої", "Devices")).push(empty));
        } else {
            let (paired, available): (Vec<&PhoneCardData>, Vec<&PhoneCardData>) =
                self.devices.iter().partition(|d| d.pair_state == PairState::Paired);

            for dev in paired {
                for section in Self::view_paired_device(dev, shell) {
                    list_col = list_col.push(section);
                }
            }

            if !available.is_empty() {
                let mut avail_group = widget::Group::new(paint)
                    .title(shell.t("Доступні пристрої", "Available Devices"))
                    .description(shell.t(
                        "Пристрої KDE Connect, виявлені у вашій локальній мережі",
                        "KDE Connect devices discovered on your local network",
                    ));
                for dev in available {
                    avail_group = avail_group.push(Self::view_available_device_row(dev, shell));
                }
                list_col = list_col.push(avail_group);
            }
        }

        for section in self.panels.view(shell) {
            list_col = list_col.push(section);
        }

        let clamp =
            container(list_col.max_width(720.0)).padding(Padding::from([24.0, 32.0]).bottom(48.0)).center_x(Fill);
        widget::pane(paint.win_bg(), 0.0, widget::overlay_scrollable(paint, clamp).height(Fill)).into()
    }
}
