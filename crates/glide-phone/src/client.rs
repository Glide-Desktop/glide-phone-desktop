use std::time::Duration;

/// Longer than any answer the daemon owes; without it one that hangs would hang its window too.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Declares the daemon's methods as blocking calls (`ring_phone` calls `RingPhone`).
macro_rules! daemon_methods {
    ($(fn $name:ident(&self $(, $arg:ident: $kind:ty)*) -> $answer:ty;)*) => {
        impl PhoneDaemonProxyBlocking<'_> {
            $(pub fn $name(&self $(, $arg: $kind)*) -> zbus::Result<$answer> {
                self.0.call(member(stringify!($name)), &($($arg,)*))
            })*
        }
    };
}

/// The running daemon, as its window and the command line ask it.
#[derive(Clone)]
pub struct PhoneDaemonProxyBlocking<'a>(glide_bus::Proxy<'a>);

impl PhoneDaemonProxyBlocking<'static> {
    pub fn session() -> zbus::Result<Self> {
        Self::on(glide_bus::connection::Builder::session()?)
    }

    pub fn on(builder: glide_bus::connection::Builder<'_>) -> zbus::Result<Self> {
        let connection = builder.method_timeout(TIMEOUT).build()?;
        glide_bus::Proxy::new_owned(
            connection,
            crate::daemon::BUS_NAME,
            crate::daemon::OBJECT_PATH,
            crate::daemon::BUS_NAME,
        )
        .map(Self)
    }
}

/// The D-Bus name zbus gives a Rust method.
fn member(name: &str) -> String {
    name.split('_')
        .filter_map(|word| word.split_at_checked(1))
        .map(|(first, rest)| first.to_uppercase() + rest)
        .collect()
}

daemon_methods! {
    fn list_devices_json(&self) -> String;
    fn ring_phone(&self, device_id: &str) -> bool;
    fn stop_alarm(&self, device_id: &str) -> bool;
    fn accept_pair(&self, device_id: &str) -> bool;
    fn reject_pair(&self, device_id: &str) -> bool;
    fn dismiss_notification(&self, device_id: &str, notif_id: &str) -> bool;
    fn mute_call(&self, device_id: &str) -> bool;
    fn dial(&self, device: &str, number: &str) -> bool;
    fn compose_sms(&self, device: &str, number: &str) -> bool;
    fn take_compose_sms(&self) -> (String, String);
    fn device_name(&self) -> String;
    fn reply_notification(&self, device_id: &str, notification_id: &str, text: &str) -> bool;
    fn set_clipboard(&self, device_id: &str, content: &str) -> bool;
    fn clipboard_text(&self) -> String;
    fn share_text(&self, device_id: &str, text: &str) -> bool;
    fn share_url(&self, device_id: &str, url: &str) -> bool;
    fn share_files(&self, device_id: &str, paths: Vec<String>) -> bool;
    fn list_commands_json(&self) -> String;
    fn add_command(&self, name: &str, command: &str) -> bool;
    fn remove_command(&self, key: &str) -> bool;
    fn take_commands_setup(&self) -> bool;
    fn list_phone_media_json(&self) -> String;
    fn list_phone_volumes_json(&self) -> String;
    fn computer_files_allowed(&self) -> bool;
    fn send_screenshots(&self) -> bool;
    fn list_phone_actions_json(&self) -> String;
    fn run_phone_action(&self, device_id: &str, key: &str) -> bool;
    fn set_send_screenshots(&self, enabled: bool) -> bool;
    fn set_computer_files_allowed(&self, allowed: bool) -> bool;
    fn set_phone_volume(&self, device_id: &str, name: &str, volume: i32) -> bool;
    fn set_phone_muted(&self, device_id: &str, name: &str, muted: bool) -> bool;
    fn phone_media_action(&self, device_id: &str, player: &str, action: &str) -> bool;
    fn browse_phone(&self, device_id: &str) -> bool;
    fn control_phone_input(&self, device_id: &str, body_json: &str) -> bool;
    fn ping(&self, device_id: &str) -> bool;
    fn share_input_edge(&self) -> String;
    fn set_share_input_edge(&self, edge: &str) -> bool;
    fn list_sms_json(&self) -> String;
    fn sms_version(&self) -> u64;
    fn search_devices(&self) -> bool;
    fn request_sms_conversations(&self, device_id: &str) -> bool;
    fn request_sms_thread(&self, device_id: &str, thread: i64) -> bool;
    fn send_sms(&self, device_id: &str, addresses: Vec<String>, text: &str) -> bool;
    fn take_presenter_event(&self) -> String;
    fn is_ringing(&self) -> bool;
}

#[cfg(test)]
mod tests {
    #[test]
    fn methods_are_called_by_the_name_the_daemon_serves() {
        assert_eq!(super::member("list_devices_json"), "ListDevicesJson");
    }
}
