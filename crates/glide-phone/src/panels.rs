//! Window sections for the features beyond the device cards.

use std::collections::BTreeMap;

use glide_sdk::iced::widget::{column, row};
use glide_sdk::prelude::*;
use glide_sdk::widget::{Icon, Tone};

use crate::plugins::runcommand::Command;
use crate::ui::{Message, global_manager, proxy};

pub type PhoneMedia = std::collections::HashMap<String, BTreeMap<String, crate::plugins::remote_media::RemotePlayer>>;
pub type PhoneVolumes = std::collections::HashMap<String, Vec<crate::plugins::phone_volume::PhoneSink>>;
pub type PhoneActions = std::collections::HashMap<String, Vec<crate::plugins::runcommand::PhoneAction>>;

/// State of the feature sections.
#[derive(Debug, Default)]
pub struct Panels {
    pub commands: Vec<CommandRow>,
    pub phone_media: PhoneMedia,
    pub phone_volumes: PhoneVolumes,
    pub phone_actions: PhoneActions,
    pub device_names: std::collections::HashMap<String, String>,
    /// The phone picked in the sidebar, while it is paired and connected.
    pub device: Option<String>,
    pad_down: bool,
    pad_last: Option<glide_sdk::iced::Point>,
    pad_travel: f32,
    pub typed: String,
    pub share_draft: String,
    pub sms: std::collections::HashMap<String, crate::plugins::sms::Inbox>,
    pub keyboard_off: std::collections::HashMap<String, bool>,
    /// Contact names of the shown phone, by number key (refreshed with the state).
    pub names: std::collections::HashMap<String, String>,
    /// Phones whose conversations were already asked for in this window.
    sms_asked: std::collections::HashSet<String>,
    pub open_thread: Option<i64>,
    pub sms_draft: String,
    pub draft_name: String,
    pub draft_command: String,
    /// Where the cursor goes over to the phone ("" = off); read from the daemon once.
    pub share_edge: Option<String>,
    /// Whether phones may browse this computer's files; read from the daemon once.
    pub files_allowed: Option<bool>,
    /// Whether new screenshots go to the phones; read from the daemon once.
    pub send_screenshots: Option<bool>,
    /// This computer's name as the phones see it; read from the daemon once.
    pub computer_name: Option<String>,
    /// Whether the daemon starts at login; read once.
    pub autostart: Option<bool>,
}

