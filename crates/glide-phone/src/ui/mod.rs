mod backend;
mod overview;
mod pairing;
mod sidebar;

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use glide_sdk::chooser::{self, Ask, Chosen, Purpose};
use glide_sdk::iced::widget::{column, row};
use glide_sdk::prelude::*;
use glide_sdk::widget::Icon;

pub(crate) use self::backend::{PhoneInput, ask, send_input};
use self::backend::{changes, copy_text, off_thread, snapshot};
pub use self::backend::{global_manager, set_global_manager};
use crate::panels;
use crate::plugins::battery::BatteryState;
use crate::plugins::connectivity::Signal;
use crate::plugins::notifications::ActiveNotification;
use crate::plugins::sms::Inbox;
use crate::plugins::telephony::Call;
use crate::protocol::identity::DeviceType;
use crate::protocol::pair::PairState;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[expect(clippy::struct_excessive_bools, reason = "the fields of a device in ListDevicesJson")]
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
    pub signals: Vec<Signal>,
    #[serde(default)]
    pub keyboard_off: bool,
    /// A call ringing or running on the phone.
    #[serde(default)]
    pub call: Option<Call>,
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
    /// The phone is connected and calls a number when asked.
    #[serde(default)]
    pub can_dial: bool,
    /// The phone is connected and sends text messages when asked.
    #[serde(default)]
    pub can_sms: bool,
}

pub struct PhoneApp {
    pub devices: Vec<PhoneCardData>,
    pub selected: Option<String>,
    pub page: Page,
    pub ringing_local: bool,
    refreshing: bool,
    refresh_again: bool,
    sms_version: Option<u64>,
    pub panels: panels::Panels,
    /// Replies being written, by notification id.
    reply_drafts: HashMap<String, String>,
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
    FilesChosen(String, Vec<PathBuf>),
    Panel(panels::PanelMessage),
    Refresh,
    Loaded(Box<Option<Option<State>>>),
}

/// Everything the window shows, read from the daemon whenever it changed.
#[derive(Debug, Clone, Default)]
pub struct State {
    pub cards: Vec<PhoneCardData>,
    pub ringing: bool,
    pub commands: Vec<panels::CommandRow>,
    pub setup_requested: bool,
    /// (device, number) of a message to start.
    pub compose: Option<(String, String)>,
    pub phone_media: panels::PhoneMedia,
    pub phone_volumes: panels::PhoneVolumes,
    pub phone_actions: panels::PhoneActions,
    pub sms: Option<HashMap<String, Inbox>>,
    pub sms_version: Option<u64>,
}

const SLOW_REFRESH: Duration = Duration::from_secs(30);

impl PhoneApp {
    fn shown_page(&self) -> Page {
        if self.current().is_some() { self.page } else { Page::Pairing }
    }

