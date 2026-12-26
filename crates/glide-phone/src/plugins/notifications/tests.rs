use std::collections::HashMap;
use std::sync::Mutex;

use super::app_icon::{app_icon_candidates, remembered};
use super::icon::prune_icon_cache;
use super::incoming::MAX_SEEN_NOTIFICATIONS;
use super::*;

#[test]
fn one_time_codes_are_found_only_in_messages_about_codes() {
    assert_eq!(one_time_code("Ваш код: 482 915. Нікому не повідомляйте."), Some("482915".into()));
    assert_eq!(one_time_code("Your verification code is 1234"), Some("1234".into()));
    assert_eq!(one_time_code("G-583921 is your Google verification code"), Some("583921".into()));
    assert_eq!(one_time_code("OTP 12-34-56 for login"), Some("123456".into()));
    assert_eq!(one_time_code("Посилка прибула у відділення №12"), None);
    assert_eq!(one_time_code("Code word: banana"), None);
    assert_eq!(one_time_code("Order 123456789 code"), None, "too long for a code");
    assert_eq!(one_time_code("pin for card x4821"), None, "digits glued to letters");
}

#[test]
fn the_posting_time_comes_as_a_string_or_a_number() {
    assert_eq!(posted_at(Some(&serde_json::json!("1733400000000"))), Some(1_733_400_000_000));
    assert_eq!(posted_at(Some(&serde_json::json!(1_733_400_000_000_i64))), Some(1_733_400_000_000));
    assert_eq!(posted_at(Some(&serde_json::json!("0"))), None);
    assert_eq!(posted_at(None), None);
}

#[test]
fn popup_answers_reach_the_phone_notification_they_belong_to() {
    use glide_sdk::system::{Closed, NotificationEvent as Event};
    let mut active = ActiveNotification {
        id: "0|org.telegram|1|null|10".into(),
        app_name: "Telegram".into(),
        title: "Оля".into(),
        body: "привіт".into(),
        request_reply_id: Some("reply-1".into()),
        actions: vec!["Mark as read".into()],
        seq: 3,
        icon_path: None,
        has_avatar: false,
        notified_desktop: true,
        time: 0,
    };
    assert_eq!(
        popup_reaction(&Event::Replied { id: 9, text: "ок".into() }, &active),
        Some(PopupReaction::Reply { reply_id: "reply-1".into(), text: "ок".into() })
    );
    assert_eq!(popup_reaction(&Event::Replied { id: 9, text: "  ".into() }, &active), None);
    assert_eq!(
        popup_reaction(&Event::Action { id: 9, key: "Mark as read".into() }, &active),
        Some(PopupReaction::Action { key: active.id.clone(), action: "Mark as read".into() })
    );
    assert_eq!(popup_reaction(&Event::Action { id: 9, key: "default".into() }, &active), None);
    assert_eq!(
        popup_reaction(&Event::Closed { id: 9, reason: Closed::Dismissed }, &active),
        Some(PopupReaction::Dismiss { id: active.id.clone() })
    );
    assert_eq!(popup_reaction(&Event::Closed { id: 9, reason: Closed::Expired }, &active), None);
    assert_eq!(popup_reaction(&Event::Closed { id: 9, reason: Closed::Withdrawn }, &active), None);
    active.request_reply_id = None;
    assert_eq!(popup_reaction(&Event::Replied { id: 9, text: "ок".into() }, &active), None);
}

#[test]
fn an_app_name_from_the_phone_is_never_taken_as_a_path() {
    for name in ["/etc/hostname", "../../secret.svg", "file:///home/me/photo.png", ".hidden"] {
        assert!(app_icon_candidates(name).is_empty(), "{name} must not reach the icon loader");
    }
    assert_eq!(app_icon_candidates("My App"), ["My App", "my-app", "my app"]);
    assert!(app_icon_candidates("Telegram").contains(&"org.telegram.desktop".to_string()));
}

use crate::protocol::packet::PACKET_TYPE_NOTIFICATION;

fn posted(id: &str, title: &str, text: &str) -> NetworkPacket {
    NetworkPacket::new(
        PACKET_TYPE_NOTIFICATION,
        serde_json::json!({ "id": id, "appName": "Signal", "title": title, "text": text, "silent": true }),
    )
}

fn cancelled(id: &str) -> NetworkPacket {
    NetworkPacket::new(PACKET_TYPE_NOTIFICATION, serde_json::json!({ "id": id, "isCancel": true }))
}