#[derive(Debug, Clone)]
pub enum PanelMessage {
    CommandName(String),
    CommandLine(String),
    AddCommand,
    RemoveCommand(String),
    /// (device, player, action)
    PhoneMedia(String, String, &'static str),
    PadPress,
    PadRelease,
    PadRight,
    PadMove(glide_sdk::iced::Point),
    PadScroll(glide_sdk::iced::mouse::ScrollDelta),
    Typed(String),
    SendTyped,
    Special(u64),
    Ping,
    ShareDraft(String),
    Share,
    /// Read this computer's clipboard (the window has focus) and send it to the phone.
    SendClipboard,
    ClipboardRead(Option<String>),
    OpenThread(i64),
    CloseThread,
    SmsDraft(String),
    SendSms,
    /// "" (off), "left", "right", "top" or "bottom".
    ShareEdge(&'static str),
    /// Let phones browse this computer's home folder, or stop it.
    ToggleComputerFiles,
    /// Send new screenshots to the phones, or stop.
    ToggleScreenshots,
    /// Start the daemon at login, or stop.
    ToggleAutostart,
    /// (device, stream, volume 0..=max) — the phone's own volume (Glide only).
    PhoneVolume(String, String, f32),
    PhoneMute(String, String, bool),
    /// (device, action key): run one of the phone's actions (Glide only).
    PhoneAction(String, String),
}

impl Panels {
    /// The "Control the phone" section's messages; anything else comes back as `Err`.
    fn update_control(&mut self, message: PanelMessage) -> Result<Task<Message>, PanelMessage> {
        match message {
            PanelMessage::PadPress => {
                self.pad_down = true;
                self.pad_travel = 0.0;
            }
            PanelMessage::PadRelease => {
                // A press without movement is a tap: a click on the phone.
                if self.pad_down && self.pad_travel < 4.0 {
                    self.input(serde_json::json!({ "singleclick": true }));
                }
                self.pad_down = false;
            }
            PanelMessage::PadRight => self.input(serde_json::json!({ "rightclick": true })),
            PanelMessage::PadMove(point) => {
                if let Some(last) = self.pad_last.replace(point)
                    && self.pad_down
                {
                    let (dx, dy) = (point.x - last.x, point.y - last.y);
                    self.pad_travel += dx.abs() + dy.abs();
                    self.input(serde_json::json!({ "dx": dx, "dy": dy }));
                }
            }
            PanelMessage::PadScroll(delta) => {
                let (dx, dy) = match delta {
                    glide_sdk::iced::mouse::ScrollDelta::Lines { x, y } => (x * 20.0, y * 20.0),
                    glide_sdk::iced::mouse::ScrollDelta::Pixels { x, y } => (x, y),
                };
                self.input(serde_json::json!({ "scroll": true, "dx": dx, "dy": dy }));
            }
            PanelMessage::Typed(text) => {
                // Live typing: every edit goes to the phone at once.
                let (erase, append) = typing_diff(&self.typed, &text);
                for _ in 0..erase {
                    self.input(serde_json::json!({ "specialKey": 1 }));
                }
                if !append.is_empty() {
                    self.input(serde_json::json!({ "key": append }));
                }
                self.typed = text;
            }
            PanelMessage::SendTyped => {
                self.input(serde_json::json!({ "specialKey": 12 }));
                self.typed.clear();
            }
            PanelMessage::Special(key) => self.input(serde_json::json!({ "specialKey": key })),
            PanelMessage::Ping => {
                if let Some(device) = self.device.as_ref() {
                    if let Some(proxy) = proxy() {
                        let _ = proxy.ping(device);
                    } else if let Some(manager) = global_manager()
                        && let Ok(guard) = manager.try_lock()
                    {
                        let _ = guard.ping(device);
                    }
                }
            }
            PanelMessage::ShareDraft(text) => self.share_draft = text,
            PanelMessage::Share => {
                let text = std::mem::take(&mut self.share_draft);
                if let Some(device) = self.device.clone()
                    && !text.trim().is_empty()
                {
                    share_to_phone(&device, text.trim());
                }
            }
            PanelMessage::SendClipboard => {
                return Ok(
                    glide_sdk::iced::clipboard::read().map(|text| Message::Panel(PanelMessage::ClipboardRead(text)))
                );
            }
            PanelMessage::ShareEdge(edge) => self.set_share_edge(edge),
            PanelMessage::ToggleComputerFiles => self.toggle_computer_files(),
            PanelMessage::ToggleScreenshots => self.toggle_screenshots(),
            PanelMessage::ToggleAutostart => {
                let next = !self.autostart.unwrap_or(false);
                if crate::autostart::set(next).is_ok() {
                    self.autostart = Some(next);
                }
            }
            PanelMessage::ClipboardRead(text) => {
                if let (Some(text), Some(device)) = (text.filter(|t| !t.is_empty()), self.device.as_ref()) {
                    if let Some(proxy) = proxy() {
                        let _ = proxy.set_clipboard(device, &text);
                    } else if let Some(manager) = global_manager()
                        && let Ok(mut guard) = manager.try_lock()
                    {
                        let _ = guard.set_clipboard(device, &text);
                    }
                }
            }
            other => return Err(other),
        }
        Ok(Task::none())
    }

    fn set_share_edge(&mut self, next: &str) {
        let ok = if let Some(proxy) = proxy() {
            proxy.set_share_input_edge(next).unwrap_or(false)
        } else if let Some(manager) = global_manager()
            && let Ok(mut guard) = manager.try_lock()
        {
            guard.set_share_input_edge(crate::edge::Edge::parse(next))
        } else {
            false
        };
        if ok {
            self.share_edge = Some(next.to_string());
        }
    }

    fn toggle_screenshots(&mut self) {
        let next = !self.send_screenshots.unwrap_or(false);
        let ok = if let Some(proxy) = proxy() {
            proxy.set_send_screenshots(next).unwrap_or(false)
        } else if let Some(manager) = global_manager()
            && let Ok(mut guard) = manager.try_lock()
        {
            guard.set_send_screenshots(next);
            true
        } else {
            false
        };
        if ok {
            self.send_screenshots = Some(next);
        }
    }

    fn toggle_computer_files(&mut self) {
        let next = !self.files_allowed.unwrap_or(false);
        let ok = if let Some(proxy) = proxy() {
            proxy.set_computer_files_allowed(next).unwrap_or(false)
        } else if let Some(manager) = global_manager()
            && let Ok(mut guard) = manager.try_lock()
        {
            guard.set_computer_files_allowed(next);
            true
        } else {
            false
        };
        if ok {
            self.files_allowed = Some(next);
        }
    }

    pub fn update(&mut self, message: PanelMessage) -> Task<Message> {
        let message = match self.update_control(message) {
            Ok(task) => return task,
            Err(other) => other,
        };
        match message {
            PanelMessage::CommandName(name) => self.draft_name = name,
            PanelMessage::CommandLine(line) => self.draft_command = line,
            PanelMessage::AddCommand => {
                add_command(&std::mem::take(&mut self.draft_name), &std::mem::take(&mut self.draft_command));
                return Task::done(Message::Refresh);
            }
            PanelMessage::RemoveCommand(key) => {
                remove_command(&key);
                return Task::done(Message::Refresh);
            }
            PanelMessage::OpenThread(thread) => {
                self.open_thread = Some(thread);
                if let Some(device) = self.device.as_ref() {
                    if let Some(proxy) = proxy() {
                        let _ = proxy.request_sms_thread(device, thread);
                    } else if let Some(manager) = global_manager()
                        && let Ok(guard) = manager.try_lock()
                    {
                        let _ = guard.request_sms_thread(device, thread);
                    }
                }
            }
            PanelMessage::CloseThread => self.open_thread = None,
            PanelMessage::SmsDraft(text) => self.sms_draft = text,
            PanelMessage::SendSms => self.send_sms(),
            PanelMessage::PhoneVolume(device, name, value) => {
                #[allow(clippy::cast_possible_truncation)]
                let volume = value.round() as i64;
                let sink = self.phone_volumes.get_mut(&device).and_then(|s| s.iter_mut().find(|s| s.name == name));
                // Only whole steps go to the phone, not every pixel of a drag.
                if let Some(sink) = sink
                    && sink.volume != volume
                {
                    sink.volume = volume;
                    if let Some(proxy) = proxy() {
                        let _ = proxy.set_phone_volume(&device, &name, i32::try_from(volume).unwrap_or(0));
                    } else if let Some(manager) = global_manager()
                        && let Ok(mut guard) = manager.try_lock()
                    {
                        let _ = guard.set_phone_volume(&device, &name, volume);
                    }
                }
            }
            PanelMessage::PhoneAction(device, key) => {
                if let Some(proxy) = proxy() {
                    let _ = proxy.run_phone_action(&device, &key);
                } else if let Some(manager) = global_manager()
                    && let Ok(guard) = manager.try_lock()
                {
                    let _ = guard.run_phone_action(&device, &key);
                }
            }
            PanelMessage::PhoneMute(device, name, muted) => {
                if let Some(sink) =
                    self.phone_volumes.get_mut(&device).and_then(|s| s.iter_mut().find(|s| s.name == name))
                {
                    sink.muted = muted;
                }
                if let Some(proxy) = proxy() {
                    let _ = proxy.set_phone_muted(&device, &name, muted);
                } else if let Some(manager) = global_manager()
                    && let Ok(mut guard) = manager.try_lock()
                {
                    let _ = guard.set_phone_muted(&device, &name, muted);
                }
            }
            PanelMessage::PhoneMedia(device, player, action) => {
                if let Some(proxy) = proxy() {
                    let _ = proxy.phone_media_action(&device, &player, action);
                } else if let Some(manager) = global_manager()
                    && let Ok(guard) = manager.try_lock()
                {
                    let _ = guard.control_phone_media(&device, &player, serde_json::json!({ "action": action }));
                }
            }
            // Handled by update_control above.
            _ => {}
        }
        Task::none()
    }

    /// The overview's parts for the selected phone: its media, its volume, sending to it.
    #[must_use]
    pub fn overview<'a>(&'a self, shell: &'a Shell<Message>) -> Vec<Element<'a, Message>> {
        let Some(device) = self.device.as_ref() else { return Vec::new() };
        let mut sections = Vec::new();
        if let Some(players) = self.phone_media.get(device).filter(|players| !players.is_empty()) {
            sections.push(phone_media_group(device, players, shell));
        }
        if let Some(sinks) = self.phone_volumes.get(device).filter(|sinks| !sinks.is_empty()) {
            sections.push(phone_volume_group(device, sinks, shell));
        }
        sections.push(send_group(self, shell));
        sections
    }

    /// The control page: touchpad and keys and the phone's actions (while it is connected),
    /// then this computer's own settings: the shared cursor's edge and what the phone may reach.
    #[must_use]
    pub fn control<'a>(&'a self, shell: &'a Shell<Message>) -> Vec<Element<'a, Message>> {
        let mut sections = Vec::new();
        if let Some(device) = self.device.as_ref() {
            sections.push(control_group(self, device, shell));
            if let Some(actions) = self.phone_actions.get(device).filter(|actions| !actions.is_empty()) {
                sections.push(phone_actions_group(device, actions, shell));
            }
        }
        sections.push(edge_group(self, shell));
        sections.push(access_group(self, shell));
        sections
    }
}

impl Panels {
    /// After each refresh: load names and, once per phone, ask for its conversations.
    pub fn refreshed(&mut self) {
        if self.autostart.is_none() {
            self.autostart = Some(crate::autostart::enabled());
        }
        if self.computer_name.is_none() {
            // Empty when the running daemon predates `DeviceName`; asked once either way.
            self.computer_name = Some(if let Some(proxy) = proxy() {
                proxy.device_name().unwrap_or_default()
            } else {
                global_manager()
                    .and_then(|m| m.try_lock().ok())
                    .map(|g| g.config.device_name.clone())
                    .unwrap_or_default()
            });
        }
        if self.send_screenshots.is_none() {
            self.send_screenshots = Some(if let Some(proxy) = proxy() {
                proxy.send_screenshots().unwrap_or(false)
            } else {
                global_manager().and_then(|m| m.try_lock().ok()).is_some_and(|g| g.send_screenshots())
            });
        }
        if self.files_allowed.is_none() {
            self.files_allowed = Some(if let Some(proxy) = proxy() {
                proxy.computer_files_allowed().unwrap_or(false)
            } else {
                global_manager().and_then(|m| m.try_lock().ok()).is_some_and(|g| g.computer_files_allowed())
            });
        }
        if self.share_edge.is_none() {
            self.share_edge = Some(if let Some(proxy) = proxy() {
                proxy.share_input_edge().unwrap_or_default()
            } else {
                global_manager()
                    .and_then(|m| m.try_lock().ok())
                    .and_then(|g| g.share_input_edge())
                    .map_or_else(String::new, |e| e.name().to_string())
            });
        }
        let Some(device) = self.device.clone() else { return };
        self.names = crate::plugins::contacts::names(&crate::plugins::contacts::book_dir(&device));
        if self.sms_asked.insert(device.clone()) {
            if let Some(proxy) = proxy() {
                let _ = proxy.request_sms_conversations(&device);
            } else if let Some(manager) = global_manager()
                && let Ok(guard) = manager.try_lock()
            {
                let _ = guard.request_sms_conversations(&device);
            }
        }
    }

    fn inbox(&self) -> Option<&crate::plugins::sms::Inbox> {
        self.sms.get(self.device.as_ref()?)
    }

    /// Unread messages of the selected phone, all conversations together.
    #[must_use]
    pub fn unread(&self) -> usize {
        self.inbox().map_or(0, |inbox| inbox.threads.keys().map(|thread| inbox.unread(*thread)).sum())
    }

    fn send_sms(&mut self) {
        let text = std::mem::take(&mut self.sms_draft);
        let (Some(device), Some(thread)) = (self.device.clone(), self.open_thread) else { return };
        let Some(addresses) =
            self.inbox().and_then(|i| i.threads.get(&thread)).and_then(|t| t.last()).map(|m| m.addresses.clone())
        else {
            return;
        };
        if text.trim().is_empty() {
            return;
        }
        if let Some(proxy) = proxy() {
            let _ = proxy.send_sms(&device, addresses, &text);
        } else if let Some(manager) = global_manager()
            && let Ok(guard) = manager.try_lock()
        {
            let _ = guard.send_sms(&device, &addresses, &text);
        }
    }

    /// Sends a mousepad request to the first reachable phone.
    fn input(&self, body: serde_json::Value) {
        let Some(device) = self.device.as_ref() else { return };
        if let Some(proxy) = proxy() {
            let _ = proxy.control_phone_input(device, &body.to_string());
        } else if let Some(manager) = global_manager()
            && let Ok(guard) = manager.try_lock()
        {
            let _ = guard.control_phone_input(device, body);
        }
    }
}

/// What turns `old` into `new` at the end of the phone's field: backspaces, then text.
// shortcut: an edit in the middle is retyped from the first changed character, which matches
// the phone only while its caret stays at the end; a key-by-key capture would lift that.
#[must_use]
pub fn typing_diff(old: &str, new: &str) -> (usize, String) {
    let common = old.chars().zip(new.chars()).take_while(|(a, b)| a == b).count();
    (old.chars().count() - common, new.chars().skip(common).collect())
}

/// A link opens in the phone's browser; other text arrives as shared text.
fn share_to_phone(device: &str, text: &str) {
    let is_url = (text.starts_with("http://") || text.starts_with("https://")) && !text.contains(char::is_whitespace);
    if let Some(proxy) = proxy() {
        let _ = if is_url { proxy.share_url(device, text) } else { proxy.share_text(device, text) };
    } else if let Some(manager) = global_manager()
        && let Ok(guard) = manager.try_lock()
    {
        let _ = if is_url { guard.share_url(device, text) } else { guard.share_text(device, text) };
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRow {
    pub key: String,
    pub name: String,
    pub command: String,
}

#[must_use]
pub fn command_rows(entries: &BTreeMap<String, Command>) -> Vec<CommandRow> {
    let mut rows: Vec<CommandRow> = entries
        .iter()
        .map(|(key, c)| CommandRow { key: key.clone(), name: c.name.clone(), command: c.command.clone() })
        .collect();
    rows.sort_by_key(|row| row.name.to_lowercase());
    rows
}

#[must_use]
pub fn command_rows_from_json(json: &str) -> Vec<CommandRow> {
    serde_json::from_str::<BTreeMap<String, Command>>(json).map(|entries| command_rows(&entries)).unwrap_or_default()
}

pub fn add_command(name: &str, line: &str) {
    if let Some(proxy) = proxy() {
        let _ = proxy.add_command(name, line);
    } else if let Some(manager) = global_manager()
        && let Ok(mut guard) = manager.try_lock()
    {
        let _ = guard.add_command(name, line);
    }
}

pub fn remove_command(key: &str) {
    if let Some(proxy) = proxy() {
        let _ = proxy.remove_command(key);
    } else if let Some(manager) = global_manager()
        && let Ok(mut guard) = manager.try_lock()
    {
        guard.remove_command(key);
    }
}

/// Inner padding for content that is not a `ListRow` inside a group's card.
fn padded<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(content).padding(Padding::from([10.0, 14.0])).width(Fill).into()
}

/// Commands the phone can run on this computer (KDE Connect's Run command settings).
#[must_use]
pub fn commands_group<'a>(panels: &'a Panels, shell: &'a Shell<Message>) -> Element<'a, Message> {
    let paint = shell.paint();
    let mut group = widget::Group::new(paint)
        .title(shell.t("Команди для телефону", "Commands for the phone"))
        .description(shell.t(
            "Телефон може запускати ці команди на комп’ютері й бачити їхній вивід",
            "The phone can run these commands on this computer and see their output",
        ))
        .stacked_header(true);
    for item in &panels.commands {
        group = group.push(widget::ListRow::new(paint, &item.name).subtitle(item.command.as_str()).suffix(
            widget::icon_button(
                paint,
                Icon::Close,
                shell.t("Видалити команду", "Remove command"),
                Some(Message::Panel(PanelMessage::RemoveCommand(item.key.clone()))),
                false,
            ),
        ));
    }
    let ready = !panels.draft_name.trim().is_empty() && !panels.draft_command.trim().is_empty();
    let editor = column![
        widget::text_field(paint, shell.t("Назва", "Name"), &panels.draft_name, |v| Message::Panel(
            PanelMessage::CommandName(v)
        )),
        widget::text_field(
            paint,
            shell.t("Команда, напр. systemctl suspend", "Command, e.g. systemctl suspend"),
            &panels.draft_command,
            |v| Message::Panel(PanelMessage::CommandLine(v))
        ),
        row![widget::compact_button(
            paint,
            shell.t("Додати", "Add"),
            Tone::Tonal,
            ready.then_some(Message::Panel(PanelMessage::AddCommand))
        )],
    ]
    .spacing(8);
    group.push(padded(editor)).into()
}

/// The phone's own actions, run from here (Glide only).
fn phone_actions_group<'a>(
    device: &'a str, actions: &'a [crate::plugins::runcommand::PhoneAction], shell: &'a Shell<Message>,
) -> Element<'a, Message> {
    let paint = shell.paint();
    let mut buttons = row![].spacing(8);
    for action in actions {
        buttons = buttons.push(widget::compact_button(
            paint,
            &action.name,
            Tone::Neutral,
            Some(Message::Panel(PanelMessage::PhoneAction(device.to_string(), action.key.clone()))),
        ));
    }
    widget::Group::new(paint).title(shell.t("Дії телефону", "Phone actions")).push(padded(buttons.wrap())).into()
}

/// The phone's own volumes, set from here (Glide only).
fn phone_volume_group<'a>(
    device: &'a str, sinks: &'a [crate::plugins::phone_volume::PhoneSink], shell: &'a Shell<Message>,
) -> Element<'a, Message> {
    let paint = shell.paint();
    let mut group = widget::Group::new(paint).title(shell.t("Гучність телефону", "Phone volume"));
    for sink in sinks {
        #[allow(clippy::cast_precision_loss)]
        let (value, max) = (sink.volume as f32, sink.max_volume as f32);
        let (dev, name) = (device.to_string(), sink.name.clone());
        let slider = widget::slider(paint, 0.0..=max, value, move |v| {
            Message::Panel(PanelMessage::PhoneVolume(dev.clone(), name.clone(), v))
        });
        let mute = widget::compact_button(
            paint,
            if sink.muted { "🔇" } else { "🔊" },
            Tone::Neutral,
            Some(Message::Panel(PanelMessage::PhoneMute(device.to_string(), sink.name.clone(), !sink.muted))),
        );
        let label = if sink.description.is_empty() { sink.name.as_str() } else { sink.description.as_str() };
        let line = row![
            container(text(label, TextStyle::CALL)).width(120.0),
            slider,
            container(text(format!("{}%", sink.volume * 100 / sink.max_volume.max(1)), TextStyle::CAP)).width(40.0),
            mute,
        ]
        .spacing(10)
        .align_y(Alignment::Center);
        group = group.push(padded(line));
    }
    group.into()
}

