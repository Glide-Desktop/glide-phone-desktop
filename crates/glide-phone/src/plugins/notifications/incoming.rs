use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering};

use super::desktop::{dispatch_desktop_notification, take_desktop_notify_id};
use super::icon::build_badged_notification_icon_with_kind;
use super::{ActiveNotification, NotificationEvent, NotificationPayload, posted_at};
use crate::protocol::packet::NetworkPacket;

static NEXT_NOTIF_SEQ: AtomicU64 = AtomicU64::new(1);

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub const MAX_ACTIVE_NOTIFICATIONS: usize = 256;

pub(super) const MAX_SEEN_NOTIFICATIONS: usize = 1024;

fn remember_seen<S: BuildHasher, H: BuildHasher>(
    seen_history: &mut HashMap<String, (String, String), H>,
    active_notifications: &HashMap<String, ActiveNotification, S>, id: &str, signature: (String, String),
) {
    if seen_history.len() >= MAX_SEEN_NOTIFICATIONS && !seen_history.contains_key(id) {
        seen_history.retain(|known, _| active_notifications.contains_key(known));
    }
    seen_history.insert(id.to_string(), signature);
}

struct IncomingNotification<'a> {
    id: &'a str,
    app_name: &'a str,
    title: &'a str,
    body: &'a str,
    has_avatar: bool,
    reply_id: Option<&'a str>,
    actions: &'a [String],
    silent: bool,
}

fn is_bare_notification(has_avatar: bool, reply_id: Option<&str>, actions: &[String]) -> bool {
    !has_avatar && reply_id.is_none() && actions.is_empty()
}

fn notifications_are_siblings(existing: &ActiveNotification, incoming: &IncomingNotification<'_>) -> bool {
    if existing.id == incoming.id || existing.app_name != incoming.app_name {
        return false;
    }
    if (existing.title.is_empty() && existing.body.is_empty())
        || (incoming.title.is_empty() && incoming.body.is_empty())
    {
        return false;
    }
    if existing.title == incoming.title && existing.body == incoming.body {
        return true;
    }
    let existing_bare =
        is_bare_notification(existing.has_avatar, existing.request_reply_id.as_deref(), &existing.actions);
    let incoming_bare = is_bare_notification(incoming.has_avatar, incoming.reply_id, incoming.actions);
    if existing_bare == incoming_bare {
        return false;
    }
    let (bare_id, bare_title, bare_body, rich_title, rich_body) = if existing_bare {
        (existing.id.as_str(), existing.title.as_str(), existing.body.as_str(), incoming.title, incoming.body)
    } else {
        (incoming.id, incoming.title, incoming.body, existing.title.as_str(), existing.body.as_str())
    };
    bare_id.contains("|null|")
        || bare_title.is_empty()
        || bare_title.eq_ignore_ascii_case(incoming.app_name)
        || bare_title == rich_title
        || (!rich_body.is_empty() && bare_body.contains(rich_body))
        || (!rich_title.is_empty() && bare_body.contains(rich_title))
}

fn upgrade_sibling_notification<S: BuildHasher>(
    device_name: &str, other_id: &str, incoming: &IncomingNotification<'_>, built_icon: Option<String>,
    active_notifications: &mut HashMap<String, ActiveNotification, S>,
) -> Option<NotificationEvent> {
    let existing = active_notifications.get(other_id)?;
    let existing_bare =
        is_bare_notification(existing.has_avatar, existing.request_reply_id.as_deref(), &existing.actions);
    let incoming_bare = is_bare_notification(incoming.has_avatar, incoming.reply_id, incoming.actions);

    let gains_avatar = incoming.has_avatar && !existing.has_avatar;
    let gains_reply = existing.request_reply_id.is_none() && incoming.reply_id.is_some();
    let gains_actions = existing.actions.is_empty() && !incoming.actions.is_empty();
    let replaces_summary = existing_bare && !incoming_bare;

    if !gains_avatar && !gains_reply && !gains_actions && !replaces_summary {
        let existing_mut = active_notifications.get_mut(other_id)?;
        if !existing_mut.notified_desktop && !incoming.silent {
            existing_mut.notified_desktop = true;
            let upgraded = existing_mut.clone();
            dispatch_desktop_notification(device_name, &upgraded, false);
            return Some(NotificationEvent::Added(upgraded));
        }
        return None;
    }

    let mut upgraded = if replaces_summary {
        let mut entry = active_notifications.remove(other_id)?;
        entry.id = incoming.id.to_string();
        entry
    } else {
        active_notifications.get(other_id)?.clone()
    };

    if gains_avatar {
        upgraded.icon_path = built_icon;
        upgraded.has_avatar = true;
    }
    if replaces_summary {
        if !incoming.title.is_empty() && !incoming.title.eq_ignore_ascii_case(&upgraded.app_name) {
            upgraded.title = incoming.title.to_string();
        }
        if !incoming.body.is_empty() {
            upgraded.body = incoming.body.to_string();
        }
    }
    if gains_reply {
        upgraded.request_reply_id = incoming.reply_id.map(str::to_string);
    }
    if gains_actions {
        upgraded.actions = incoming.actions.to_vec();
    }

    let was_notified = upgraded.notified_desktop;
    let should_notify = was_notified || !incoming.silent;
    if should_notify {
        upgraded.notified_desktop = true;
    }
    let target_key = upgraded.id.clone();
    active_notifications.insert(target_key, upgraded.clone());
    if should_notify {
        dispatch_desktop_notification(device_name, &upgraded, was_notified);
    }
    Some(NotificationEvent::Added(upgraded))
}

