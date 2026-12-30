use std::sync::{Arc, OnceLock, mpsc};
use std::time::Duration;

use futures_util::{FutureExt as _, Stream, StreamExt as _};
use glide_sdk::iced::futures::SinkExt as _;
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;

use super::{PhoneCardData, State};
use crate::client::PhoneDaemonProxyBlocking;
use crate::panels::{command_rows, command_rows_from_json};
use crate::state::PhoneManager;

const REFRESH_GAP: Duration = Duration::from_millis(250);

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
    PROXY.get_or_init(|| PhoneDaemonProxyBlocking::session().ok()).clone()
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

pub(super) fn changes() -> impl Stream<Item = ()> {
    glide_sdk::iced::stream::channel(1, async |mut changed| {
        let signals = state_changes().await;
        let _ = changed.send(()).await;
        let Ok(mut signals) = signals else { return };
        while let Some(Ok(_)) = signals.next().await {
            while signals.next().now_or_never().flatten().is_some() {}
            if changed.send(()).await.is_err() {
                return;
            }
            tokio::time::sleep(REFRESH_GAP).await;
        }
    })
}

async fn state_changes() -> zbus::Result<zbus::MessageStream> {
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(crate::daemon::BUS_NAME)
        .path(crate::daemon::OBJECT_PATH)
        .member("StateChanged")
        .build()?;
    zbus::MessageStream::for_match_rule(rule, &zbus::Connection::session().await?, None).await
}

pub(crate) enum PhoneInput {
    Move(i64, i64),
    Request(serde_json::Value),
}

pub(crate) fn send_input(device: String, input: PhoneInput) {
    static QUEUE: OnceLock<mpsc::Sender<(String, PhoneInput)>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (sender, receiver) = mpsc::channel();
        let _ = std::thread::Builder::new().name("glide-phone-input".into()).spawn(move || {
            forward_input(&receiver, |device, body| {
                let text = body.to_string();
                let _ = ask(|p| p.control_phone_input(device, &text), |m| m.control_phone_input(device, body).is_ok());
            });
        });
        sender
    });
    let _ = queue.send((device, input));
}

fn forward_input(queue: &mpsc::Receiver<(String, PhoneInput)>, mut forward: impl FnMut(&str, serde_json::Value)) {
    let mut held = None;
    while let Some((device, input)) = held.take().or_else(|| queue.recv().ok()) {
        let body = match input {
            PhoneInput::Request(body) => body,
            PhoneInput::Move(mut dx, mut dy) => {
                while let Ok(next) = queue.try_recv() {
                    match next {
                        (same, PhoneInput::Move(x, y)) if same == device => (dx, dy) = (dx + x, dy + y),
                        other => {
                            held = Some(other);
                            break;
                        }
                    }
                }
                serde_json::json!({ "dx": dx, "dy": dy })
            }
        };
        forward(&device, body);
    }
}

pub(super) fn snapshot(searching: bool, known_sms: Option<u64>) -> Option<State> {
    if let Some(proxy) = proxy()
        && let Ok(json) = proxy.list_devices_json()
        && let Ok(cards) = serde_json::from_str::<Vec<PhoneCardData>>(&json)
    {
        if searching {
            let _ = proxy.search_devices();
        }
        let version = proxy.sms_version().ok();
        let sms = if version.is_some() && version == known_sms {
            None
        } else {
            proxy.list_sms_json().ok().and_then(|json| serde_json::from_str(&json).ok())
        };
        return Some(State {
            sms_version: if sms.is_some() { version } else { known_sms },
            sms,
            cards,
            ringing: proxy.is_ringing().unwrap_or(false),
            commands: proxy.list_commands_json().map(|json| command_rows_from_json(&json)).unwrap_or_default(),
            setup_requested: proxy.take_commands_setup().unwrap_or(false),
            compose: proxy.take_compose_sms().ok().filter(|(device, _)| !device.is_empty()),
            phone_media: parsed(proxy.list_phone_media_json()),
            phone_volumes: parsed(proxy.list_phone_volumes_json()),
            phone_actions: parsed(proxy.list_phone_actions_json()),
        });
    }
    let mut guard = global_manager()?.try_lock().ok()?;
    if searching {
        guard.search();
    }
    let setup_requested = std::mem::take(&mut guard.commands_setup_requested);
    Some(State {
        cards: guard.sorted_cards(),
        ringing: guard.is_ringing(),
        commands: command_rows(&guard.commands.entries),
        setup_requested,
        compose: guard.compose_requested.take(),
        phone_media: guard.phone_media.clone(),
        phone_volumes: guard.phone_volumes.clone(),
        phone_actions: guard.phone_actions.clone(),
        sms: Some(guard.sms.clone()),
        sms_version: None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn waiting_motion_goes_out_as_one_request_and_never_past_a_click() {
        let (queue, waiting) = mpsc::channel();
        let phone = || "phone".to_string();
        for input in [
            PhoneInput::Move(3, -1),
            PhoneInput::Move(4, 2),
            PhoneInput::Request(json!({ "singleclick": true })),
            PhoneInput::Move(1, 0),
        ] {
            queue.send((phone(), input)).unwrap();
        }
        queue.send(("another".into(), PhoneInput::Move(9, 9))).unwrap();
        drop(queue);
        let mut sent = Vec::new();
        forward_input(&waiting, |device, body| sent.push((device.to_string(), body)));
        assert_eq!(
            sent,
            [
                (phone(), json!({ "dx": 7, "dy": 1 })),
                (phone(), json!({ "singleclick": true })),
                (phone(), json!({ "dx": 1, "dy": 0 })),
                ("another".to_string(), json!({ "dx": 9, "dy": 9 })),
            ]
        );
    }
}