/// Players running on the phone, with their controls (KDE Connect's media remote).
fn phone_media_group<'a>(
    device: &'a str, players: &'a BTreeMap<String, crate::plugins::remote_media::RemotePlayer>,
    shell: &'a Shell<Message>,
) -> Element<'a, Message> {
    let paint = shell.paint();
    let mut group = widget::Group::new(paint).title(shell.t("Медіа на телефоні", "Media on the phone"));
    for player in players.values() {
        let title = if player.title.is_empty() { player.player.clone() } else { player.title.clone() };
        let subtitle = [player.artist.as_str(), player.player.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        let button = |label: &'a str, action: &'static str, enabled: bool| {
            widget::compact_button(
                paint,
                label,
                Tone::Neutral,
                enabled.then(|| {
                    Message::Panel(PanelMessage::PhoneMedia(device.to_string(), player.player.clone(), action))
                }),
            )
        };
        let controls = row![
            button("⏮", "Previous", player.can_go_previous),
            button(if player.is_playing { "⏸" } else { "▶" }, "PlayPause", true),
            button("⏭", "Next", player.can_go_next),
        ]
        .spacing(6);
        group = group.push(widget::ListRow::new(paint, title).subtitle(subtitle).suffix(controls));
    }
    group.into()
}

/// Text or a link for the phone, this computer's clipboard, and a ping.
fn send_group<'a>(panels: &'a Panels, shell: &'a Shell<Message>) -> Element<'a, Message> {
    let paint = shell.paint();
    let draft = row![
        widget::text_field(
            paint,
            shell.t("Текст або посилання для телефону", "Text or link for the phone"),
            &panels.share_draft,
            |v| { Message::Panel(PanelMessage::ShareDraft(v)) }
        ),
        widget::compact_button(
            paint,
            shell.t("Надіслати", "Send"),
            Tone::Tonal,
            (!panels.share_draft.trim().is_empty()).then_some(Message::Panel(PanelMessage::Share))
        ),
    ]
    .spacing(8)
    .align_y(Alignment::Center);
    let more = row![
        widget::compact_button(
            paint,
            shell.t("Надіслати буфер обміну", "Send the clipboard"),
            Tone::Neutral,
            Some(Message::Panel(PanelMessage::SendClipboard))
        ),
        widget::compact_button(paint, "Ping", Tone::Neutral, Some(Message::Panel(PanelMessage::Ping))),
    ]
    .spacing(8);
    widget::Group::new(paint)
        .title(shell.t("Надіслати на телефон", "Send to the phone"))
        .push(padded(column![draft, more].spacing(10)))
        .into()
}

