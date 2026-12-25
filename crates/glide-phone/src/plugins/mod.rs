pub mod battery;
pub mod clipboard;
pub mod computer_files;
pub mod connectivity;
pub mod contacts;
pub mod digitizer;
pub mod find_device;
pub mod mousepad;
pub mod mpris;
pub mod notifications;
pub mod phone_volume;
pub mod presenter;
pub mod remote_media;
pub mod runcommand;
pub mod screenshots;
pub mod send_notifications;
pub mod sftp;
pub mod share;
pub mod sms;
pub mod systemvolume;
pub mod telephony;
pub mod wol;

pub use battery::{BatteryPayload, BatteryState, handle_battery_packet, local_battery_packet};
pub use clipboard::{ClipboardPayload, create_clipboard_packet, handle_clipboard_packet};
pub use find_device::{create_ring_packet, handle_find_this_device};
pub use notifications::{
    ActiveNotification, NotificationEvent, NotificationPayload, create_action_packet, create_reply_packet,
    create_request_packet, handle_notification_packet,
};
pub use presenter::{PresenterEvent, handle_presenter_packet};
pub use share::{SharePayload, create_share_text_packet, create_share_url_packet, handle_share_packet};

static POPUPS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Lets this process show popups. Only the daemon does; tests never post to the user's desktop.
pub fn enable_popups() {
    POPUPS.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Shows a popup and returns its id.
pub(crate) async fn notify(popup: glide_sdk::system::Notification) -> zbus::Result<u32> {
    if !POPUPS.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(zbus::Error::Failure("popups are off".into()));
    }
    glide_sdk::system::notify(popup).await
}

pub(crate) fn announce(notification: glide_sdk::system::Notification) {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            let _ = notify(notification).await;
        });
    }
}
