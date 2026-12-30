//! Window sections for the features beyond the device cards.

mod commands;
mod control;
mod messages;
mod phone;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};

use glide_sdk::prelude::*;
use serde_json::json;

pub use self::commands::{
    CommandRow, add_command, command_rows, command_rows_from_json, commands_group, remove_command,
};
pub use self::control::computer_group;
use self::control::{access_group, control_group, edge_group};
pub use self::messages::messages_group;
use self::phone::{phone_actions_group, phone_media_group, phone_volume_group, send_group};
use crate::client::PhoneDaemonProxyBlocking;
use crate::plugins::contacts;
use crate::plugins::phone_volume::PhoneSink;
use crate::plugins::remote_media::RemotePlayer;
use crate::plugins::runcommand::PhoneAction;
use crate::plugins::sms::Inbox;
use crate::ui::{Message, PhoneInput, ask, send_input};

pub type PhoneMedia = HashMap<String, BTreeMap<String, RemotePlayer>>;
pub type PhoneVolumes = HashMap<String, Vec<PhoneSink>>;
pub type PhoneActions = HashMap<String, Vec<PhoneAction>>;

/// State of the feature sections.
#[derive(Debug, Default)]
pub struct Panels {
    pub commands: Vec<CommandRow>,
    pub phone_media: PhoneMedia,
    pub phone_volumes: PhoneVolumes,
    pub phone_actions: PhoneActions,
    pub device_names: HashMap<String, String>,
    /// The phone picked in the sidebar, while it is paired and connected.
    pub device: Option<String>,
    pad_down: bool,
    pad_last: Option<glide_sdk::iced::Point>,
    pad_travel: f32,
    pad_rest: glide_sdk::iced::Vector,
    pub typed: String,
    pub share_draft: String,
    pub sms: HashMap<String, Inbox>,
    pub keyboard_off: HashMap<String, bool>,
    /// Contact names of the shown phone, by number key (refreshed with the state).
    pub names: HashMap<String, String>,
    /// Phones whose conversations were already asked for in this window.
    sms_asked: HashSet<String>,
    pub open_thread: Option<i64>,
    /// The number a new message goes to, while there is no conversation with it.
    pub compose_to: Option<String>,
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
    pub fn update(&mut self, message: PanelMessage) -> Task<Message> {
        match message {
            PanelMessage::PadPress => self.pad_pressed(),
            PanelMessage::PadRelease => {
                // A press without movement is a tap: a click on the phone.
                if self.pad_down && self.pad_travel < 4.0 {
                    self.input(json!({ "singleclick": true }));
                }
                self.pad_down = false;
            }
            PanelMessage::PadRight => self.input(json!({ "rightclick": true })),
            PanelMessage::PadMove(point) => self.pad_moved(point),
            PanelMessage::PadScroll(delta) => {
                let (dx, dy) = match delta {
                    glide_sdk::iced::mouse::ScrollDelta::Lines { x, y } => (x * 20.0, y * 20.0),
                    glide_sdk::iced::mouse::ScrollDelta::Pixels { x, y } => (x, y),
                };
                self.input(json!({ "scroll": true, "dx": dx, "dy": dy }));
            }
            PanelMessage::Typed(text) => self.type_live(text),
            PanelMessage::SendTyped => {
                self.input(json!({ "specialKey": 12 }));
                self.typed.clear();
            }
            PanelMessage::Special(key) => self.input(json!({ "specialKey": key })),
            PanelMessage::Ping => {
                if let Some(device) = &self.device {
                    let _ = ask(|p| p.ping(device), |m| m.ping(device).is_ok());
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
                return glide_sdk::iced::clipboard::read()
                    .map(|text| Message::Panel(PanelMessage::ClipboardRead(text)));
            }
            PanelMessage::ClipboardRead(text) => {
                if let (Some(text), Some(device)) = (text.filter(|t| !t.is_empty()), &self.device) {
                    let _ = ask(|p| p.set_clipboard(device, &text), |m| m.set_clipboard(device, &text).is_ok());
                }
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
            PanelMessage::OpenThread(thread) => self.show_thread(thread),
            PanelMessage::CloseThread => self.close_thread(),
            PanelMessage::SmsDraft(text) => self.sms_draft = text,
            PanelMessage::SendSms => self.send_sms(),
            PanelMessage::PhoneVolume(device, name, value) => self.set_phone_volume(&device, &name, value),
            PanelMessage::PhoneMute(device, name, muted) => {
                if let Some(sink) = self.phone_sink(&device, &name) {
                    sink.muted = muted;
                }
                let _ = ask(
                    |p| p.set_phone_muted(&device, &name, muted),
                    |m| m.set_phone_muted(&device, &name, muted).is_ok(),
                );
            }
            PanelMessage::PhoneAction(device, key) => {
                let _ = ask(|p| p.run_phone_action(&device, &key), |m| m.run_phone_action(&device, &key).is_ok());
            }
            PanelMessage::PhoneMedia(device, player, action) => {
                let _ = ask(
                    |p| p.phone_media_action(&device, &player, action),
                    |m| m.control_phone_media(&device, &player, json!({ "action": action })),
                );
            }
        }
        Task::none()
    }

    fn show_thread(&mut self, thread: i64) {
        self.compose_to = None;
        self.open_thread = Some(thread);
        if let Some(device) = &self.device {
            let _ = ask(|p| p.request_sms_thread(device, thread), |m| m.request_sms_thread(device, thread).is_ok());
        }
    }

    pub fn close_thread(&mut self) {
        self.open_thread = None;
        self.compose_to = None;
    }

    /// Starts a message to a number, in their conversation if there is one.
    pub fn compose(&mut self, number: String) {
        // What was being written goes to someone else.
        self.sms_draft.clear();
        if let Some(thread) = self.inbox().and_then(|inbox| inbox.thread_with(&number)) {
            self.show_thread(thread);
        } else {
            self.open_thread = None;
            self.compose_to = Some(number);
        }
    }

    fn pad_pressed(&mut self) {
        self.pad_down = true;
        self.pad_last = None;
        self.pad_travel = 0.0;
        self.pad_rest = glide_sdk::iced::Vector::ZERO;
    }

    fn pad_moved(&mut self, point: glide_sdk::iced::Point) {
        if !self.pad_down {
            return;
        }
        if let Some(last) = self.pad_last.replace(point) {
            let moved = point - last;
            self.pad_travel += moved.x.abs() + moved.y.abs();
            let whole = whole_pixels(&mut self.pad_rest, moved);
            if whole != (0, 0)
                && let Some(device) = self.device.clone()
            {
                send_input(device, PhoneInput::Move(whole.0, whole.1));
            }
        }
    }

    /// Live typing: every edit goes to the phone at once.
    fn type_live(&mut self, text: String) {
        let (erase, append) = typing_diff(&self.typed, &text);
        for _ in 0..erase {
            self.input(json!({ "specialKey": 1 }));
        }
        if !append.is_empty() {
            self.input(json!({ "key": append }));
        }
        self.typed = text;
    }

    fn set_share_edge(&mut self, next: &str) {
        let set = ask(|p| p.set_share_input_edge(next), |m| m.set_share_input_edge(crate::edge::Edge::parse(next)));
        if set == Some(true) {
            self.share_edge = Some(next.to_string());
        }
    }

    fn toggle_screenshots(&mut self) {
        let next = !self.send_screenshots.unwrap_or(false);
        let set = ask(
            |p| p.set_send_screenshots(next),
            |m| {
                m.set_send_screenshots(next);
                true
            },
        );
        if set == Some(true) {
            self.send_screenshots = Some(next);
        }
    }

    fn toggle_computer_files(&mut self) {
        let next = !self.files_allowed.unwrap_or(false);
        let set = ask(
            |p| p.set_computer_files_allowed(next),
            |m| {
                m.set_computer_files_allowed(next);
                true
            },
        );
        if set == Some(true) {
            self.files_allowed = Some(next);
        }
    }

    fn phone_sink(&mut self, device: &str, name: &str) -> Option<&mut PhoneSink> {
        self.phone_volumes.get_mut(device).and_then(|s| s.iter_mut().find(|s| s.name == name))
    }

    fn set_phone_volume(&mut self, device: &str, name: &str, value: f32) {
        #[allow(clippy::cast_possible_truncation)]
        let volume = value.round() as i64;
        // Only whole steps go to the phone, not every pixel of a drag.
        if let Some(sink) = self.phone_sink(device, name)
            && sink.volume != volume
        {
            sink.volume = volume;
            let _ = ask(
                |p| p.set_phone_volume(device, name, i32::try_from(volume).unwrap_or(0)),
                |m| m.set_phone_volume(device, name, volume).is_ok(),
            );
        }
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

    /// After each refresh: load names and, once per phone, ask for its conversations.
    pub fn refreshed(&mut self) {
        self.autostart.get_or_insert_with(crate::autostart::enabled);
        // Empty when the running daemon predates `DeviceName`; asked once either way.
        self.computer_name.get_or_insert_with(|| {
            ask(PhoneDaemonProxyBlocking::device_name, |m| m.config.device_name.clone()).unwrap_or_default()
        });
        self.send_screenshots.get_or_insert_with(|| {
            ask(PhoneDaemonProxyBlocking::send_screenshots, |m| m.send_screenshots()).unwrap_or(false)
        });
        self.files_allowed.get_or_insert_with(|| {
            ask(PhoneDaemonProxyBlocking::computer_files_allowed, |m| m.computer_files_allowed()).unwrap_or(false)
        });
        self.share_edge.get_or_insert_with(|| {
            ask(PhoneDaemonProxyBlocking::share_input_edge, |m| {
                m.share_input_edge().map_or_else(String::new, |e| e.name().to_string())
            })
            .unwrap_or_default()
        });
        let Some(device) = self.device.clone() else { return };
        self.names = contacts::names(&contacts::book_dir(&device));
        if self.sms_asked.insert(device.clone()) {
            let _ = ask(|p| p.request_sms_conversations(&device), |m| m.request_sms_conversations(&device).is_ok());
        }
    }

    fn inbox(&self) -> Option<&Inbox> {
        self.sms.get(self.device.as_ref()?)
    }

    /// Unread messages of the selected phone, all conversations together.
    #[must_use]
    pub fn unread(&self) -> usize {
        self.inbox().map_or(0, |inbox| inbox.threads.keys().map(|thread| inbox.unread(*thread)).sum())
    }

    fn send_sms(&mut self) {
        let (Some(device), Some(addresses)) = (self.device.clone(), self.recipients()) else { return };
        let text = self.sms_draft.trim();
        if text.is_empty() {
            return;
        }
        let sent =
            ask(|p| p.send_sms(&device, addresses.clone(), text), |m| m.send_sms(&device, &addresses, text).is_ok());
        if sent == Some(true) {
            self.sms_draft.clear();
            self.compose_to = None;
        }
    }

    /// Who the message being written goes to.
    fn recipients(&self) -> Option<Vec<String>> {
        if let Some(number) = &self.compose_to {
            return Some(vec![number.clone()]);
        }
        Some(self.inbox()?.threads.get(&self.open_thread?)?.last()?.addresses.clone())
    }

    /// Sends a mousepad request to the first reachable phone.
    fn input(&self, body: serde_json::Value) {
        let Some(device) = self.device.clone() else { return };
        send_input(device, PhoneInput::Request(body));
    }
}

fn whole_pixels(rest: &mut glide_sdk::iced::Vector, moved: glide_sdk::iced::Vector) -> (i64, i64) {
    let sum = *rest + moved;
    let whole = glide_sdk::iced::Vector::new(sum.x.trunc(), sum.y.trunc());
    *rest = sum - whole;
    (whole.x as i64, whole.y as i64)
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
    let _ = if is_url {
        ask(|p| p.share_url(device, text), |m| m.share_url(device, text).is_ok())
    } else {
        ask(|p| p.share_text(device, text), |m| m.share_text(device, text).is_ok())
    };
}

/// Inner padding for content that is not a `ListRow` inside a group's card.
fn padded<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(content).padding(Padding::from([10.0, 14.0])).width(Fill).into()
}