/// Moving the cursor past this screen edge carries it (and the keyboard) to the phone.
fn edge_group<'a>(panels: &'a Panels, shell: &'a Shell<Message>) -> Element<'a, Message> {
    let paint = shell.paint();
    let options = [
        ("", shell.t("Вимкнено", "Off")),
        ("left", shell.t("Зліва", "Left")),
        ("right", shell.t("Справа", "Right")),
        ("top", shell.t("Зверху", "Top")),
        ("bottom", shell.t("Знизу", "Bottom")),
    ];
    let current =
        options.iter().map(|(edge, _)| *edge).find(|edge| panels.share_edge.as_deref() == Some(*edge)).unwrap_or("");
    widget::Group::new(paint)
        .title(shell.t("Курсор на телефон", "Cursor to the phone"))
        .description(shell.t(
            "Доведіть курсор до краю екрана — миша й клавіатура перейдуть на телефон. Ctrl+Alt+Esc або рух курсора назад повертають його.",
            "Push the cursor past a screen edge and the mouse and keyboard go to the phone. Ctrl+Alt+Esc or moving the cursor back brings it home.",
        ))
        .stacked_header(true)
        .push(padded(widget::segmented_fill(paint, &options, current, |edge| {
            Message::Panel(PanelMessage::ShareEdge(edge))
        })))
        .into()
}

