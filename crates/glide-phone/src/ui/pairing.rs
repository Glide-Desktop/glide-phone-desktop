use glide_sdk::iced::widget::{column, row};
use glide_sdk::prelude::*;
use glide_sdk::widget::{Icon, Severity, Tone};

use super::{Message, PhoneApp, PhoneCardData, page_title, since};
use crate::plugins::connectivity;
use crate::protocol::identity::DeviceType;
use crate::protocol::pair::PairState;

impl PhoneApp {
    pub(super) fn device_status_badge<'a>(dev: &'a PhoneCardData, shell: &'a Shell<Message>) -> Element<'a, Message> {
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

        let network: String =
            dev.signals.iter().map(|s| format!(" · {}", connectivity::label(s))).collect::<Vec<_>>().concat();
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
    pub(super) fn device_line(dev: &PhoneCardData, shell: &Shell<Message>) -> String {
        let app = dev.glide.map(|glide| if glide { "Glide Phone" } else { "KDE Connect" });
        [Some(Self::device_kind(dev, shell)), dev.address.as_deref().filter(|_| dev.connected), app]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ")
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

    /// A device's row: its icon, name, status and the line under it.
    fn device_row<'a>(dev: &'a PhoneCardData, line: String, shell: &'a Shell<Message>) -> widget::ListRow<'a, Message> {
        let paint = shell.paint();
        widget::ListRow::new(paint, &dev.name)
            .strong()
            .prefix(Self::device_prefix(dev, paint))
            .beside(Self::device_status_badge(dev, shell))
            .subtitle(line)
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
            .push(Self::device_row(dev, Self::device_line(dev, shell), shell))
            .push(container(body).padding(Padding::from([10.0, 14.0])))
            .into()
    }

    /// Adding a device: requests in progress, devices found nearby, the paired ones.
    pub(super) fn view_pairing<'a>(&'a self, shell: &'a Shell<Message>) -> Vec<Element<'a, Message>> {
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
                Self::device_row(dev, Self::device_subtitle(dev, shell), shell).suffix(Self::pair_actions(dev, shell)),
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
                Self::device_row(dev, Self::device_subtitle(dev, shell), shell)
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
}
