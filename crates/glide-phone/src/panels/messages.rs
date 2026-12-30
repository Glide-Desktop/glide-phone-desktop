use glide_sdk::iced::widget::{column, row};
use glide_sdk::prelude::*;
use glide_sdk::widget::{Icon, Tone};

use super::{PanelMessage, Panels, padded};
use crate::plugins::{contacts, sms};
use crate::ui::Message;

/// The contact behind a message, or its number.
fn sender(panels: &Panels, message: &sms::Message) -> String {
    let number = message.addresses.join(", ");
    message.addresses.first().and_then(|a| panels.names.get(&contacts::number_key(a)).cloned()).unwrap_or(number)
}

fn writing<'a>(panels: &'a Panels, hint: &'a str, shell: &'a Shell<Message>) -> Element<'a, Message> {
    let paint = shell.paint();
    row![
        widget::text_field(paint, hint, &panels.sms_draft, |v| Message::Panel(PanelMessage::SmsDraft(v))),
        widget::compact_button(
            paint,
            shell.t("Надіслати", "Send"),
            Tone::Tonal,
            (!panels.sms_draft.trim().is_empty()).then_some(Message::Panel(PanelMessage::SendSms))
        ),
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .into()
}

fn all_conversations(shell: &Shell<Message>) -> Element<'_, Message> {
    widget::compact_button(
        shell.paint(),
        shell.t("До розмов", "All conversations"),
        Tone::Neutral,
        Some(Message::Panel(PanelMessage::CloseThread)),
    )
}

/// A message to a number there is no conversation with yet.
fn new_message<'a>(panels: &'a Panels, number: &'a str, shell: &'a Shell<Message>) -> Element<'a, Message> {
    let to = match panels.names.get(&contacts::number_key(number)) {
        Some(name) => format!("{name} · {number}"),
        None => number.to_string(),
    };
    widget::Group::new(shell.paint())
        .title(shell.t("Нове повідомлення", "New message"))
        .suffix(all_conversations(shell))
        .push(padded(text(to, TextStyle::BODY)))
        .push(padded(writing(panels, shell.t("Повідомлення", "Message"), shell)))
        .into()
}

fn no_messages<'a>(panels: &'a Panels, shell: &'a Shell<Message>) -> Element<'a, Message> {
    let paint = shell.paint();
    if panels.device.is_some() {
        widget::empty_note(
            paint,
            Icon::Bell,
            shell.t("Розмов поки немає", "No conversations yet"),
            shell.t("SMS-розмови з телефону з’являться тут.", "Text conversations from the phone will appear here."),
        )
    } else {
        widget::empty_note(
            paint,
            Icon::Phone,
            shell.t("Телефон не в мережі", "The phone is offline"),
            shell.t("Повідомлення видно, коли телефон підключено.", "Messages show while the phone is connected."),
        )
    }
}

fn thread_view<'a>(
    panels: &'a Panels, messages: &'a [sms::Message], shell: &'a Shell<Message>,
) -> Element<'a, Message> {
    let paint = shell.paint();
    let group = widget::Group::new(paint);
    let title = messages.last().map(|message| sender(panels, message)).unwrap_or_default();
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
    group
        .title(title)
        .suffix(all_conversations(shell))
        .push(padded(bubbles))
        .push(padded(writing(panels, shell.t("Відповідь", "Reply"), shell)))
        .into()
}

/// The phone's text messages: conversations, one thread with a reply box, or a new message.
#[must_use]
pub fn messages_group<'a>(panels: &'a Panels, shell: &'a Shell<Message>) -> Element<'a, Message> {
    let paint = shell.paint();
    if let (Some(_), Some(number)) = (&panels.device, &panels.compose_to) {
        return new_message(panels, number, shell);
    }
    let Some(inbox) = panels.inbox().filter(|inbox| !inbox.threads.is_empty()) else {
        return widget::Group::new(paint).push(no_messages(panels, shell)).into();
    };
    if let Some(messages) = panels.open_thread.and_then(|thread| inbox.threads.get(&thread)) {
        return thread_view(panels, messages, shell);
    }
    let mut group = widget::Group::new(paint).title(shell.t("Розмови", "Conversations"));
    for (thread, last) in inbox.conversations().into_iter().take(20) {
        let name = sender(panels, last);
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