/// What the phone may reach on this computer: its home folder and new screenshots.
fn access_group<'a>(panels: &'a Panels, shell: &'a Shell<Message>) -> Element<'a, Message> {
    let paint = shell.paint();
    widget::Group::new(paint)
        .title(shell.t("Доступ телефону", "What the phone may reach"))
        .push(widget::switch_row(
            paint,
            shell.t("Файли комп’ютера на телефоні", "This computer's files on the phone"),
            Some(shell.t("Лише домашня тека, без прихованих", "Only the home folder, no hidden files")),
            panels.files_allowed.unwrap_or(false),
            Some(|_| Message::Panel(PanelMessage::ToggleComputerFiles)),
        ))
        .push(widget::switch_row(
            paint,
            shell.t("Нові знімки екрана на телефон", "New screenshots to the phone"),
            Some(shell.t("З теки «Зображення»", "From the Pictures folder")),
            panels.send_screenshots.unwrap_or(false),
            Some(|_| Message::Panel(PanelMessage::ToggleScreenshots)),
        ))
        .into()
}

/// KDE Connect's remote input for the phone: a touchpad, live typing and special keys.
fn control_group<'a>(panels: &'a Panels, device: &'a str, shell: &'a Shell<Message>) -> Element<'a, Message> {
    use glide_sdk::iced::widget::mouse_area;
    let paint = shell.paint();
    let pad = mouse_area(
        container(
            column![
                text(shell.t("Сенсорна панель телефону", "Phone touchpad"), TextStyle::CALL),
                text(
                    shell.t("Клік — дотик, коліщатко — прокрутка", "Click to tap, scroll with the wheel"),
                    TextStyle::CAP
                )
                .color(paint.fg_2()),
            ]
            .spacing(4)
            .align_x(Alignment::Center),
        )
        .center_x(Fill)
        .center_y(180.0)
        .style(move |_| glide_sdk::iced::widget::container::Style {
            background: Some(paint.fill_2().into()),
            border: glide_sdk::iced::Border { radius: 12.0.into(), ..Default::default() },
            ..Default::default()
        }),
    )
    .on_press(Message::Panel(PanelMessage::PadPress))
    .on_release(Message::Panel(PanelMessage::PadRelease))
    .on_right_press(Message::Panel(PanelMessage::PadRight))
    .on_move(|point| Message::Panel(PanelMessage::PadMove(point)))
    .on_scroll(|delta| Message::Panel(PanelMessage::PadScroll(delta)));
    let key = |label: &'a str, code: u64| {
        widget::compact_button(paint, label, Tone::Neutral, Some(Message::Panel(PanelMessage::Special(code))))
    };
    let keys =
        row![key("←", 4), key("↑", 5), key("↓", 7), key("→", 6), key("⌫", 1), key("⏎", 12), key("Esc", 14)].spacing(6);
    let typing = widget::field(
        paint,
        glide_sdk::iced::widget::text_input(
            shell.t(
                "Друкуйте тут — текст одразу з’являється на телефоні",
                "Type here: it appears on the phone as you type",
            ),
            &panels.typed,
        )
        .on_input(|v| Message::Panel(PanelMessage::Typed(v)))
        .on_submit(Message::Panel(PanelMessage::SendTyped)),
    );
    let mut group = widget::Group::new(paint).title(shell.t("Миша й клавіатура", "Mouse and keyboard"));
    if panels.keyboard_off.get(device).copied().unwrap_or(false) {
        group =
            group.description(shell.t("клавіатура телефону зараз недоступна", "the phone's keyboard is unavailable"));
    }
    group.push(padded(column![pad, typing, keys].spacing(10))).into()
}

