use glide_sdk::iced::widget::{column, row};
use glide_sdk::prelude::*;
use glide_sdk::widget::Tone;

use super::{PanelMessage, Panels, padded};
use crate::ui::Message;

/// KDE Connect's remote input for the phone: a touchpad, live typing and special keys.
pub(super) fn control_group<'a>(
    panels: &'a Panels, device: &'a str, shell: &'a Shell<Message>,
) -> Element<'a, Message> {
    use glide_sdk::iced::widget::mouse_area;
    let paint = shell.paint();
    let mut pad = mouse_area(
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
    .on_scroll(|delta| Message::Panel(PanelMessage::PadScroll(delta)));
    if panels.pad_down {
        pad = pad.on_move(|point| Message::Panel(PanelMessage::PadMove(point)));
    }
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

/// Moving the cursor past this screen edge carries it (and the keyboard) to the phone.
pub(super) fn edge_group<'a>(panels: &'a Panels, shell: &'a Shell<Message>) -> Element<'a, Message> {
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
pub(super) fn access_group<'a>(panels: &'a Panels, shell: &'a Shell<Message>) -> Element<'a, Message> {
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