fn handle_cancel_packet<S: BuildHasher, H: BuildHasher>(
    clean_id: &str, active_notifications: &mut HashMap<String, ActiveNotification, S>,
    seen_history: &mut HashMap<String, (String, String), H>,
) -> NotificationEvent {
    let removed = active_notifications.remove(clean_id).or_else(|| {
        let (title, body) = seen_history.get(clean_id)?;
        let twin = active_notifications
            .values()
            .find(|existing| existing.title == *title && existing.body == *body)
            .map(|existing| existing.id.clone())?;
        active_notifications.remove(&twin)
    });
    if let Some(removed) = removed
        && let Some(dbus_id) = take_desktop_notify_id(removed.seq)
        && let Ok(handle) = tokio::runtime::Handle::try_current()
    {
        handle.spawn(async move {
            let _ = glide_sdk::system::withdraw(dbus_id).await;
        });
    }
    seen_history.remove(clean_id);
    NotificationEvent::Dismissed(clean_id.to_string())
}

fn handle_seen_notification<S: BuildHasher>(
    device_name: &str, mut active: ActiveNotification, prev_had_avatar: bool, is_silent: bool,
    active_notifications: &mut HashMap<String, ActiveNotification, S>,
) -> Option<NotificationEvent> {
    let clean_id = active.id.clone();
    let prev_notified = active.notified_desktop;
    if active.has_avatar && !prev_had_avatar {
        let should_notify = prev_notified || !is_silent;
        if should_notify {
            active.notified_desktop = true;
        }
        active_notifications.insert(clean_id, active.clone());
        if should_notify {
            dispatch_desktop_notification(device_name, &active, prev_notified);
        }
        return Some(NotificationEvent::Added(active));
    }
    if !prev_notified && !is_silent {
        active.notified_desktop = true;
        active_notifications.insert(clean_id, active.clone());
        dispatch_desktop_notification(device_name, &active, false);
        return Some(NotificationEvent::Added(active));
    }
    active_notifications.insert(clean_id, active);
    None
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn resolve_inherited_avatar<S: BuildHasher>(
    app_name: &str, title: &str, prev: Option<&ActiveNotification>,
    active_notifications: &HashMap<String, ActiveNotification, S>,
) -> Option<String> {
    prev.filter(|existing| existing.has_avatar).and_then(|existing| existing.icon_path.clone()).or_else(|| {
        (!title.is_empty() && !title.eq_ignore_ascii_case(app_name))
            .then(|| {
                active_notifications
                    .values()
                    .find(|existing| {
                        existing.app_name == app_name
                            && existing.title == title
                            && existing.has_avatar
                            && existing.icon_path.is_some()
                    })
                    .and_then(|existing| existing.icon_path.clone())
            })
            .flatten()
    })
}

pub fn handle_notification_packet<S: BuildHasher>(
    device_name: &str, packet: &NetworkPacket, active_notifications: &mut HashMap<String, ActiveNotification, S>,
) -> Result<Option<NotificationEvent>, serde_json::Error> {
    let mut dummy_history = HashMap::new();
    handle_notification_packet_with_history(device_name, packet, active_notifications, &mut dummy_history)
}

pub fn handle_notification_packet_with_history<S: BuildHasher, H: BuildHasher>(
    device_name: &str, packet: &NetworkPacket, active_notifications: &mut HashMap<String, ActiveNotification, S>,
    seen_history: &mut HashMap<String, (String, String), H>,
) -> Result<Option<NotificationEvent>, serde_json::Error> {
    handle_notification_packet_with_payload(device_name, packet, None, active_notifications, seen_history)
}

pub fn handle_notification_packet_with_payload<S: BuildHasher, H: BuildHasher>(
    device_name: &str, packet: &NetworkPacket, payload_png: Option<&[u8]>,
    active_notifications: &mut HashMap<String, ActiveNotification, S>,
    seen_history: &mut HashMap<String, (String, String), H>,
) -> Result<Option<NotificationEvent>, serde_json::Error> {
    let payload = NotificationPayload::from_packet(packet)?;
    let clean_id =
        payload.id.strip_prefix("org.kde.kdeconnect_tp::").map_or_else(|| payload.id.clone(), str::to_string);

    if payload.is_cancel {
        return Ok(Some(handle_cancel_packet(&clean_id, active_notifications, seen_history)));
    }

    let app_name = collapse_whitespace(payload.app_name.as_deref().unwrap_or("Phone"));
    let app_name = if app_name.is_empty() { "Phone".to_string() } else { app_name };
    let title = collapse_whitespace(payload.title.as_deref().unwrap_or_default());
    let body = collapse_whitespace(payload.text.as_deref().or(payload.ticker.as_deref()).unwrap_or_default());
    let hidden = payload.title.is_none() && payload.text.is_none() && payload.ticker.is_none();
    if title.is_empty() && body.is_empty() && !hidden {
        return Ok(None);
    }
    let posted = posted_at(payload.time.as_ref());

    let is_silent = payload.silent.unwrap_or(false);
    let (built_icon, incoming_has_avatar) =
        build_badged_notification_icon_with_kind(&app_name, payload_png, payload.payload_hash.as_deref())
            .map_or((None, false), |(path, has_avatar)| (Some(path), has_avatar));

    let incoming = IncomingNotification {
        id: &clean_id,
        app_name: &app_name,
        title: &title,
        body: &body,
        has_avatar: incoming_has_avatar,
        reply_id: payload.request_reply_id.as_deref(),
        actions: &payload.actions,
        silent: is_silent,
    };

    let signature =
        if hidden { (String::new(), posted.unwrap_or_default().to_string()) } else { (title.clone(), body.clone()) };
    let sibling_id = active_notifications
        .values()
        .find(|existing| notifications_are_siblings(existing, &incoming))
        .map(|existing| existing.id.clone());

    if let Some(other_id) = sibling_id {
        remember_seen(seen_history, active_notifications, &clean_id, signature);
        return Ok(upgrade_sibling_notification(device_name, &other_id, &incoming, built_icon, active_notifications));
    }

    let prev = active_notifications.get(&clean_id);
    if prev.is_none() && active_notifications.len() >= MAX_ACTIVE_NOTIFICATIONS {
        return Ok(None);
    }
    let already_in_active = prev.is_some_and(|existing| {
        existing.title == title && existing.body == body && (!hidden || posted.is_none_or(|time| time == existing.time))
    });
    let already_in_history = seen_history.get(&clean_id) == Some(&signature);
    let already_seen = already_in_active || already_in_history;
    let prev_had_avatar = prev.is_some_and(|existing| existing.has_avatar);
    let prev_notified = prev.is_some_and(|existing| existing.notified_desktop);

    remember_seen(seen_history, active_notifications, &clean_id, signature);

    let (icon_path, has_avatar) = if incoming_has_avatar {
        (built_icon, true)
    } else if let Some(inherited) = resolve_inherited_avatar(&app_name, &title, prev, active_notifications) {
        (Some(inherited), true)
    } else {
        (built_icon.or_else(|| prev.and_then(|existing| existing.icon_path.clone())), prev_had_avatar)
    };

    let seq = prev.map_or_else(|| NEXT_NOTIF_SEQ.fetch_add(1, Ordering::Relaxed), |existing| existing.seq);
    let request_reply_id =
        payload.request_reply_id.or_else(|| prev.and_then(|existing| existing.request_reply_id.clone()));
    let actions = if payload.actions.is_empty() {
        prev.map(|existing| existing.actions.clone()).unwrap_or_default()
    } else {
        payload.actions
    };

    let mut active = ActiveNotification {
        id: clean_id.clone(),
        app_name,
        title,
        body: body.clone(),
        request_reply_id,
        actions,
        seq,
        icon_path,
        has_avatar,
        notified_desktop: prev_notified,
        time: posted.or_else(|| prev.map(|existing| existing.time)).unwrap_or_else(now_millis),
    };

    if already_seen {
        return Ok(handle_seen_notification(device_name, active, prev_had_avatar, is_silent, active_notifications));
    }

    if !is_silent {
        active.notified_desktop = true;
        dispatch_desktop_notification(device_name, &active, prev_notified);
    } else if prev_notified {
        dispatch_desktop_notification(device_name, &active, true);
    }

    active_notifications.insert(clean_id, active.clone());
    Ok(Some(NotificationEvent::Added(active)))
}