    fn refresh(&mut self) -> Task<Message> {
        if std::mem::replace(&mut self.refreshing, true) {
            self.refresh_again = true;
            return Task::none();
        }
        let (searching, known_sms) = (self.shown_page() == Page::Pairing, self.sms_version);
        Task::perform(off_thread(move || snapshot(searching, known_sms)), |state| Message::Loaded(Box::new(state)))
    }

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
            self.panels.close_thread();
        }
        self.selected = Some(id);
        self.panels.device = self.current().filter(|d| d.connected).map(|d| d.id.clone());
        if self.page == Page::Pairing {
            self.page = Page::Overview;
        }
    }

    fn compose_sms(&mut self, device: String, number: String, shell: &mut Shell<Message>) {
        self.select(device.clone());
        if self.panels.device == Some(device) {
            self.page = Page::Messages;
            self.panels.compose(number);
        } else {
            shell.toast(shell.t("Телефон недоступний", "The phone is not reachable"));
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
            let _ = ask(
                |p| p.dismiss_notification(dev_id, &notif_id),
                |m| m.dismiss_notification(dev_id, &notif_id).is_some(),
            );
        }
    }

    fn mute_call(device: &str, shell: &mut Shell<Message>) {
        let muted = ask(|p| p.mute_call(device), |m| m.mute_call(device)).unwrap_or(false);
        if !muted {
            shell.toast(shell.t("Телефон недоступний", "The phone is not reachable"));
        }
    }

    fn send_reply(&mut self, device: &str, notification: &str, shell: &mut Shell<Message>) {
        let text = self.reply_drafts.remove(notification).unwrap_or_default();
        let sent = ask(
            |p| p.reply_notification(device, notification, &text),
            |m| m.reply_to_notification(device, notification, &text),
        )
        .unwrap_or(false);
        if sent {
            shell.toast(shell.t("Відповідь надіслано", "Reply sent"));
        } else {
            self.reply_drafts.insert(notification.to_string(), text);
            shell.toast(shell.t("Не вдалося надіслати відповідь", "Couldn't send the reply"));
        }
    }

    fn pair(&self, id: &str, shell: &mut Shell<Message>) {
        let accepted = ask(|p| p.accept_pair(id), |m| m.accept_pair(id, String::new()).is_ok()).unwrap_or(false);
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
            if let Some(sms) = state.sms {
                self.panels.sms = sms;
            }
            self.sms_version = state.sms_version;
            self.panels.device_names = self.devices.iter().map(|d| (d.id.clone(), d.name.clone())).collect();
            self.panels.device = self.current().filter(|d| d.connected).map(|d| d.id.clone());
            self.panels.keyboard_off =
                self.devices.iter().filter(|d| d.connected).map(|d| (d.id.clone(), d.keyboard_off)).collect();
            if let Some((device, number)) = state.compose {
                self.compose_sms(device, number, shell);
            }
            self.panels.refreshed();
            if state.setup_requested {
                shell.toast(shell.t("Телефон просить налаштувати команди", "The phone asks to set up commands"));
            }
        }
    }

    fn choose_files(id: String, shell: &Shell<Message>) -> Task<Message> {
        let ask = Ask {
            purpose: Purpose::Open,
            title: shell.t("Надіслати на телефон", "Send to phone").into(),
            accept: shell.t("Надіслати", "Send").into(),
            name: None,
            folder: None,
        };
        let chosen = chooser::spawn(ask);
        Task::perform(
            async move {
                match chosen.await {
                    Ok(Chosen::Paths(paths)) => paths,
                    _ => Vec::new(),
                }
            },
            move |paths| Message::FilesChosen(id, paths),
        )
    }

    fn send_files(id: &str, paths: Vec<PathBuf>, shell: &mut Shell<Message>) {
        if paths.is_empty() {
            return;
        }
        let as_strings: Vec<String> = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        let started = ask(|p| p.share_files(id, as_strings), |m| m.share_files(id, paths).is_ok()).unwrap_or(false);
        let text = if started {
            shell.t("Надсилання розпочато", "Sending…")
        } else {
            shell.t("Телефон недоступний", "The phone is not reachable")
        };
        shell.toast(text);
    }

    fn view_messages<'a>(&'a self, dev: &'a PhoneCardData, shell: &'a Shell<Message>) -> Vec<Element<'a, Message>> {
        let paint = shell.paint();
        let mut sections = vec![page_title(shell.t("Повідомлення", "Messages"), format!("SMS · {}", dev.name), paint)];
        sections.extend(self.view_call_banners(true, shell));
        sections.push(panels::messages_group(&self.panels, shell));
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

    fn view_control<'a>(&'a self, dev: &'a PhoneCardData, shell: &'a Shell<Message>) -> Vec<Element<'a, Message>> {
        let paint = shell.paint();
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
                shell.t("Керувати можна, коли телефон підключено.", "Control works while the phone is connected."),
            ));
        }
        sections.extend(self.panels.control(shell));
        sections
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
                refresh_again: false,
                sms_version: None,
                panels: panels::Panels::default(),
                reply_drafts: HashMap::new(),
            },
            Task::none(),
        )
    }

    fn title(&self, shell: &Shell<Message>) -> String {
        shell.t("Підключення телефону", "Phone Link").into()
    }

    fn subscription(&self) -> Subscription<Message> {
        let counting_down = self.devices.iter().any(|device| device.pairing_left.is_some());
        let tick = if counting_down { Duration::from_secs(1) } else { SLOW_REFRESH };
        Subscription::batch([
            Subscription::run(changes).map(|()| Message::Refresh),
            glide_sdk::iced::time::every(tick).map(|_| Message::Refresh),
        ])
    }

    fn update(&mut self, message: Message, shell: &mut Shell<Message>) -> Task<Message> {
        match message {
            Message::SelectDevice(id) => self.select(id),
            Message::Open(page) => {
                self.page = page;
                if page == Page::Pairing {
                    return self.refresh();
                }
            }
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
                let _ = ask(|p| p.reject_pair(&id), |m| m.reject_pair(&id).is_ok());
                shell.toast(shell.t("Пристрій відключено", "Device unpaired"));
            }
            Message::RingPhone(id) => {
                let _ = ask(|p| p.ring_phone(&id), |m| m.ring_phone(&id).is_ok());
                let text = shell.t("Сигнал надіслано на телефон", "Ringing phone...");
                shell.toast(text);
            }
            Message::StopAlarm => {
                self.ringing_local = false;
                let _ = ask(
                    |p| p.stop_alarm(""),
                    |m| {
                        let ids: Vec<String> = m.devices.keys().cloned().collect();
                        for id in ids {
                            m.stop_alarm(&id);
                        }
                        true
                    },
                );
                shell.toast(shell.t("Сигнал зупинено", "Alarm stopped"));
            }
            Message::DismissNotification(dev_id, notif_id) => {
                if let Some(dev) = self.devices.iter_mut().find(|d| d.id == dev_id) {
                    dev.notifications.retain(|n| n.id != notif_id);
                }
                let _ = ask(
                    |p| p.dismiss_notification(&dev_id, &notif_id),
                    |m| m.dismiss_notification(&dev_id, &notif_id).is_some(),
                );
            }
            Message::ClearNotifications(dev_id) => self.clear_notifications(&dev_id),
            Message::SendFiles(id) => return Self::choose_files(id, shell),
            Message::BrowseFiles(id) => {
                let asked = ask(|p| p.browse_phone(&id), |m| m.browse_phone(&id).is_ok()).unwrap_or(false);
                if !asked {
                    shell.toast(shell.t("Телефон недоступний", "The phone is not reachable"));
                }
            }
            Message::FilesChosen(id, paths) => Self::send_files(&id, paths, shell),
            Message::Panel(message) => return self.panels.update(message),
            Message::Refresh => return self.refresh(),
            Message::Loaded(state) => {
                self.apply_state(state.flatten(), shell);
                if std::mem::take(&mut self.refresh_again) {
                    return self.refresh();
                }
            }
        }
        Task::none()
    }

    fn view<'a>(&'a self, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let current = self.current();
        let page = self.shown_page();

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
            (Page::Messages, Some(dev)) => self.view_messages(dev, shell),
            (Page::Control, Some(dev)) => self.view_control(dev, shell),
            (Page::Commands, Some(_)) => vec![
                page_title(
                    shell.t("Команди й дії", "Commands and actions"),
                    shell.t("Телефон запускає їх на цьому комп’ютері", "The phone runs them on this computer"),
                    paint,
                ),
                panels::commands_group(&self.panels, shell),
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