/// This computer as the phones see it, and whether the daemon starts at login.
#[must_use]
pub fn computer_group<'a>(panels: &'a Panels, shell: &'a Shell<Message>) -> Element<'a, Message> {
    let paint = shell.paint();
    let mut group = widget::Group::new(paint).title(shell.t("Цей комп’ютер", "This computer"));
    if let Some(name) = panels.computer_name.as_deref().filter(|name| !name.is_empty()) {
        group = group.push(
            widget::ListRow::new(paint, shell.t("Ім’я в мережі", "Name on the network"))
                .subtitle(shell.t("Ім’я користувача й комп’ютера", "Your user and computer name"))
                .suffix(text(name, TextStyle::CALL).color(paint.fg_2())),
        );
    }
    group
        .push(widget::switch_row(
            paint,
            shell.t("Запускати під час входу", "Start at login"),
            Some(
                shell.t(
                    "Телефон підключається, навіть коли вікно закрите",
                    "Phones connect even with the window closed",
                ),
            ),
            panels.autostart.unwrap_or(false),
            Some(|_| Message::Panel(PanelMessage::ToggleAutostart)),
        ))
        .into()
}

/// The phone's text messages: conversations, or one thread with a reply box.
#[must_use]
pub fn messages_group<'a>(panels: &'a Panels, shell: &'a Shell<Message>) -> Element<'a, Message> {
    let paint = shell.paint();
    let group = widget::Group::new(paint);
    let Some(inbox) = panels.inbox().filter(|inbox| !inbox.threads.is_empty()) else {
        let note = if panels.device.is_some() {
            widget::empty_note(
                paint,
                Icon::Bell,
                shell.t("Розмов поки немає", "No conversations yet"),
                shell
                    .t("SMS-розмови з телефону з’являться тут.", "Text conversations from the phone will appear here."),
            )
        } else {
            widget::empty_note(
                paint,
                Icon::Phone,
                shell.t("Телефон не в мережі", "The phone is offline"),
                shell.t("Повідомлення видно, коли телефон підключено.", "Messages show while the phone is connected."),
            )
        };
        return group.push(note).into();
    };
    let names = &panels.names;
    let who = |message: &crate::plugins::sms::Message| {
        let number = message.addresses.join(", ");
        message
            .addresses
            .first()
            .and_then(|a| names.get(&crate::plugins::contacts::number_key(a)).cloned())
            .unwrap_or(number)
    };
    if let Some(thread) = panels.open_thread
        && let Some(messages) = inbox.threads.get(&thread)
    {
        let title = messages.last().map(&who).unwrap_or_default();
        let mut bubbles = column![].spacing(6);
        for message in messages.iter().rev().take(15).rev() {
            let incoming = message.incoming();
            let (fill, ink, edge) = if incoming {
                (paint.card_bg(), paint.fg_1(), paint.line())
            } else {
                (paint.acc_bg(), paint.acc_fg(), paint.acc_bg())
            };
            let bubble = container(text(message.body.as_str(), TextStyle::BODY).color(ink))
                .padding(Padding::from([8.0, 12.0]))
                .max_width(420.0)
                .style(move |_| glide_sdk::iced::widget::container::Style {
                    background: Some(fill.into()),
                    border: glide_sdk::iced::Border { color: edge, width: 1.0, radius: 12.0.into() },
                    ..Default::default()
                });
            let space = Space::new().width(Fill);
            bubbles = bubbles.push(if incoming { row![bubble, space] } else { row![space, bubble] });
        }
        let reply = row![
            widget::text_field(paint, shell.t("Відповідь", "Reply"), &panels.sms_draft, |v| {
                Message::Panel(PanelMessage::SmsDraft(v))
            }),
            widget::compact_button(
                paint,
                shell.t("Надіслати", "Send"),
                Tone::Tonal,
                (!panels.sms_draft.trim().is_empty()).then_some(Message::Panel(PanelMessage::SendSms))
            ),
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        return group
            .title(title)
            .suffix(widget::compact_button(
                paint,
                shell.t("До розмов", "All conversations"),
                Tone::Neutral,
                Some(Message::Panel(PanelMessage::CloseThread)),
            ))
            .push(padded(bubbles))
            .push(padded(reply))
            .into();
    }
    let mut group = group.title(shell.t("Розмови", "Conversations"));
    for (thread, last) in inbox.conversations().into_iter().take(20) {
        let name = who(last);
        let mut row = widget::ListRow::new(paint, name.clone())
            .prefix(widget::letter_tile(paint, &name, 28.0))
            .subtitle(last.body.as_str())
            .on_press(Message::Panel(PanelMessage::OpenThread(thread)));
        let unread = inbox.unread(thread);
        if unread > 0 {
            row = row.suffix(widget::count_badge(paint, u32::try_from(unread).unwrap_or(u32::MAX)));
        }
        group = group.push(row);
    }
    group.into()
}

#[cfg(test)]
mod tests {
    use super::typing_diff;

    #[test]
    fn typing_sends_only_what_changed_at_the_end() {
        assert_eq!(typing_diff("Прив", "Привіт"), (0, "іт".into()));
        assert_eq!(typing_diff("Привіт", "При"), (3, String::new()));
        assert_eq!(typing_diff("abc", "abX"), (1, "X".into()));
        assert_eq!(typing_diff("", ""), (0, String::new()));
    }
}
