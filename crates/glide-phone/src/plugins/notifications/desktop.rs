use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use super::ActiveNotification;

static DESKTOP_NOTIFY_IDS: Mutex<BTreeMap<u64, u32>> = Mutex::new(BTreeMap::new());

const MAX_DESKTOP_NOTIFY_IDS: usize = 256;

fn remember_desktop_notify_id(seq: u64, id: u32) {
    let mut ids = DESKTOP_NOTIFY_IDS.lock().unwrap_or_else(PoisonError::into_inner);
    ids.insert(seq, id);
    if ids.len() > MAX_DESKTOP_NOTIFY_IDS {
        ids.pop_first();
    }
}

fn lookup_desktop_notify_id(seq: u64) -> Option<u32> {
    DESKTOP_NOTIFY_IDS.lock().unwrap_or_else(PoisonError::into_inner).get(&seq).copied()
}

pub(super) fn take_desktop_notify_id(seq: u64) -> Option<u32> {
    DESKTOP_NOTIFY_IDS.lock().unwrap_or_else(PoisonError::into_inner).remove(&seq)
}

fn shown_seq(desktop_id: u32) -> Option<u64> {
    let ids = DESKTOP_NOTIFY_IDS.lock().unwrap_or_else(PoisonError::into_inner);
    ids.iter().find(|(_, id)| **id == desktop_id).map(|(seq, _)| *seq)
}

pub(super) fn dispatch_desktop_notification(device_name: &str, active: &ActiveNotification, is_upgrade: bool) {
    let summary = if active.title.is_empty() {
        format!("{device_name}: {}", active.app_name)
    } else {
        format!("{device_name}: {}", active.title)
    };
    let icon_name = active.icon_path.as_deref().unwrap_or("glide-phone");
    let mut notification = glide_sdk::system::Notification::new("glide-phone", summary)
        .origin_device(device_name)
        .body(&active.body)
        .icon(icon_name)
        .urgency(glide_sdk::system::Urgency::Normal);

    if is_upgrade {
        notification = notification.silent(true);
    }

    if active.request_reply_id.is_some() {
        notification =
            notification.reply(crate::i18n::t(crate::i18n::Key::Reply), crate::i18n::t(crate::i18n::Key::ReplyHint));
    }

    for action in &active.actions {
        notification = notification.action(action.as_str(), action.as_str());
    }

    let seq = active.seq;
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            let mut existing_id = lookup_desktop_notify_id(seq);
            if is_upgrade && existing_id.is_none() {
                for _ in 0..25 {
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                    existing_id = lookup_desktop_notify_id(seq);
                    if existing_id.is_some() {
                        break;
                    }
                }
            }
            if let Some(id) = existing_id {
                notification = notification.replaces(id);
            }
            if let Ok(id) = crate::plugins::notify(notification).await
                && id != 0
            {
                remember_desktop_notify_id(seq, id);
            }
        });
    }
}

/// What the user did on the desktop popup of a phone notification, for the phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PopupReaction {
    Reply { reply_id: String, text: String },
    Action { key: String, action: String },
    Dismiss { id: String },
}

#[must_use]
pub fn popup_reaction(
    event: &glide_sdk::system::NotificationEvent, active: &ActiveNotification,
) -> Option<PopupReaction> {
    use glide_sdk::system::{Closed, NotificationEvent as Event};
    match event {
        Event::Replied { text, .. } if !text.trim().is_empty() => {
            Some(PopupReaction::Reply { reply_id: active.request_reply_id.clone()?, text: text.clone() })
        }
        // Only the phone's own buttons; "default" (a click on the body) has nothing to do there.
        Event::Action { key, .. } if active.actions.contains(key) => {
            Some(PopupReaction::Action { key: active.id.clone(), action: key.clone() })
        }
        Event::Closed { reason: Closed::Dismissed, .. } => Some(PopupReaction::Dismiss { id: active.id.clone() }),
        _ => None,
    }
}

/// Follows the desktop popups of phone notifications (and of new text messages): a reply,
/// an action button or the user closing one goes back to the phone.
pub async fn watch_popups(manager: std::sync::Arc<tokio::sync::Mutex<crate::state::PhoneManager>>) {
    use futures_util::StreamExt as _;
    use glide_sdk::system::NotificationEvent as Event;
    let mut events = glide_sdk::system::notification_events();
    // Popups answered with a reply or a button: the server closes them right after, which
    // must not dismiss the notification on the phone too.
    let mut answered = std::collections::HashSet::new();
    while let Some(event) = events.next().await {
        let (Event::Action { id, .. } | Event::Replied { id, .. } | Event::Closed { id, .. }) = &event;
        let id = *id;
        if let Event::Replied { text, .. } = &event
            && let Some((device, addresses)) = crate::plugins::sms::reply_target(id)
        {
            if let Err(err) = manager.lock().await.send_sms(&device, &addresses, text) {
                tracing::warn!(%err, "the text message reply was not sent");
            }
            continue;
        }
        let Some(seq) = shown_seq(id) else { continue };
        if matches!(event, Event::Closed { .. }) {
            take_desktop_notify_id(seq);
        }
        let mut mgr = manager.lock().await;
        let found = mgr.devices.iter().find_map(|(device, state)| {
            let active = state.notifications.values().find(|n| n.seq == seq)?;
            Some((device.clone(), popup_reaction(&event, active)?))
        });
        let Some((device, reaction)) = found else { continue };
        match reaction {
            PopupReaction::Reply { reply_id, text } => {
                answered.insert(id);
                let _ = mgr.reply_notification(&device, &reply_id, &text);
            }
            PopupReaction::Action { key, action } => {
                answered.insert(id);
                let _ = mgr.trigger_notification_action(&device, &key, &action);
            }
            PopupReaction::Dismiss { id: notification } => {
                if !answered.remove(&id) {
                    mgr.dismiss_notification(&device, &notification);
                }
            }
        }
        if answered.len() > 256 {
            answered.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_popup_still_open_is_known_after_many_others_until_it_is_the_oldest() {
        let first = 1_000_000;
        for at in 0..MAX_DESKTOP_NOTIFY_IDS as u64 {
            remember_desktop_notify_id(first + at, 5_000_000 + at as u32);
        }
        assert_eq!(shown_seq(5_000_001), Some(first + 1));
        remember_desktop_notify_id(first + 1000, 6_000_000);
        remember_desktop_notify_id(first + 1000, 6_000_001);
        assert_eq!(shown_seq(5_000_001), Some(first + 1), "only the oldest one is forgotten");
        assert_eq!(shown_seq(6_000_000), None, "a replaced popup has a new id");
        assert_eq!(take_desktop_notify_id(first + 1000), Some(6_000_001));
        assert_eq!(shown_seq(6_000_001), None);
    }
}
