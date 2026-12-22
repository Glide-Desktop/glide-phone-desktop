use serde::de::DeserializeOwned;
use std::sync::{Arc, OnceLock};
use tokio::sync::Mutex;

use super::{PhoneCardData, State};
use crate::client::PhoneDaemonProxyBlocking;
use crate::panels::{command_rows, command_rows_from_json};
use crate::state::PhoneManager;

static GLOBAL_MANAGER: OnceLock<Arc<Mutex<PhoneManager>>> = OnceLock::new();

pub fn set_global_manager(manager: Arc<Mutex<PhoneManager>>) {
    let _ = GLOBAL_MANAGER.set(manager);
}

#[must_use]
pub fn global_manager() -> Option<&'static Arc<Mutex<PhoneManager>>> {
    GLOBAL_MANAGER.get()
}

fn proxy() -> Option<PhoneDaemonProxyBlocking<'static>> {
    static PROXY: OnceLock<Option<PhoneDaemonProxyBlocking<'static>>> = OnceLock::new();
    PROXY
        .get_or_init(|| {
            let conn = zbus::blocking::Connection::session().ok()?;
            PhoneDaemonProxyBlocking::new(&conn).ok()
        })
        .clone()
}

/// Asks the running daemon over D-Bus, or without one this process' own manager; `None` when
/// neither answers.
pub(crate) fn ask<T>(
    daemon: impl FnOnce(&PhoneDaemonProxyBlocking<'static>) -> zbus::Result<T>,
    own: impl FnOnce(&mut PhoneManager) -> T,
) -> Option<T> {
    if let Some(proxy) = proxy() {
        daemon(&proxy).ok()
    } else {
        global_manager()?.try_lock().ok().map(|mut manager| own(&mut manager))
    }
}

fn parsed<T: DeserializeOwned + Default>(json: zbus::Result<String>) -> T {
    json.ok().and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default()
}

pub(super) fn snapshot() -> Option<State> {
    if let Some(proxy) = proxy()
        && let Ok(json) = proxy.list_devices_json()
        && let Ok(cards) = serde_json::from_str::<Vec<PhoneCardData>>(&json)
    {
        return Some(State {
            cards,
            ringing: proxy.is_ringing().unwrap_or(false),
            commands: proxy.list_commands_json().map(|json| command_rows_from_json(&json)).unwrap_or_default(),
            setup_requested: proxy.take_commands_setup().unwrap_or(false),
            phone_media: parsed(proxy.list_phone_media_json()),
            sms: parsed(proxy.list_sms_json()),
            phone_volumes: parsed(proxy.list_phone_volumes_json()),
            phone_actions: parsed(proxy.list_phone_actions_json()),
        });
    }
    let mut guard = global_manager()?.try_lock().ok()?;
    let setup_requested = std::mem::take(&mut guard.commands_setup_requested);
    Some(State {
        cards: guard.sorted_cards(),
        ringing: guard.is_ringing(),
        commands: command_rows(&guard.commands.entries),
        setup_requested,
        phone_media: guard.phone_media.clone(),
        phone_volumes: guard.phone_volumes.clone(),
        phone_actions: guard.phone_actions.clone(),
        sms: guard.sms.clone(),
    })
}

pub(super) fn off_thread<T: Send + 'static>(
    job: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = Option<T>> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new().name("glide-phone-refresh".into()).spawn(move || {
        let _ = sender.send(job());
    });
    async move {
        spawned.ok()?;
        receiver.await.ok()
    }
}

/// Puts text on this computer's clipboard with wl-copy; the text goes through stdin, so it
/// never shows in the process list.
pub(super) fn copy_text(text: &str) -> bool {
    use std::io::Write as _;
    let Ok(mut child) = std::process::Command::new("wl-copy")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    let written = child.stdin.take().is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
    // wl-copy forks to keep serving the clipboard; the parent exits once stdin is closed.
    child.wait().is_ok_and(|status| status.success()) && written
}