#[test]
fn cancelling_a_notification_that_was_never_kept_leaves_the_others_alone() {
    let mut active = HashMap::new();
    let mut seen = HashMap::new();
    let mut take = |packet: NetworkPacket, active: &mut HashMap<String, ActiveNotification>| {
        handle_notification_packet_with_history("Phone", &packet, active, &mut seen).expect("a well-formed packet")
    };
    take(posted("a", "Alice", "Hello"), &mut active);
    take(posted("b", "Bob", "Lunch?"), &mut active);
    take(cancelled("never-shown"), &mut active);
    assert_eq!(active.len(), 2, "an unknown id dismisses nothing");

    take(posted("a-twin", "Alice", "Hello"), &mut active);
    assert_eq!(active.len(), 2, "a second copy of the same message joins the first");
    take(cancelled("a-twin"), &mut active);
    assert!(!active.contains_key("a"), "dismissing the copy dismisses the message it joined");
    assert!(active.contains_key("b"));
}

#[test]
fn a_phone_cannot_make_the_daemon_keep_notifications_without_end() {
    let mut active = HashMap::new();
    let mut seen = HashMap::new();
    for index in 0..MAX_ACTIVE_NOTIFICATIONS + 40 {
        let packet = posted(&format!("id-{index}"), &format!("Title {index}"), &format!("Body {index}"));
        handle_notification_packet_with_history("Phone", &packet, &mut active, &mut seen).expect("packet");
    }
    assert_eq!(active.len(), MAX_ACTIVE_NOTIFICATIONS);
    assert!(active.contains_key("id-0") && !active.contains_key(&format!("id-{MAX_ACTIVE_NOTIFICATIONS}")));

    for index in 0..MAX_SEEN_NOTIFICATIONS + 10 {
        let copy = posted(&format!("copy-{index}"), "Title 0", "Body 0");
        handle_notification_packet_with_history("Phone", &copy, &mut active, &mut seen).expect("packet");
    }
    assert!(seen.len() <= MAX_SEEN_NOTIFICATIONS, "copies of a kept message do not pile up: {}", seen.len());
    assert!(seen.contains_key("id-0"), "what is still shown stays known");
}

#[test]
fn the_icon_cache_keeps_only_the_newest_files() {
    let dir = std::env::temp_dir().join(format!("glide-phone-icon-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    for index in 0..6_u64 {
        let path = dir.join(format!("raw-{index}.bin"));
        std::fs::write(&path, b"icon").expect("write");
        let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000 + index);
        std::fs::File::options().write(true).open(&path).and_then(|file| file.set_modified(stamp)).expect("stamp");
    }
    prune_icon_cache(&dir, 4);
    let mut left: Vec<String> =
        std::fs::read_dir(&dir).expect("list").flatten().map(|e| e.file_name().to_string_lossy().into()).collect();
    left.sort();
    assert_eq!(left, ["raw-2.bin", "raw-3.bin", "raw-4.bin", "raw-5.bin"]);
    prune_icon_cache(&dir, 4);
    assert_eq!(std::fs::read_dir(&dir).expect("list").count(), 4);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_app_icon_is_looked_up_once_per_app_and_a_miss_is_remembered_too() {
    let cache: Mutex<HashMap<String, Option<u8>>> = Mutex::default();
    let lookups = std::cell::Cell::new(0);
    let find = |answer: Option<u8>| {
        lookups.set(lookups.get() + 1);
        answer
    };
    assert_eq!(remembered(&cache, &"telegram".to_string(), 2, || find(Some(1))), Some(1));
    assert_eq!(remembered(&cache, &"telegram".to_string(), 2, || find(Some(9))), Some(1));
    assert_eq!(remembered(&cache, &"unknown".to_string(), 2, || find(None)), None);
    assert_eq!(remembered(&cache, &"unknown".to_string(), 2, || find(Some(9))), None);
    assert_eq!(lookups.get(), 2, "the disk is scanned once per app name");
    assert_eq!(remembered(&cache, &"third".to_string(), 2, || find(Some(3))), Some(3));
    assert_eq!(cache.lock().unwrap().len(), 1, "a full cache starts over instead of growing");
}

#[test]
fn notifications_with_hidden_contents_are_shown_one_by_one() {
    let (mut active, mut seen) = (HashMap::new(), HashMap::new());
    let mut take = |id: &str, body: serde_json::Value| {
        let mut body = body;
        body["id"] = id.into();
        body["appName"] = "Signal".into();
        let packet = NetworkPacket::new(crate::protocol::packet::PACKET_TYPE_NOTIFICATION, body);
        handle_notification_packet_with_history("Pixel", &packet, &mut active, &mut seen).unwrap().is_some()
    };
    assert!(take("chat-1", json!({ "time": "1000" })), "only the app is known");
    assert!(take("chat-2", json!({ "time": "1000" })), "another one of the same app is not a copy");
    assert!(!take("chat-1", json!({ "time": "1000" })), "sent again on connect");
    assert!(take("chat-1", json!({ "time": "2000" })), "posted anew");
    assert!(!take("chat-3", json!({ "title": "", "text": "", "ticker": "" })), "nothing to show");
    assert!(take("chat-3", json!({ "title": "Мама", "text": "Привіт" })));
    assert_eq!(active.len(), 3);
    assert_eq!(active["chat-1"].title, "");
}
