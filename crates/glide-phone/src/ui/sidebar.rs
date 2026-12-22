use glide_sdk::iced::widget::column;
use glide_sdk::prelude::*;
use glide_sdk::widget::Icon;

use super::{Message, Page, PhoneApp, PhoneCardData};
use crate::protocol::pair::PairState;

impl PhoneApp {
    /// Devices with their status, adding one, the selected phone's pages, and settings.
    pub(super) fn view_sidebar<'a>(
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
