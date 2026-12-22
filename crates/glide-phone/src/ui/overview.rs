use glide_sdk::iced::widget::{column, row};
use glide_sdk::prelude::*;
use glide_sdk::widget::{Icon, Severity, Size, Tone};

use super::{Message, PhoneApp, PhoneCardData, clock, since};
use crate::plugins::notifications::{ActiveNotification, one_time_code};
use crate::plugins::telephony::Call;

impl PhoneApp {
    pub(super) fn view_alarm_banner(shell: &Shell<Message>) -> Element<'_, Message> {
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

    /// Calls ringing or running on the phones; the full banner says more and is for the messages page.
    pub(super) fn view_call_banners<'a>(&'a self, full: bool, shell: &'a Shell<Message>) -> Vec<Element<'a, Message>> {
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

    /// The selected phone's header, its actions, battery and network.
    pub(super) fn view_overview<'a>(
        &'a self, dev: &'a PhoneCardData, shell: &'a Shell<Message>,
    ) -> Vec<Element<'a, Message>> {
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

    pub(super) fn view_device_notifications<'a>(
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
                notif_group = notif_group.push(self.notification_row(dev, n, shell));
            }
        }

        notif_group.into()
    }

    fn notification_row<'a>(
        &'a self, dev: &'a PhoneCardData, n: &'a ActiveNotification, shell: &'a Shell<Message>,
    ) -> Element<'a, Message> {
        let paint = shell.paint();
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
        let picture = n
            .icon_path
            .as_deref()
            .map(std::path::Path::new)
            .filter(|path| path.is_file())
            .map_or_else(|| widget::letter_tile(paint, app_label, 28.0), |path| widget::photo(path, 28.0, 8.0));
        let mut suffix = row![].spacing(SP2).align_y(Alignment::Center);
        if let Some(code) = one_time_code(&format!("{} {}", n.title, n.body)) {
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
            return notif_row;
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
                (dev.connected && !draft.trim().is_empty()).then(|| Message::SendReply(dev.id.clone(), n.id.clone())),
            ),
        ]
        .spacing(SP2)
        .align_y(Alignment::Center);
        column![notif_row, container(reply).padding(Padding::from([0.0, 14.0]).bottom(10.0))].into()
    }
}
