use std::collections::BTreeMap;

use glide_sdk::iced::widget::{column, row};
use glide_sdk::prelude::*;
use glide_sdk::widget::Tone;

use super::{PanelMessage, Panels, padded};
use crate::plugins::phone_volume::PhoneSink;
use crate::plugins::remote_media::RemotePlayer;
use crate::plugins::runcommand::PhoneAction;
use crate::ui::Message;

/// The phone's own actions, run from here (Glide only).
pub(super) fn phone_actions_group<'a>(
    device: &'a str, actions: &'a [PhoneAction], shell: &'a Shell<Message>,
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
pub(super) fn phone_volume_group<'a>(
    device: &'a str, sinks: &'a [PhoneSink], shell: &'a Shell<Message>,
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
pub(super) fn phone_media_group<'a>(
    device: &'a str, players: &'a BTreeMap<String, RemotePlayer>, shell: &'a Shell<Message>,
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
pub(super) fn send_group<'a>(panels: &'a Panels, shell: &'a Shell<Message>) -> Element<'a, Message> {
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
